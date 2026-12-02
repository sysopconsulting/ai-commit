use anyhow::{Context, Result};
use futures::TryStreamExt;
use futures::stream::unfold;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio_util::io::StreamReader;

use super::{GenOptions, Message, TokenStream};
use crate::config::{Config, default_api_url};

pub struct OllamaProvider {
    client: reqwest::Client,
    api_url: String,
    model: String,
}

/// Normalize the configured Ollama URL to the server root: trailing slashes
/// and a trailing `/v1` (OpenAI-compatible endpoint) or `/api` are removed.
pub fn base_url(configured: Option<&str>) -> String {
    let url = configured
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(default_api_url("ollama").unwrap_or("http://localhost:11434"))
        .trim_end_matches('/');
    let url = url
        .strip_suffix("/v1")
        .or_else(|| url.strip_suffix("/api"))
        .unwrap_or(url);
    url.trim_end_matches('/').to_string()
}

impl OllamaProvider {
    pub fn new(config: &Config) -> Self {
        OllamaProvider {
            client: super::http_client(config.timeout_secs),
            api_url: base_url(config.api_url.as_deref()),
            model: config.model.clone(),
        }
    }

    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Build the request body. `think` is omitted entirely for the
    /// compatibility retry — older Ollama versions reject the field for models
    /// without thinking support.
    fn request_body(
        &self,
        messages: &[Message],
        options: &GenOptions,
        with_think: bool,
    ) -> serde_json::Value {
        let mut opts = serde_json::json!({
            "temperature": options.temperature,
            // Bound runaway generation. A 6-bullet message is ~120 tokens.
            "num_predict": options.max_output_tokens,
        });
        if let Some(n) = options.num_ctx {
            opts["num_ctx"] = serde_json::json!(n);
        }
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "options": opts,
        });
        if with_think {
            // Suppress reasoning tokens; acm discards them anyway.
            body["think"] = serde_json::Value::Bool(false);
        }
        body
    }

    pub async fn chat_stream(
        &self,
        messages: Vec<Message>,
        options: &GenOptions,
    ) -> Result<TokenStream> {
        let url = format!("{}/api/chat", self.api_url);

        let mut response = self
            .client
            .post(&url)
            .json(&self.request_body(&messages, options, true))
            .send()
            .await
            .with_context(|| {
                format!(
                    "cannot connect to Ollama at {}. Is it running?",
                    self.api_url
                )
            })?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            let body = response.text().await.unwrap_or_default();
            return Err(not_found_error(&self.model, &url, &body));
        }

        // Best-effort compatibility: a server that rejects `think` as an
        // unknown field gets one retry without it. Not a tested guarantee.
        if is_request_validation_status(response.status()) {
            let status = response.status();
            let first_body = response
                .text()
                .await
                .unwrap_or_else(|_| "<unreadable body>".into());
            if first_body.to_lowercase().contains("think") {
                response = self
                    .client
                    .post(&url)
                    .json(&self.request_body(&messages, options, false))
                    .send()
                    .await
                    .with_context(|| format!("cannot connect to Ollama at {}", self.api_url))?;
                if !response.status().is_success() {
                    let second_status = response.status();
                    let second_body = response
                        .text()
                        .await
                        .unwrap_or_else(|_| "<unreadable body>".into());
                    anyhow::bail!(
                        "{} (retry without \"think\" also failed; first attempt was {})",
                        format_ollama_error(second_status, &second_body),
                        status
                    );
                }
            } else {
                anyhow::bail!("{}", format_ollama_error(status, &first_body));
            }
        }

        let status = response.status();
        if !status.is_success() {
            let body_text = response
                .text()
                .await
                .unwrap_or_else(|_| "<unreadable body>".into());
            anyhow::bail!("{}", format_ollama_error(status, &body_text));
        }

        let byte_stream = response.bytes_stream().map_err(std::io::Error::other);
        let stream_reader = StreamReader::new(byte_stream);
        let buf_reader = BufReader::new(stream_reader);
        let lines: Lines<BufReader<StreamReader<_, _>>> = buf_reader.lines();

        let state = StreamState::new(lines, options.max_output_tokens);
        let stream = unfold(state, |mut st| async move {
            // A terminal error queued alongside the final content chunk is
            // emitted on the next poll, then the stream ends.
            if let Some(err) = st.pending_error.take() {
                st.finished = true;
                return Some((Err(err), st));
            }
            if st.finished {
                return None;
            }
            loop {
                match st.lines.next_line().await {
                    Ok(Some(line)) if line.trim().is_empty() => {}
                    Ok(Some(line)) => {
                        let chunk = match parse_ollama_line(&line) {
                            Ok(c) => c,
                            Err(e) => {
                                st.finished = true;
                                return Some((Err(e), st));
                            }
                        };
                        if chunk.tool_call {
                            st.tool_call_seen = true;
                        }
                        if chunk.thinking {
                            st.thinking_seen = true;
                        }
                        // Whitespace-only content must not count as real
                        // output, or a tool call preceded by " \n" would report
                        // the misleading "empty message" error instead.
                        let content = chunk.content.clone().filter(|c| !c.is_empty());
                        if content.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                            st.content_seen = true;
                        }
                        let terminal = chunk.done.then(|| st.terminal_error(&chunk)).flatten();
                        match (content, terminal) {
                            (Some(c), Some(err)) => {
                                st.pending_error = Some(err);
                                return Some((Ok(c), st));
                            }
                            (Some(c), None) => return Some((Ok(c), st)),
                            (None, Some(err)) => {
                                st.finished = true;
                                return Some((Err(err), st));
                            }
                            (None, None) => {}
                        }
                        if chunk.done {
                            return None;
                        }
                    }
                    // EOF without a `done` record: apply the same checks.
                    Ok(None) => {
                        st.finished = true;
                        return st.no_content_error().map(|e| (Err(e), st));
                    }
                    Err(e) => {
                        st.finished = true;
                        return Some((Err(anyhow::anyhow!("stream read error: {}", e)), st));
                    }
                }
            }
        });

        Ok(Box::pin(stream))
    }
}

/// A 404 from `/api/chat` is either a missing model (the body says so) or a
/// wrong URL. Only the former should suggest `ollama pull`.
fn not_found_error(model: &str, url: &str, body: &str) -> anyhow::Error {
    let lower = body.to_lowercase();
    if lower.contains("model") && lower.contains("not found") {
        anyhow::anyhow!(
            "model {model} not found. Run ollama pull {model} or acm config set model=<name>"
        )
    } else {
        let body = body.trim();
        let detail = if body.is_empty() {
            String::new()
        } else {
            format!(" ({body})")
        };
        anyhow::anyhow!(
            "Ollama endpoint not found: POST {url} returned 404{detail}. \
             Check api_url; it should be the server root, e.g. http://localhost:11434"
        )
    }
}

fn is_request_validation_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::BAD_REQUEST
        || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY
}

/// One parsed NDJSON record. A single record can carry content *and* terminal
/// metadata at once, so this is a record rather than an enum.
#[derive(Debug, Default, PartialEq)]
pub struct Chunk {
    pub content: Option<String>,
    pub done: bool,
    pub done_reason: Option<String>,
    pub tool_call: bool,
    /// The record carried reasoning in `message.thinking`.
    pub thinking: bool,
}

struct StreamState<R> {
    lines: Lines<R>,
    cap: u32,
    content_seen: bool,
    tool_call_seen: bool,
    thinking_seen: bool,
    pending_error: Option<anyhow::Error>,
    finished: bool,
}

impl<R> StreamState<R> {
    fn new(lines: Lines<R>, cap: u32) -> Self {
        Self {
            lines,
            cap,
            content_seen: false,
            tool_call_seen: false,
            thinking_seen: false,
            pending_error: None,
            finished: false,
        }
    }

    /// The error to raise once the provider says it is done, if any.
    fn terminal_error(&self, chunk: &Chunk) -> Option<anyhow::Error> {
        if chunk.done_reason.as_deref() == Some("length") {
            let cap = self.cap;
            if self.thinking_seen && !self.content_seen {
                return Some(anyhow::anyhow!(
                    "model spent the whole max_output_tokens budget ({cap}) on reasoning. \
                     Raise max_output_tokens or use a model that can turn thinking off."
                ));
            }
            return Some(anyhow::anyhow!(
                "model output hit the max_output_tokens cap ({cap}) and is truncated. \
                 Re-run, raise max_output_tokens, or use a model that follows the format more closely."
            ));
        }
        self.no_content_error()
    }

    fn no_content_error(&self) -> Option<anyhow::Error> {
        (self.tool_call_seen && !self.content_seen).then(|| {
            anyhow::anyhow!(
                "model returned a tool call instead of a commit message. \
                 This model is not usable with acm — try another (e.g. a coder model)."
            )
        })
    }
}

/// Parse a single NDJSON line from Ollama's streaming response.
///
/// One record may carry content, `done`, `done_reason` and `tool_calls`
/// simultaneously, so every field is reported and the caller decides.
pub fn parse_ollama_line(line: &str) -> Result<Chunk> {
    let value: serde_json::Value = serde_json::from_str(line)
        .with_context(|| format!("invalid Ollama stream JSON: {line}"))?;
    if let Some(error) = value.get("error") {
        anyhow::bail!("Ollama stream error: {}", format_ollama_stream_error(error));
    }
    let message = value.get("message");
    Ok(Chunk {
        content: message
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
            .map(str::to_string),
        done: value.get("done").and_then(|d| d.as_bool()).unwrap_or(false),
        done_reason: value
            .get("done_reason")
            .and_then(|d| d.as_str())
            .map(str::to_string),
        tool_call: message
            .and_then(|m| m.get("tool_calls"))
            .and_then(|t| t.as_array())
            .is_some_and(|calls| !calls.is_empty()),
        thinking: message
            .and_then(|m| m.get("thinking"))
            .and_then(|t| t.as_str())
            .is_some_and(|t| !t.is_empty()),
    })
}

fn format_ollama_stream_error(error: &serde_json::Value) -> String {
    error
        .as_str()
        .map(|message| message.to_string())
        .unwrap_or_else(|| error.to_string())
}

fn format_ollama_error(status: reqwest::StatusCode, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        format!("Ollama returned error status: {status}")
    } else {
        format!("Ollama returned {status}: {body}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> GenOptions {
        GenOptions {
            temperature: 0.2,
            max_output_tokens: 512,
            num_ctx: None,
        }
    }

    #[test]
    fn parse_content_token() {
        let line =
            r#"{"model":"llama3","message":{"role":"assistant","content":"Hello"},"done":false}"#;
        let chunk = parse_ollama_line(line).unwrap();
        assert_eq!(chunk.content.as_deref(), Some("Hello"));
        assert!(!chunk.done);
        assert!(!chunk.tool_call);
        assert!(!chunk.thinking);
    }

    #[test]
    fn parse_empty_content_returns_none() {
        let line = r#"{"model":"llama3","message":{"role":"assistant","content":""},"done":true}"#;
        let chunk = parse_ollama_line(line).unwrap();
        assert_eq!(chunk.content, None);
        assert!(chunk.done);
    }

    #[test]
    fn parse_reports_tool_calls() {
        let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"open_file"}}]},"done":true,"done_reason":"stop"}"#;
        let chunk = parse_ollama_line(line).unwrap();
        assert!(chunk.tool_call);
        assert_eq!(chunk.content, None);
        assert!(chunk.done);
    }

    #[test]
    fn parse_reports_thinking() {
        let line = r#"{"message":{"role":"assistant","content":"","thinking":"hmm"},"done":false}"#;
        assert!(parse_ollama_line(line).unwrap().thinking);
    }

    #[test]
    fn parse_reports_content_and_terminal_metadata_together() {
        let line = r#"{"message":{"role":"assistant","content":"tail"},"done":true,"done_reason":"length"}"#;
        let chunk = parse_ollama_line(line).unwrap();
        assert_eq!(chunk.content.as_deref(), Some("tail"));
        assert!(chunk.done);
        assert_eq!(chunk.done_reason.as_deref(), Some("length"));
    }

    #[test]
    fn parse_empty_tool_calls_array_is_not_a_tool_call() {
        let line = r#"{"message":{"role":"assistant","content":"x","tool_calls":[]},"done":false}"#;
        assert!(!parse_ollama_line(line).unwrap().tool_call);
    }

    #[test]
    fn parse_invalid_json_returns_error() {
        let err = parse_ollama_line("not json").unwrap_err();
        assert!(err.to_string().contains("invalid Ollama stream JSON"));
    }

    #[test]
    fn parse_missing_message_returns_none() {
        let line = r#"{"model":"llama3","done":true}"#;
        assert_eq!(parse_ollama_line(line).unwrap().content, None);
    }

    #[test]
    fn request_body_carries_options_and_think() {
        let cfg = Config {
            model: "qwen3-coder:30b".into(),
            ..Config::default()
        };
        let p = OllamaProvider::new(&cfg);
        let msgs = vec![Message {
            role: super::super::Role::User,
            content: "hi".into(),
        }];

        let with = p.request_body(&msgs, &opts(), true);
        assert_eq!(with["think"], serde_json::json!(false));
        assert_eq!(with["options"]["num_predict"], serde_json::json!(512));
        assert_eq!(with["stream"], serde_json::json!(true));
        assert!((with["options"]["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert!(
            with["options"].get("num_ctx").is_none(),
            "num_ctx is opt-in: a different value forces a model reload"
        );

        let without = p.request_body(&msgs, &opts(), false);
        assert!(without.get("think").is_none());
        assert_eq!(without["options"]["num_predict"], serde_json::json!(512));

        let with_ctx = p.request_body(
            &msgs,
            &GenOptions {
                num_ctx: Some(8192),
                ..opts()
            },
            true,
        );
        assert_eq!(with_ctx["options"]["num_ctx"], serde_json::json!(8192));
    }

    #[test]
    fn base_url_normalization() {
        assert_eq!(base_url(None), "http://localhost:11434");
        assert_eq!(base_url(Some("")), "http://localhost:11434");
        assert_eq!(base_url(Some("http://h:11434/")), "http://h:11434");
        assert_eq!(base_url(Some("http://h:11434/v1/")), "http://h:11434");
        assert_eq!(base_url(Some("http://h:11434/api")), "http://h:11434");
    }

    #[test]
    fn not_found_distinguishes_missing_model_from_wrong_url() {
        let model = not_found_error(
            "llama3",
            "http://h/api/chat",
            r#"{"error":"model 'llama3' not found"}"#,
        );
        assert!(model.to_string().contains("ollama pull llama3"), "{model}");
        let url = not_found_error("llama3", "http://h/x/api/chat", "404 page not found");
        assert!(url.to_string().contains("Check api_url"), "{url}");
        assert!(!url.to_string().contains("ollama pull"), "{url}");
    }

    #[test]
    fn only_request_validation_statuses_trigger_the_think_retry() {
        use reqwest::StatusCode;
        assert!(is_request_validation_status(StatusCode::BAD_REQUEST));
        assert!(is_request_validation_status(
            StatusCode::UNPROCESSABLE_ENTITY
        ));
        assert!(!is_request_validation_status(StatusCode::NOT_FOUND));
        assert!(!is_request_validation_status(
            StatusCode::INTERNAL_SERVER_ERROR
        ));
    }

    #[test]
    fn parse_error_payload_returns_error() {
        let line = r#"{"error":"context length exceeded"}"#;
        let err = parse_ollama_line(line).unwrap_err();
        assert!(err.to_string().contains("context length exceeded"));
    }

    #[test]
    fn error_message_includes_response_body() {
        let err = format_ollama_error(reqwest::StatusCode::BAD_REQUEST, "context length exceeded");
        assert!(err.contains("context length exceeded"));
    }
}
