use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub provider: String,
    pub model: String,
    pub api_url: Option<String>,
    pub api_key: Option<String>,
    /// Budget for the whole prompt sent to the model (system prompt, diff,
    /// instructions), in estimated tokens.
    pub max_input_tokens: usize,
    /// Cap on generated tokens (Ollama `num_predict`, OpenAI `max_tokens`).
    pub max_output_tokens: u32,
    pub temperature: f64,
    /// Per-read network timeout: how long to wait for the next streamed bytes.
    pub timeout_secs: u64,
    /// Ollama context window to request. Unset keeps the server default;
    /// a value different from the loaded model's context forces a reload.
    pub num_ctx: Option<u32>,
    pub emoji: bool,
    pub one_line: bool,
    pub language: String,
    pub diff_mode: String,
    /// Git pathspec patterns whose changes are never sent to the model.
    pub exclude: Vec<String>,
    /// Page the staged diff before generating in the interactive flow.
    pub show_diff: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            provider: "ollama".to_string(),
            model: "llama3".to_string(),
            api_url: None,
            api_key: None,
            max_input_tokens: 4096,
            max_output_tokens: 512,
            temperature: 0.2,
            timeout_secs: 120,
            num_ctx: None,
            emoji: false,
            one_line: false,
            language: "en".to_string(),
            diff_mode: "auto".to_string(),
            exclude: Vec::new(),
            show_diff: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Str,
    Bool,
    UInt,
    Float,
    List,
}

/// Every config key with its value type. `config set`, `config unset` and the
/// `ACM_<KEY>` environment overrides are all driven by this table.
const KEYS: &[(&str, Kind)] = &[
    ("provider", Kind::Str),
    ("model", Kind::Str),
    ("api_url", Kind::Str),
    ("api_key", Kind::Str),
    ("max_input_tokens", Kind::UInt),
    ("max_output_tokens", Kind::UInt),
    ("temperature", Kind::Float),
    ("timeout_secs", Kind::UInt),
    ("num_ctx", Kind::UInt),
    ("emoji", Kind::Bool),
    ("one_line", Kind::Bool),
    ("language", Kind::Str),
    ("diff_mode", Kind::Str),
    ("exclude", Kind::List),
    ("show_diff", Kind::Bool),
];

fn key_kind(key: &str) -> Option<Kind> {
    KEYS.iter().find(|(k, _)| *k == key).map(|(_, kind)| *kind)
}

fn known_keys() -> String {
    KEYS.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")
}

/// Default base URL for a provider. Used to decide whether a stored `api_url`
/// is just the default (and can be dropped when the provider changes).
pub fn default_api_url(provider: &str) -> Option<&'static str> {
    match provider {
        "ollama" => Some("http://localhost:11434"),
        "openai" => Some("https://api.openai.com"),
        _ => None,
    }
}

/// Config file location: `$ACM_CONFIG`, else `<config dir>/acm/config.toml`
/// (`~/.config` on Linux, `~/Library/Application Support` on macOS,
/// `%APPDATA%` on Windows).
pub fn config_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("ACM_CONFIG")
        && !p.trim().is_empty()
    {
        return Ok(PathBuf::from(p));
    }
    let dir = dirs::config_dir()
        .context("cannot determine the user config directory; set ACM_CONFIG to a file path")?;
    Ok(dir.join("acm").join("config.toml"))
}

/// Load config from a specific path. Returns defaults if file is missing.
/// Returns a clear error if the file exists but is invalid.
pub fn load_from_path(path: &Path) -> Result<Config> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    let cfg: Config = toml::from_str(&content)
        .map_err(|e| anyhow::anyhow!("Invalid TOML in config file: {}: {e}", path.display()))?;
    validate(cfg).with_context(|| format!("Invalid config file: {}", path.display()))
}

/// Load config from the default path and apply `ACM_*` environment overrides.
pub fn load() -> Result<Config> {
    let cfg = load_from_path(&config_path()?)?;
    let cfg = apply_overrides(cfg, |var| std::env::var(var).ok())?;
    validate(cfg)
}

fn env_var_name(key: &str) -> String {
    format!("ACM_{}", key.to_uppercase())
}

/// Apply `ACM_<KEY>` overrides. `lookup` returns the variable's value, which
/// keeps this testable without touching the process environment.
///
/// An empty value means "no override". An unparsable value is an error naming
/// the variable — the same strictness the config file gets.
pub fn apply_overrides(cfg: Config, lookup: impl Fn(&str) -> Option<String>) -> Result<Config> {
    let mut table = toml::Table::try_from(&cfg).context("failed to serialize config")?;
    let mut changed = false;
    for (key, kind) in KEYS {
        let var = env_var_name(key);
        let Some(raw) = lookup(&var) else { continue };
        if raw.trim().is_empty() {
            continue;
        }
        let value = parse_value(*kind, &raw).with_context(|| format!("invalid {var}"))?;
        table.insert(key.to_string(), value);
        changed = true;
    }
    if !changed {
        return Ok(cfg);
    }
    table
        .try_into::<Config>()
        .context("invalid ACM_* environment override")
}

fn parse_bool(raw: &str) -> Result<bool> {
    match raw.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => bail!("expected true/false (or 1/0, yes/no, on/off), got \"{other}\""),
    }
}

fn parse_value(kind: Kind, raw: &str) -> Result<toml::Value> {
    let trimmed = raw.trim();
    Ok(match kind {
        Kind::Str => toml::Value::String(trimmed.to_string()),
        Kind::Bool => toml::Value::Boolean(parse_bool(trimmed)?),
        Kind::UInt => {
            let n: u64 = trimmed
                .parse()
                .with_context(|| format!("expected a whole number, got \"{trimmed}\""))?;
            let n = i64::try_from(n).context("number too large")?;
            toml::Value::Integer(n)
        }
        Kind::Float => {
            let f: f64 = trimmed
                .parse()
                .with_context(|| format!("expected a number, got \"{trimmed}\""))?;
            if !f.is_finite() {
                bail!("expected a finite number, got \"{trimmed}\"");
            }
            toml::Value::Float(f)
        }
        Kind::List => toml::Value::Array(
            trimmed
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| toml::Value::String(s.to_string()))
                .collect(),
        ),
    })
}

fn validate(cfg: Config) -> Result<Config> {
    match cfg.provider.as_str() {
        "ollama" | "openai" => {}
        other => bail!("unknown provider: {other}. Use \"ollama\" or \"openai\"."),
    }

    match cfg.diff_mode.as_str() {
        "auto" | "full" | "compact" | "budgeted" | "stat" => {}
        other => bail!(
            "unknown diff_mode: {other}. Use \"auto\", \"full\", \"compact\", \"budgeted\", or \"stat\"."
        ),
    }

    if cfg.max_input_tokens < 512 {
        bail!("max_input_tokens must be at least 512");
    }
    if cfg.max_output_tokens < 16 {
        bail!("max_output_tokens must be at least 16");
    }
    if !(0.0..=2.0).contains(&cfg.temperature) {
        bail!("temperature must be between 0 and 2");
    }
    if cfg.timeout_secs == 0 {
        bail!("timeout_secs must be greater than 0");
    }
    if let Some(n) = cfg.num_ctx
        && n < 512
    {
        bail!("num_ctx must be at least 512");
    }
    if let Some(url) = &cfg.api_url {
        validate_url(url)?;
    }
    if cfg.model.trim().is_empty() {
        bail!("model must not be empty");
    }
    if cfg.exclude.iter().any(|p| p.trim().is_empty()) {
        bail!("exclude patterns must not be empty");
    }

    Ok(cfg)
}

/// An API URL must be an absolute http(s) URL with a host.
pub fn validate_url(url: &str) -> Result<()> {
    let url = url.trim();
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"));
    match rest {
        Some(r) if !r.is_empty() && !r.starts_with('/') => Ok(()),
        _ => bail!("api_url must start with http:// or https:// and name a host, got \"{url}\""),
    }
}

/// The config file as an editable document, so `config set`/`unset` keep the
/// user's comments and layout.
fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    if !path.exists() {
        return Ok(toml_edit::DocumentMut::new());
    }
    let existing = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    existing
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("Invalid TOML in config file: {}", path.display()))
}

fn to_item(parsed: toml::Value) -> toml_edit::Item {
    use toml_edit::value;
    match parsed {
        toml::Value::String(s) => value(s),
        toml::Value::Integer(i) => value(i),
        toml::Value::Float(f) => value(f),
        toml::Value::Boolean(b) => value(b),
        toml::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                if let toml::Value::String(s) = item {
                    array.push(s);
                }
            }
            value(array)
        }
        other => value(other.to_string()),
    }
}

/// Validate the document as a config, then write it atomically with
/// owner-only permissions (the file may hold an API key).
fn write_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    let output = doc.to_string();
    let cfg: Config = toml::from_str(&output).context("Invalid config value")?;
    validate(cfg)?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create directories for: {}", path.display()))?;
    // NamedTempFile is created 0600 on unix; persist() renames it into place.
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("Failed to create a temporary file in {}", parent.display()))?;
    tmp.write_all(output.as_bytes())?;
    tmp.flush()?;
    tmp.persist(path)
        .with_context(|| format!("Failed to write config file: {}", path.display()))?;
    Ok(())
}

/// Set `key` to `raw` in the config file at `path`, typed by the key's schema.
/// Returns an optional note for the user (e.g. a dropped `api_url`).
pub fn set_value(path: &Path, key: &str, raw: &str) -> Result<Option<String>> {
    let Some(kind) = key_kind(key) else {
        bail!("unknown config key: {key}. Known keys: {}", known_keys());
    };
    let value = parse_value(kind, raw).with_context(|| format!("invalid value for {key}"))?;
    let mut doc = read_doc(path)?;
    let mut note = None;

    if key == "provider" {
        let old_provider = doc
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("ollama")
            .to_string();
        let new_provider = value.as_str().unwrap_or_default();
        let stored_url = doc.get("api_url").and_then(|v| v.as_str());
        if new_provider != old_provider
            && let (Some(url), Some(default)) = (stored_url, default_api_url(&old_provider))
            && url.trim_end_matches('/') == default
        {
            doc.remove("api_url");
            note = Some(format!(
                "removed api_url (it was the {old_provider} default, {default})"
            ));
        }
    }

    doc[key] = to_item(value);
    write_doc(path, &doc)?;
    Ok(note)
}

/// Remove `key` from the config file so its default applies again.
/// Returns whether the key was present.
pub fn unset_value(path: &Path, key: &str) -> Result<bool> {
    if key_kind(key).is_none() {
        bail!("unknown config key: {key}. Known keys: {}", known_keys());
    }
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = read_doc(path)?;
    let present = doc.remove(key).is_some();
    if present {
        write_doc(path, &doc)?;
    }
    Ok(present)
}

/// The value to echo after `config set`; secrets are masked.
pub fn display_value(key: &str, raw: &str) -> String {
    if key == "api_key" {
        "(set)".to_string()
    } else {
        raw.trim().to_string()
    }
}

/// Return a human-readable display string, masking api_key.
pub fn display(cfg: &Config) -> String {
    let api_key_display = match &cfg.api_key {
        Some(_) => "(set)".to_string(),
        None => "(not set)".to_string(),
    };
    let api_url_display = match &cfg.api_url {
        Some(url) => url.clone(),
        None => format!(
            "(not set, default {})",
            default_api_url(&cfg.provider).unwrap_or("-")
        ),
    };
    let num_ctx_display = cfg
        .num_ctx
        .map(|n| n.to_string())
        .unwrap_or_else(|| "(not set, server default)".to_string());
    let exclude_display = if cfg.exclude.is_empty() {
        "(none)".to_string()
    } else {
        cfg.exclude.join(", ")
    };

    let rows: [(&str, String); 15] = [
        ("provider", cfg.provider.clone()),
        ("model", cfg.model.clone()),
        ("api_url", api_url_display),
        ("api_key", api_key_display),
        ("max_input_tokens", cfg.max_input_tokens.to_string()),
        ("max_output_tokens", cfg.max_output_tokens.to_string()),
        ("temperature", cfg.temperature.to_string()),
        ("timeout_secs", cfg.timeout_secs.to_string()),
        ("num_ctx", num_ctx_display),
        ("emoji", cfg.emoji.to_string()),
        ("one_line", cfg.one_line.to_string()),
        ("language", cfg.language.clone()),
        ("diff_mode", cfg.diff_mode.clone()),
        ("exclude", exclude_display),
        ("show_diff", cfg.show_diff.to_string()),
    ];
    rows.iter()
        .map(|(k, v)| format!("{k:<17}= {v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;
    use tempfile::NamedTempFile;
    use tempfile::TempDir;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn test_default_config_ollama_first() {
        let cfg = Config::default();
        assert_eq!(cfg.provider, "ollama");
        assert_eq!(cfg.model, "llama3");
        assert!(cfg.api_url.is_none());
        assert!(cfg.api_key.is_none());
        assert_eq!(cfg.max_input_tokens, 4096);
        assert_eq!(cfg.max_output_tokens, 512);
        assert_eq!(cfg.timeout_secs, 120);
        assert!(cfg.num_ctx.is_none());
        assert!(!cfg.emoji);
        assert!(!cfg.one_line);
        assert_eq!(cfg.language, "en");
        assert_eq!(cfg.diff_mode, "auto");
        assert!(cfg.exclude.is_empty());
        assert!(cfg.show_diff);
    }

    #[test]
    fn test_partial_toml_parsing() {
        let toml_str = "provider = \"openai\"\nmodel = \"gpt-4o\"\n";
        let cfg: Config = toml::from_str(toml_str).expect("should parse");
        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.model, "gpt-4o");
        assert_eq!(cfg.max_input_tokens, 4096);
        assert_eq!(cfg.language, "en");
        assert!(!cfg.emoji);
    }

    #[test]
    fn test_load_from_toml_file() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            "provider = \"openai\"\nmodel = \"gpt-4o\"\napi_key = \"sk-test\"\nmax_input_tokens = 8192\nemoji = true\nexclude = [\"*.lock\"]"
        )
        .unwrap();
        let cfg = load_from_path(f.path()).unwrap();
        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-test"));
        assert_eq!(cfg.max_input_tokens, 8192);
        assert!(cfg.emoji);
        assert_eq!(cfg.exclude, vec!["*.lock".to_string()]);
    }

    #[test]
    fn test_missing_file_returns_defaults() {
        let dir = TempDir::new().unwrap();
        let cfg = load_from_path(&dir.path().join("missing.toml")).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn env_overrides_are_typed_by_key() {
        let cfg = apply_overrides(
            Config::default(),
            env(&[
                ("ACM_PROVIDER", "openai"),
                ("ACM_MODEL", "gpt-4o-mini"),
                ("ACM_API_KEY", "sk-test-123"),
                ("ACM_MAX_INPUT_TOKENS", "16384"),
                ("ACM_EMOJI", "1"),
                ("ACM_ONE_LINE", "yes"),
                ("ACM_LANGUAGE", "ro"),
                ("ACM_TEMPERATURE", "0.7"),
                ("ACM_EXCLUDE", "*.lock, dist/*"),
                ("ACM_SHOW_DIFF", "off"),
                ("ACM_NUM_CTX", "8192"),
            ]),
        )
        .unwrap();
        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.model, "gpt-4o-mini");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-test-123"));
        assert_eq!(cfg.max_input_tokens, 16384);
        assert!(cfg.emoji);
        assert!(cfg.one_line);
        assert_eq!(cfg.language, "ro");
        assert!((cfg.temperature - 0.7).abs() < 1e-9);
        assert_eq!(
            cfg.exclude,
            vec!["*.lock".to_string(), "dist/*".to_string()]
        );
        assert!(!cfg.show_diff);
        assert_eq!(cfg.num_ctx, Some(8192));
    }

    #[test]
    fn empty_env_value_is_no_override() {
        let cfg = apply_overrides(
            Config::default(),
            env(&[("ACM_API_URL", ""), ("ACM_MODEL", "  ")]),
        )
        .unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn invalid_env_value_is_an_error_naming_the_variable() {
        let err = apply_overrides(Config::default(), env(&[("ACM_EMOJI", "maybe")])).unwrap_err();
        assert!(format!("{err:#}").contains("ACM_EMOJI"), "{err:#}");
        let err =
            apply_overrides(Config::default(), env(&[("ACM_MAX_INPUT_TOKENS", "8k")])).unwrap_err();
        assert!(
            format!("{err:#}").contains("ACM_MAX_INPUT_TOKENS"),
            "{err:#}"
        );
    }

    #[test]
    fn test_invalid_toml_error_mentions_file() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "this is not = valid toml ][[[").unwrap();
        let err = load_from_path(f.path()).unwrap_err();
        let path_str = f.path().to_string_lossy().to_string();
        assert!(err.to_string().contains(&path_str), "Got: {err}");
    }

    #[test]
    fn test_set_value_writes_to_toml() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        set_value(&path, "provider", "openai").unwrap();
        set_value(&path, "model", "gpt-4o").unwrap();
        set_value(&path, "emoji", "true").unwrap();
        set_value(&path, "max_input_tokens", "8192").unwrap();
        set_value(&path, "exclude", "*.lock,dist/*").unwrap();

        let cfg = load_from_path(&path).unwrap();
        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.model, "gpt-4o");
        assert!(cfg.emoji);
        assert_eq!(cfg.max_input_tokens, 8192);
        assert_eq!(cfg.exclude.len(), 2);
    }

    #[test]
    fn set_value_types_by_key_not_by_value() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        // Numeric-looking strings stay strings for string keys.
        set_value(&path, "model", "123").unwrap();
        set_value(&path, "api_key", "4567").unwrap();
        set_value(&path, "emoji", "true").unwrap();
        set_value(&path, "max_input_tokens", "4096").unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("model = \"123\""), "{content}");
        assert!(content.contains("emoji = true"), "{content}");
        assert!(content.contains("max_input_tokens = 4096"), "{content}");
        let cfg = load_from_path(&path).unwrap();
        assert_eq!(cfg.model, "123");
        assert_eq!(cfg.api_key.as_deref(), Some("4567"));
    }

    #[test]
    fn set_value_rejects_wrongly_typed_values() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        assert!(set_value(&path, "emoji", "maybe").is_err());
        assert!(set_value(&path, "max_input_tokens", "-1").is_err());
        assert!(!path.exists(), "nothing may be written on a rejected value");
    }

    #[test]
    fn test_set_value_creates_parent_dirs() {
        let dir = TempDir::new().unwrap();
        let nested_path = dir.path().join("deep").join("nested").join("config.toml");
        set_value(&nested_path, "provider", "ollama").unwrap();
        assert!(nested_path.exists());
        assert_eq!(load_from_path(&nested_path).unwrap().provider, "ollama");
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = \"x\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        set_value(&path, "api_key", "sk-secret").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "config holding a key must be 0600, got {mode:o}"
        );
    }

    #[test]
    fn unset_value_restores_default() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        set_value(&path, "api_url", "http://example:1234").unwrap();
        assert!(unset_value(&path, "api_url").unwrap());
        assert!(!unset_value(&path, "api_url").unwrap());
        assert!(load_from_path(&path).unwrap().api_url.is_none());
        assert!(unset_value(&path, "nope").is_err());
    }

    #[test]
    fn switching_provider_drops_the_old_default_url() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        set_value(&path, "provider", "ollama").unwrap();
        set_value(&path, "api_url", "http://localhost:11434/").unwrap();

        let note = set_value(&path, "provider", "openai").unwrap();
        assert!(note.is_some());
        let cfg = load_from_path(&path).unwrap();
        assert_eq!(cfg.provider, "openai");
        assert!(cfg.api_url.is_none());
    }

    #[test]
    fn switching_provider_keeps_a_custom_url() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        set_value(&path, "api_url", "http://gpu-box:11434").unwrap();
        let note = set_value(&path, "provider", "openai").unwrap();
        assert!(note.is_none());
        let cfg = load_from_path(&path).unwrap();
        assert_eq!(cfg.api_url.as_deref(), Some("http://gpu-box:11434"));
    }

    #[test]
    fn test_display_masks_api_key() {
        let cfg = Config {
            api_key: Some("super-secret-key".to_string()),
            ..Config::default()
        };
        let out = display(&cfg);
        assert!(!out.contains("super-secret-key"));
        assert!(out.contains("(set)"));
        assert_eq!(display_value("api_key", "super-secret-key"), "(set)");
        assert_eq!(display_value("model", " x "), "x");
    }

    #[test]
    fn test_display_shows_not_set_when_no_api_key() {
        let out = display(&Config::default());
        assert!(out.contains("(not set)"));
        assert!(out.contains("show_diff"));
    }

    #[test]
    fn test_load_rejects_unknown_provider() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, r#"provider = "anthropic""#).unwrap();
        let err = load_from_path(f.path()).unwrap_err();
        assert!(format!("{err:#}").contains("unknown provider"), "{err:#}");
    }

    #[test]
    fn test_budgeted_diff_mode_accepted() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        set_value(&path, "diff_mode", "budgeted").unwrap();
        assert_eq!(load_from_path(&path).unwrap().diff_mode, "budgeted");
    }

    #[test]
    fn test_set_value_rejects_invalid_diff_mode() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let err = set_value(&path, "diff_mode", "staged").unwrap_err();
        assert!(format!("{err:#}").contains("unknown diff_mode"), "{err:#}");
    }

    #[test]
    fn test_set_value_rejects_unknown_key() {
        let dir = TempDir::new().unwrap();
        let err = set_value(&dir.path().join("c.toml"), "modle", "gpt-4o").unwrap_err();
        assert!(err.to_string().contains("unknown config key"), "{err}");
    }

    #[test]
    fn test_load_rejects_unknown_key() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, r#"modle = "gpt-4o""#).unwrap();
        let err = load_from_path(f.path()).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn validation_bounds() {
        let bad = [
            Config {
                max_input_tokens: 100,
                ..Config::default()
            },
            Config {
                temperature: 3.0,
                ..Config::default()
            },
            Config {
                timeout_secs: 0,
                ..Config::default()
            },
            Config {
                num_ctx: Some(10),
                ..Config::default()
            },
            Config {
                exclude: vec![" ".into()],
                ..Config::default()
            },
            Config {
                api_url: Some("ollama".into()),
                ..Config::default()
            },
            Config {
                api_url: Some("http://".into()),
                ..Config::default()
            },
        ];
        for cfg in bad {
            assert!(validate(cfg.clone()).is_err(), "should reject {cfg:?}");
        }
    }

    #[test]
    fn every_key_has_an_env_var_and_round_trips() {
        for (key, _) in KEYS {
            assert!(env_var_name(key).starts_with("ACM_"));
        }
        // Default config serializes to a table that deserializes back.
        let table = toml::Table::try_from(Config::default()).unwrap();
        let back: Config = table.try_into().unwrap();
        assert_eq!(back, Config::default());
    }

    #[test]
    fn set_and_unset_keep_comments() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my acm settings\nmodel = \"x\"\n\n# local server\napi_url = \"http://gpu:11434\"\n",
        )
        .unwrap();
        set_value(&path, "emoji", "true").unwrap();
        set_value(&path, "model", "y").unwrap();
        unset_value(&path, "api_url").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("# my acm settings"), "{content}");
        assert!(content.contains("model = \"y\""), "{content}");
        assert!(content.contains("emoji = true"), "{content}");
        assert!(!content.contains("api_url"), "{content}");
    }
}
