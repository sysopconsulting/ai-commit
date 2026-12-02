pub mod ollama;
pub mod openai;

use anyhow::Result;
use futures::Stream;
use std::pin::Pin;

use crate::config::Config;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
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

    pub async fn chat_stream(&self, messages: Vec<Message>) -> Result<TokenStream> {
        match self {
            Provider::Ollama(p) => p.chat_stream(messages).await,
            Provider::OpenAi(p) => p.chat_stream(messages).await,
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
}
