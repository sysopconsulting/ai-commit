use anyhow::{Context, Result};
use futures::TryStreamExt;
use futures::stream::unfold;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio_util::io::StreamReader;

use super::{GenOptions, Message, TokenStream};
use crate::config::{Config, default_api_url};

pub struct OpenAiProvider {
    client: reqwest::Client,
    api_url: String,
    model: String,
    api_key: String,
}

/// True when some path segment is an API version (`v1`, `v1beta`, `v4`).
fn has_version_segment(url: &str) -> bool {
    super::url_path(url).split('/').any(|seg| {
        let mut chars = seg.chars();
        chars.next() == Some('v') && chars.next().is_some_and(|c| c.is_ascii_digit())
    })
}

fn normalize_base(base: &str) -> &str {
    base.trim().trim_end_matches('/')
}

/// Chat-completions URL for a configured base:
/// * a full `.../chat/completions` URL is used as is;
/// * a base that already carries a version segment (`.../v1`,
///   `.../v1beta/openai`) gets `/chat/completions`;
/// * anything else (`https://api.openai.com`, `.../openai`) gets
///   `/v1/chat/completions`.
pub fn chat_url(base: &str) -> String {
    endpoint_url(base, "chat/completions")
}

/// Models-list URL, built by the same rules as [`chat_url`].
pub fn models_url(base: &str) -> String {
    endpoint_url(base, "models")
}

fn endpoint_url(base: &str, endpoint: &str) -> String {
    let base = normalize_base(base);
    let base = base.strip_suffix("/chat/completions").unwrap_or(base);
    if has_version_segment(base) {
        format!("{base}/{endpoint}")
    } else {
        format!("{base}/v1/{endpoint}")
    }
}

/// Which output-limit parameter the server accepts. OpenAI's newer models
/// reject `max_tokens` and require `max_completion_tokens`; most compatible
/// servers still only know `max_tokens`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TokenParam {
    MaxTokens,
    MaxCompletionTokens,
    Omit,
}

impl OpenAiProvider {
    pub fn new(config: &Config) -> Result<Self> {
        let api_key = config.api_key.clone().ok_or_else(|| {
            anyhow::anyhow!("ACM_API_KEY not set. Run \"acm config set api_key=<key>\"")
        })?;
        let api_url = config
            .api_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(default_api_url("openai").unwrap_or("https://api.openai.com"));
        Ok(Self {
            client: super::http_client(config.timeout_secs),
            api_url: normalize_base(api_url).to_string(),
            model: config.model.clone(),
            api_key,
        })
    }

    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    fn request_body(
        &self,
        messages: &[Message],
        options: &GenOptions,
        temperature: bool,
        token_param: TokenParam,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
        });
        if temperature {
            body["temperature"] = serde_json::json!(options.temperature);
        }
        match token_param {
            TokenParam::MaxTokens => {
                body["max_tokens"] = serde_json::json!(options.max_output_tokens)
            }
            TokenParam::MaxCompletionTokens => {
                body["max_completion_tokens"] = serde_json::json!(options.max_output_tokens)
            }
            TokenParam::Omit => {}
        }
        body
    }

    pub async fn chat_stream(
        &self,
        messages: Vec<Message>,
        options: &GenOptions,
    ) -> Result<TokenStream> {
        let url = chat_url(&self.api_url);
        let mut temperature = true;
        let mut token_param = TokenParam::MaxTokens;

        // Compatibility retries: drop or rename a sampling parameter the
        // server rejects (bounded: each branch can fire at most once).
        let response = loop {
            let response = self
                .client
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&self.request_body(&messages, options, temperature, token_param))
                .send()
                .await
                .with_context(|| format!("cannot connect to API at {}", self.api_url))?;

            let status = response.status();
            if status.is_success() {
                break response;
            }
            let body_text = response
                .text()
                .await
                .unwrap_or_else(|_| "<unreadable body>".into());
            let lower = body_text.to_lowercase();
            let validation = status == reqwest::StatusCode::BAD_REQUEST
                || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY;
            if validation && !super::is_context_length_error(&body_text) {
                if token_param == TokenParam::MaxTokens && lower.contains("max_tokens") {
                    token_param = TokenParam::MaxCompletionTokens;
                    continue;
                }
                if token_param == TokenParam::MaxCompletionTokens
                    && lower.contains("max_completion_tokens")
                {
                    token_param = TokenParam::Omit;
                    continue;
                }
                if temperature && lower.contains("temperature") {
                    temperature = false;
                    continue;
                }
            }
            anyhow::bail!("API returned {}: {}", status, body_text.trim());
        };

        let byte_stream = response.bytes_stream().map_err(std::io::Error::other);
        let stream_reader = StreamReader::new(byte_stream);
        let buf_reader = BufReader::new(stream_reader);
        let lines: Lines<BufReader<StreamReader<_, _>>> = buf_reader.lines();

        let state = StreamState {
            lines,
            cap: options.max_output_tokens,
            pending_error: None,
            finished: false,
        };
        let stream = unfold(state, |mut st| async move {
            if let Some(err) = st.pending_error.take() {
                st.finished = true;
                return Some((Err(err), st));
            }
            if st.finished {
                return None;
            }
            loop {
                match st.lines.next_line().await {
                    Ok(Some(line)) => {
                        let delta = match parse_openai_line(&line) {
                            Ok(Some(d)) => d,
                            Ok(None) => continue,
                            Err(e) => {
                                st.finished = true;
                                return Some((Err(e), st));
                            }
                        };
                        let terminal = (delta.finish_reason.as_deref() == Some("length")).then(|| {
                            anyhow::anyhow!(
                                "model output hit the max_output_tokens cap ({}) and is truncated. \
                                 Re-run, raise max_output_tokens, or use a model that follows the format more closely.",
                                st.cap
                            )
                        });
                        match (delta.content, terminal) {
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
                    }
                    Ok(None) => return None,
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

struct StreamState<R> {
    lines: Lines<R>,
    cap: u32,
    pending_error: Option<anyhow::Error>,
    finished: bool,
}

/// One parsed streaming chunk.
#[derive(Debug, Default, PartialEq)]
pub struct Delta {
    pub content: Option<String>,
    pub finish_reason: Option<String>,
}

/// Parse a single SSE line from an OpenAI-compatible streaming response.
/// Data lines are `data: {...}` (the space is optional per the SSE spec).
/// Returns `None` for non-data lines, `[DONE]`, and chunks with nothing in
/// them.
pub fn parse_openai_line(line: &str) -> Result<Option<Delta>> {
    let Some(json_str) = line.strip_prefix("data:") else {
        return Ok(None);
    };
    let json_str = json_str.trim();
    if json_str.is_empty() || json_str == "[DONE]" {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_str(json_str)
        .with_context(|| format!("invalid OpenAI stream JSON: {json_str}"))?;
    if let Some(error) = value.get("error") {
        anyhow::bail!("OpenAI stream error: {}", format_openai_error(error));
    }
    let choice = value.get("choices").and_then(|choices| choices.get(0));
    let content = choice
        .and_then(|c| c.get("delta"))
        .and_then(|delta| delta.get("content"))
        .and_then(|content| content.as_str())
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|r| r.as_str())
        .map(str::to_string);
    if content.is_none() && finish_reason.is_none() {
        return Ok(None);
    }
    Ok(Some(Delta {
        content,
        finish_reason,
    }))
}

fn format_openai_error(error: &serde_json::Value) -> String {
    error
        .get("message")
        .and_then(|message| message.as_str())
        .map(|message| message.to_string())
        .unwrap_or_else(|| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(line: &str) -> Option<String> {
        parse_openai_line(line).unwrap().and_then(|d| d.content)
    }

    #[test]
    fn parse_content_token() {
        let line = r#"data: {"id":"x","object":"chat.completion.chunk","choices":[{"delta":{"content":"Hello"},"index":0}]}"#;
        assert_eq!(content(line), Some("Hello".to_string()));
    }

    #[test]
    fn parse_accepts_data_without_space() {
        let line = r#"data:{"choices":[{"delta":{"content":"Hi"}}]}"#;
        assert_eq!(content(line), Some("Hi".to_string()));
    }

    #[test]
    fn parse_done_returns_none() {
        assert_eq!(parse_openai_line("data: [DONE]").unwrap(), None);
    }

    #[test]
    fn parse_empty_line_returns_none() {
        assert_eq!(parse_openai_line("").unwrap(), None);
    }

    #[test]
    fn parse_no_data_prefix_returns_none() {
        assert_eq!(parse_openai_line("event: message").unwrap(), None);
    }

    #[test]
    fn parse_delta_without_content_returns_none() {
        let line = r#"data: {"id":"x","choices":[{"delta":{"role":"assistant"},"index":0}]}"#;
        assert_eq!(parse_openai_line(line).unwrap(), None);
    }

    #[test]
    fn parse_reports_finish_reason() {
        let line = r#"data: {"choices":[{"delta":{},"finish_reason":"length"}]}"#;
        let delta = parse_openai_line(line).unwrap().unwrap();
        assert_eq!(delta.finish_reason.as_deref(), Some("length"));
        assert_eq!(delta.content, None);
    }

    #[test]
    fn parse_usage_chunk_without_choices_returns_none() {
        let line = r#"data: {"choices":[],"usage":{"total_tokens":10}}"#;
        assert_eq!(parse_openai_line(line).unwrap(), None);
    }

    #[test]
    fn parse_error_payload_returns_error() {
        let line = r#"data: {"error":{"message":"context length exceeded"}}"#;
        let err = parse_openai_line(line).unwrap_err();
        assert!(err.to_string().contains("context length exceeded"));
    }

    #[test]
    fn chat_url_follows_base_url_conventions() {
        for (base, want) in [
            (
                "https://api.openai.com",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://api.openai.com/",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://api.groq.com/openai",
                "https://api.groq.com/openai/v1/chat/completions",
            ),
            (
                "https://openrouter.ai/api/v1",
                "https://openrouter.ai/api/v1/chat/completions",
            ),
            (
                "http://localhost:11434/v1/",
                "http://localhost:11434/v1/chat/completions",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai/",
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            ),
            (
                "https://x.example/v1/chat/completions",
                "https://x.example/v1/chat/completions",
            ),
        ] {
            assert_eq!(chat_url(base), want, "{base}");
        }
        assert_eq!(
            models_url("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1/models"
        );
        assert_eq!(
            models_url("https://api.openai.com"),
            "https://api.openai.com/v1/models"
        );
    }

    #[test]
    fn request_body_parameters() {
        let cfg = Config {
            provider: "openai".into(),
            api_key: Some("k".into()),
            ..Config::default()
        };
        let p = OpenAiProvider::new(&cfg).unwrap();
        let opts = GenOptions::from_config(&cfg);
        let body = p.request_body(&[], &opts, true, TokenParam::MaxTokens);
        assert_eq!(body["max_tokens"], serde_json::json!(512));
        assert!(body["temperature"].is_number());
        let body = p.request_body(&[], &opts, false, TokenParam::MaxCompletionTokens);
        assert_eq!(body["max_completion_tokens"], serde_json::json!(512));
        assert!(body.get("temperature").is_none());
        assert!(body.get("max_tokens").is_none());
        let body = p.request_body(&[], &opts, false, TokenParam::Omit);
        assert!(body.get("max_completion_tokens").is_none());
    }
}
