pub mod ollama;
pub mod openai;

use anyhow::Result;
use futures::Stream;
use std::pin::Pin;
use std::time::Duration;

use crate::config::Config;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
}

/// Per-request generation settings.
#[derive(Debug, Clone, PartialEq)]
pub struct GenOptions {
    pub temperature: f64,
    pub max_output_tokens: u32,
    /// Ollama only; `None` keeps the server's context size.
    pub num_ctx: Option<u32>,
}

impl GenOptions {
    pub fn from_config(config: &Config) -> Self {
        GenOptions {
            temperature: config.temperature,
            max_output_tokens: config.max_output_tokens,
            num_ctx: config.num_ctx,
        }
    }
}

/// True when a provider error says the prompt exceeded the model's context.
/// Deliberately narrow: rate-limit and auth errors also mention tokens and
/// must not trigger a smaller-diff retry.
pub fn is_context_length_error(message: &str) -> bool {
    let m = message.to_lowercase();
    if m.contains("rate limit") || m.contains("rate_limit") || m.contains("too many requests") {
        return false;
    }
    const PHRASES: &[&str] = &[
        "context length",
        "context_length",
        "context window",
        "maximum context",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "reduce the length",
        "longer than the context",
    ];
    PHRASES.iter().any(|p| m.contains(p))
}

/// Host part of an `http(s)://host[:port]/path` URL, without brackets.
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if let Some(inner) = host_port.strip_prefix('[') {
        return inner.split(']').next().unwrap_or_default();
    }
    host_port.split(':').next().unwrap_or_default()
}

/// True when `url` points at this machine. Used to decide whether a request
/// may start before the user has looked at the diff: nothing leaves the
/// machine either way.
pub fn is_loopback_url(url: &str) -> bool {
    let host = url_host(url).to_lowercase();
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

/// Ollama tags served by Ollama Cloud through the local daemon
/// (`glm-5.3:cloud`, `gpt-oss:120b-cloud`): the URL is local, the model is not.
pub fn is_ollama_cloud_model(model: &str) -> bool {
    model
        .rsplit_once(':')
        .is_some_and(|(_, tag)| tag == "cloud" || tag.ends_with("-cloud"))
}

/// Path part of a URL (`/v1/...`), empty when there is none.
pub(crate) fn url_path(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.find('/').map(|i| &rest[i..]).unwrap_or("")
}

/// HTTP client shared by both providers: 10 s to connect, and `timeout_secs`
/// between reads so a stalled stream fails instead of hanging (notably inside
/// a git hook).
pub fn http_client(timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(timeout_secs))
        .build()
        .unwrap_or_default()
}

pub type TokenStream = Pin<Box<dyn Stream<Item = Result<String>> + Send>>;

/// Provider enum — dispatches to Ollama or OpenAI-compatible.
pub enum Provider {
    Ollama(ollama::OllamaProvider),
    OpenAi(openai::OpenAiProvider),
}

impl Provider {
    pub fn from_config(config: &Config) -> Result<Self> {
        match config.provider.as_str() {
            "ollama" => Ok(Provider::Ollama(ollama::OllamaProvider::new(config))),
            "openai" => Ok(Provider::OpenAi(openai::OpenAiProvider::new(config)?)),
            other => anyhow::bail!("unknown provider: {other}. Use \"ollama\" or \"openai\"."),
        }
    }

    pub async fn chat_stream(
        &self,
        messages: Vec<Message>,
        options: &GenOptions,
    ) -> Result<TokenStream> {
        match self {
            Provider::Ollama(p) => p.chat_stream(messages, options).await,
            Provider::OpenAi(p) => p.chat_stream(messages, options).await,
        }
    }

    /// True when the diff never leaves this machine: a loopback URL, and for
    /// Ollama not a `:cloud` tag. Only then may a request start before the
    /// user has looked at the diff.
    pub fn stays_local(&self) -> bool {
        match self {
            Provider::Ollama(p) => {
                is_loopback_url(p.api_url()) && !is_ollama_cloud_model(p.model())
            }
            Provider::OpenAi(p) => is_loopback_url(p.api_url()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_length_errors_are_recognised_narrowly() {
        for yes in [
            "Ollama returned 400 Bad Request: {\"error\":\"the prompt is longer than the context length currently available to the model\"}",
            "API returned 400: This model's maximum context length is 8192 tokens, however you requested 9000 tokens",
            "{\"code\":\"context_length_exceeded\"}",
            "prompt is too long: 210000 tokens > 200000 maximum",
        ] {
            assert!(is_context_length_error(yes), "{yes}");
        }
        for no in [
            "API returned 429 Too Many Requests: Rate limit reached for gpt-4o on tokens per min (TPM)",
            "API returned 401: invalid token",
            "cannot connect to Ollama at http://localhost:11434",
            "model llama3 not found",
        ] {
            assert!(!is_context_length_error(no), "{no}");
        }
    }

    #[test]
    fn loopback_detection() {
        for yes in [
            "http://localhost:11434",
            "http://127.0.0.1:11434/",
            "http://[::1]:8080/v1",
            "http://LOCALHOST",
            "http://user:pw@localhost:1/x",
        ] {
            assert!(is_loopback_url(yes), "{yes}");
        }
        for no in [
            "https://api.openai.com",
            "http://192.168.1.5:11434",
            "http://localhost.evil.com",
            "http://gpu-box:11434",
        ] {
            assert!(!is_loopback_url(no), "{no}");
        }
    }

    #[test]
    fn ollama_cloud_tags_are_not_local() {
        assert!(is_ollama_cloud_model("glm-5.3:cloud"));
        assert!(is_ollama_cloud_model("gpt-oss:120b-cloud"));
        assert!(!is_ollama_cloud_model("qwen3.6:35b-a3b-coding"));
        assert!(!is_ollama_cloud_model("cloudy-model"));

        let local = |model: &str| {
            Provider::from_config(&Config {
                model: model.to_string(),
                ..Config::default()
            })
            .unwrap()
            .stays_local()
        };
        assert!(local("qwen3.6:35b-a3b-coding"));
        assert!(!local("glm-5.3:cloud"));
        let remote_url = Provider::from_config(&Config {
            api_url: Some("http://gpu-box:11434".into()),
            ..Config::default()
        })
        .unwrap();
        assert!(!remote_url.stays_local());
    }

    #[test]
    fn url_path_extraction() {
        assert_eq!(url_path("https://openrouter.ai/api/v1"), "/api/v1");
        assert_eq!(url_path("https://api.openai.com"), "");
    }
}
