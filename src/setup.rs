use crate::config;
use crate::llm::{ollama, openai};
use crate::ui;
use anyhow::Result;
use std::io::{self, BufRead, Write};

const PROVIDERS: &[&str] = &["ollama", "openai"];

pub async fn run() -> Result<()> {
    let stdin = io::stdin();
    let path = config::config_path()?;
    let current = config::load_from_path(&path).unwrap_or_default();

    eprintln!("acm setup\n");

    // 1. Provider — validated before anything else is asked.
    let provider = loop {
        let answer = ask(&stdin, "Provider [ollama/openai]", &current.provider)?.to_lowercase();
        if PROVIDERS.contains(&answer.as_str()) {
            break answer;
        }
        eprintln!("  unknown provider \"{answer}\"; choose ollama or openai");
    };
    let default_url = config::default_api_url(&provider).unwrap_or_default();

    // 2. API URL
    let url_default = match &current.api_url {
        Some(url) if provider == current.provider => url.clone(),
        _ => default_url.to_string(),
    };
    let api_url = loop {
        let answer = ask(&stdin, "API URL", &url_default)?;
        match config::validate_url(&answer) {
            Ok(()) => break answer,
            Err(e) => eprintln!("  {e}"),
        }
    };

    // 3. API key (OpenAI-compatible only), read without echo.
    let api_key = if provider == "openai" {
        eprint!("API key (input hidden; Enter keeps the current one): ");
        io::stderr().flush()?;
        let key = ui::read_secret()?;
        if key.is_empty() && current.api_key.is_none() {
            eprintln!("warning: no API key set. Set it later with: acm config set api_key=<key>");
        }
        (!key.is_empty()).then_some(key)
    } else {
        None
    };

    // 4. Model — for Ollama, list what is installed.
    let installed = if provider == "ollama" {
        ollama_models(&api_url).await
    } else {
        None
    };
    if let Some(models) = &installed {
        if models.is_empty() {
            eprintln!("  no models installed on {api_url}");
        } else {
            eprintln!("  installed: {}", models.join(", "));
        }
    }
    let model_default = if provider == current.provider {
        current.model.clone()
    } else if provider == "ollama" {
        installed
            .as_ref()
            .and_then(|m| m.first().cloned())
            .unwrap_or_else(|| "llama3".to_string())
    } else {
        "gpt-4o".to_string()
    };
    let model = ask(&stdin, "Model", &model_default)?;

    // 5. Test connection
    eprint!("\nTesting connection to {api_url}...");
    io::stderr().flush()?;
    let key_for_test = api_key.as_deref().or(current.api_key.as_deref());
    match test_connection(&provider, &api_url, key_for_test).await {
        Ok(()) => eprintln!(" ok"),
        Err(e) => eprintln!(" failed: {e} (config saved anyway — check your settings)"),
    }
    if let Some(models) = &installed
        && !models.iter().any(|m| m == &model)
    {
        eprintln!("warning: model {model} is not installed. Run: ollama pull {model}");
    }

    // 6. Save. The URL is stored only when it differs from the provider
    //    default, so switching provider later does not inherit a stale URL.
    config::set_value(&path, "provider", &provider)?;
    config::set_value(&path, "model", &model)?;
    if api_url.trim().trim_end_matches('/') == default_url || api_url.trim().is_empty() {
        config::unset_value(&path, "api_url")?;
    } else {
        config::set_value(&path, "api_url", &api_url)?;
    }
    if let Some(key) = &api_key {
        config::set_value(&path, "api_key", key)?;
    }

    eprintln!("\nConfig saved to {}", path.display());
    eprintln!("Run `acm` to generate your first commit message.");
    Ok(())
}

fn ask(stdin: &io::Stdin, label: &str, default: &str) -> Result<String> {
    eprint!("{label} (default: {default}): ");
    io::stderr().flush()?;
    let mut line = String::new();
    stdin.lock().read_line(&mut line)?;
    let line = line.trim();
    Ok(if line.is_empty() {
        default.to_string()
    } else {
        line.to_string()
    })
}

/// Names of the models installed on an Ollama server, or `None` if it cannot
/// be reached.
async fn ollama_models(api_url: &str) -> Option<Vec<String>> {
    let url = format!("{}/api/tags", ollama::base_url(Some(api_url)));
    let response = crate::llm::http_client(5).get(url).send().await.ok()?;
    let value: serde_json::Value = response.json().await.ok()?;
    let mut names: Vec<String> = value
        .get("models")?
        .as_array()?
        .iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()))
        .map(str::to_string)
        .collect();
    names.sort();
    Some(names)
}

async fn test_connection(provider: &str, api_url: &str, api_key: Option<&str>) -> Result<()> {
    let client = crate::llm::http_client(5);
    let request = if provider == "ollama" {
        client.get(format!("{}/api/tags", ollama::base_url(Some(api_url))))
    } else {
        let mut req = client.get(openai::models_url(api_url));
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        req
    };
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("HTTP {}", response.status());
    }
    Ok(())
}
