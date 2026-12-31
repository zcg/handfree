//! The person's settings ($FREEHAND_HOME/config.json): what a new session's config.json is made from, which folders
//! they trust, and the shared read-modify-write lock FreeHand uses for the file.

use crate::config::{Config, truthy};
use crate::home::{self, FileLock, atomic_write_json, read_json};
use crate::providers::ProviderKind;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
const USER_SETTINGS: [&str; 28] = [
    "model",
    "reasoning_effort",
    "api_base",
    "auth",
    "api_key_env",
    "bash_timeout_s",
    "tool_concurrency",
    "request_extra",
    // The shell commands run in. It is a machine-level choice rather than a per-connection one, so it is copied
    // into every new session whatever provider is active: `shell` in ~/.freehand/config.json then decides what
    // the model is told to write, and what the bash tool actually starts.
    "shell",
    "shell_environment_policy",
    "retry_budget_s",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "progress_updates",
    "next_question",
    "request_user_input",
    "send_reasoning",
    "image_max_bytes",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
    "extra_skill_roots",
    "cache_keepalive_s",
    "cache_keepalive_max",
];
pub const PROVIDER_SETTINGS: [&str; 10] = [
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "service_tier",
];
/// What a connection profile (`connections` in config.json) records of the flat settings.
pub const CONNECTION_SETTINGS: [&str; 13] = [
    "provider",
    "gateway",
    "reasoning_effort",
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "service_tier",
];
const CONTEXT_WINDOWS: &[(&str, i64)] = &[
    ("gpt-6.2-astra", 1050000),
    ("gpt-6.2-sol", 1050000),
    ("gpt-6.1-terra", 1050000),
    ("gpt-6.1-sol", 500000),
    ("gpt-6-astra", 272000),
    ("gpt-6-sol", 272000),
    ("gpt-6-luna", 272000),
    ("gpt-5.6-sol", 272000),
    ("gpt-5.6-terra", 272000),
    ("gpt-5.6-luna", 272000),
    ("claude-fable-5-2", 1000000),
    ("claude-fable-5-1", 1000000),
    ("claude-fable-5", 1000000),
    ("claude-opus-5-5", 1000000),
    ("claude-opus-5", 1000000),
    ("claude-opus-4-8", 1000000),
    ("claude-opus-4-7", 1000000),
    ("claude-opus-4-6", 1000000),
    ("claude-sonnet-4-6", 1000000),
    ("claude-sonnet-5-5", 1000000),
    ("claude-sonnet-5", 1000000),
    ("claude-haiku-5-5", 1000000),
    ("claude-haiku-4-5", 200000),
    ("claude-sonnet-4-5", 200000),
    ("claude-opus-4-5", 200000),
    ("gemini-4-neon", 1048576),
    ("gemini-4-hydrogen", 1048576),
    ("gemini-4-carbon", 1048576),
    ("gemini-4-argon", 1048576),
    ("gemini-3.8-flash", 1048576),
    ("gemini-3.1-pro-preview", 1048576),
    ("gemini-2.5-pro", 1048576),
    ("gemini-2.5-flash", 1048576),
    ("deepseek-v4-pro", 1048576),
    ("deepseek-v4.1-flash", 1048576),
    ("deepseek-v4-flash", 1048576),
    ("deepseek-chat", 128000),
    ("deepseek-reasoner", 128000),
    ("kimi-k3.1-pro", 1048576),
    ("kimi-k3", 1048576),
    ("kimi-k2.7-code", 262144),
    ("kimi-k2.6", 262144),
    ("qwen4-max", 1000000),
    ("qwen3.8-max", 1000000),
    ("qwen3.8-flash", 1000000),
    ("glm-5.3", 1048576),
    ("glm-5.3-flash", 1048576),
    ("glm-5", 200000),
    ("glm-4.7", 200000),
    ("MiniMax-M3", 1000000),
    ("MiniMax-M3.1-Flash", 1048576),
    ("minimax-m3", 1000000),
    ("minimax-m3.1-flash", 1048576),
    ("mistral-large-4", 1048576),
    ("mistral-large-4-0", 1048576),
    ("devstral-2512", 262144),
    ("gpt-oss-120b", 131072),
    ("grok-4.7", 500000),
    ("grok-4.6", 500000),
    ("grok-4.5", 500000),
    ("grok-4", 256000),
];

pub fn settings_path() -> PathBuf {
    home::home().join("config.json")
}

/// The person's settings; empty when there is no file. A file that is not a JSON object is an error that says
/// where and why, so nothing goes on as if the settings were the defaults (and nothing writes over the file).
pub fn read_settings() -> Result<Map<String, Value>, String> {
    let path = settings_path();
    // Windows can briefly deny reads while a state file is replaced. Do not treat it as missing or corrupt.
    let mut last = None;
    let raw = {
        let mut found = None;
        for attempt in 0..40 {
            match std::fs::read(&path) {
                Err(e)
                    if cfg!(windows)
                        && e.kind() == std::io::ErrorKind::PermissionDenied
                        && attempt < 39 =>
                {
                    last = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(if attempt < 20 { 5 } else { 20 }));
                }
                other => {
                    found = Some(other);
                    break;
                }
            }
        }
        match found {
            Some(other) => other,
            None => Err(last.unwrap_or_else(|| std::io::Error::other("settings could not be read"))),
        }
    };
    let text = match raw {
        Ok(raw) => String::from_utf8(raw)
            .map_err(|e| format!("{} cannot be read ({e}).", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{} cannot be read ({e}).", path.display())),
    };
    let data: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "{} is not valid JSON (line {}, column {}: {e}). Fix it, or move the file away to start from the defaults.",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    let Value::Object(data) = data else {
        let kind = match data {
            Value::Array(_) => "list",
            Value::String(_) => "str",
            Value::Number(_) => "number",
            Value::Bool(_) => "bool",
            _ => "NoneType",
        };
        return Err(format!(
            "{} must hold a JSON object ({{...}}), not {kind}. Fix it, or move the file away to start from the defaults.",
            path.display()
        ));
    };
    crate::compaction::validate(data.get("compaction").unwrap_or(&Value::Null))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(data)
}

/// The settings, or none when the file cannot be used (the command line refuses to start with such a file).
pub fn load_settings() -> Map<String, Value> {
    read_settings().unwrap_or_default()
}

/// The `gateway` setting, when it names an `api_base`.
pub fn gateway(settings: &Map<String, Value>) -> Option<&Map<String, Value>> {
    settings
        .get("gateway")
        .and_then(Value::as_object)
        .filter(|g| g.get("api_base").is_some_and(truthy))
}

/// Holds config.json's lock for read-modify-write across concurrent processes.
pub fn lock() -> std::io::Result<FileLock> {
    FileLock::acquire(&home::home().join("config.lock"), true)?
        .ok_or_else(|| std::io::Error::other("config.lock"))
}

pub fn write_settings(data: &Map<String, Value>) -> std::io::Result<()> {
    atomic_write_json(&settings_path(), &Value::Object(data.clone()))
}

pub fn connection_config(settings: &Map<String, Value>) -> Map<String, Value> {
    CONNECTION_SETTINGS
        .iter()
        .filter_map(|k| Some((k.to_string(), settings.get(*k)?.clone())))
        .collect()
}

/// Keeps the active connection profile in step with the flat settings, which older writers change directly.
pub fn sync_connection(data: &mut Map<String, Value>) {
    let Some(id) = data
        .get("active_connection")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
    else {
        return;
    };
    let config = Value::Object(connection_config(data));
    if let Some(profile) = data
        .get_mut("connections")
        .and_then(|p| p.get_mut(&id))
        .and_then(Value::as_object_mut)
    {
        profile.insert("config".into(), config);
    }
}

/// Sets one key under the lock, refusing to replace a file it could not read.
pub fn save_setting(key: &str, value: Value) -> Result<(), String> {
    let _lock = lock().map_err(|e| format!("config.lock cannot be opened ({e})."))?;
    let mut data = read_settings()?;
    data.insert(key.to_string(), value);
    sync_connection(&mut data);
    write_settings(&data)
        .map_err(|e| format!("{} cannot be written ({e}).", settings_path().display()))
}

/// What `gateway.model_providers` may hold: model IDs or prefixes ending in `*` mapped to a protocol.
pub fn validate_model_providers(rules: &Value) -> Result<(), String> {
    let message = "gateway.model_providers must map model IDs or prefixes ending in * to openai-responses, openai-chat or anthropic.";
    let Some(rules) = rules.as_object() else {
        return Err(message.into());
    };
    for (pattern, provider) in rules {
        let shaped = !pattern.is_empty()
            && pattern.chars().count() <= 1000
            && pattern.trim() == pattern
            && !pattern.chars().rev().skip(1).any(|c| c == '*')
            && provider
                .as_str()
                .is_some_and(|p| matches!(p, "openai-responses" | "openai-chat" | "anthropic"));
        if !shaped {
            return Err(message.into());
        }
    }
    Ok(())
}

/// A gateway can prefix a model with a deployment name. Match whole family names, including versions like Qwen3.
fn gateway_chat_family(slug: &str) -> bool {
    const FAMILIES: [&str; 17] = [
        "deepseek", "kimi", "moonshot", "qwen", "qwq", "glm", "chatglm", "minimax", "grok", "gpt-oss",
        "llama", "gemma", "phi", "mistral", "mixtral", "codestral", "devstral",
    ];
    const MORE: [&str; 2] = ["ministral", "pixtral"];
    let low = slug.to_lowercase();
    for i in 0..low.len() {
        if i > 0 && !matches!(low.as_bytes()[i - 1], b'-' | b'.' | b'_') {
            continue;
        }
        let rest = &low[i..];
        let hit = FAMILIES.iter().chain(MORE.iter()).any(|family| {
            rest.strip_prefix(family).is_some_and(|after| {
                after.is_empty()
                    || after.starts_with(['-', '.', '_', ':'])
                    || after.as_bytes()[0].is_ascii_digit()
            })
        });
        if hit {
            return true;
        }
    }
    false
}

/// The protocol a gateway uses for `model`, before account pinning. Exact IDs win, then the longest matching
/// prefix ending in `*`, then the built-in family defaults.
pub fn gateway_provider(model: &str, gw: &Map<String, Value>) -> String {
    if let Some(rules) = gw.get("model_providers").and_then(Value::as_object) {
        if let Some(provider) = rules.get(model).and_then(Value::as_str) {
            return provider.to_string();
        }
        let mut best: Option<(&str, &str)> = None;
        for (pattern, provider) in rules {
            let Some(prefix) = pattern.strip_suffix('*') else { continue };
            if model.starts_with(prefix)
                && provider.as_str().is_some()
                && best.is_none_or(|(key, _)| pattern.len() > key.len())
            {
                best = Some((pattern, provider.as_str().unwrap_or_default()));
            }
        }
        if let Some((_, provider)) = best {
            return provider.to_string();
        }
    }
    if model.to_lowercase().contains("claude-") {
        return "anthropic".into();
    }
    let slug = model
        .split('@')
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    if model.to_lowercase().contains("gemini-") || gateway_chat_family(slug) {
        return "openai-chat".into();
    }
    "openai-responses".into()
}

/// Provider settings for `model` through a gateway. A `provider` in the gateway is taken as given; without one the
/// protocol follows `gateway_provider`: Claude models take the Messages API at the base without /v1 (or at
/// `anthropic_api_base`), common chat families Chat Completions, the rest the Responses API.
pub fn gateway_route(model: &str, gw: &Map<String, Value>) -> Map<String, Value> {
    let base = gw
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let mut route = Map::new();
    let null = Value::Null;
    // Saying which protocol to speak beats inferring it from the model's name, which only works for the vendors
    // whose model names Handfree happens to recognise.
    let explicit = gw
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let (provider, api_base) = if let Some(explicit) = explicit {
        (explicit.to_string(), json!(base))
    } else {
        let provider = gateway_provider(model, gw);
        if provider == "anthropic" {
            let anthropic = gw.get("anthropic_api_base").filter(|v| truthy(v)).cloned();
            let stripped = base.strip_suffix("/v1").unwrap_or(&base).to_string();
            (provider, anthropic.unwrap_or_else(|| json!(stripped)))
        } else {
            (provider, json!(base))
        }
    };
    route.insert("provider".into(), json!(provider));
    if provider != "anthropic" {
        route.insert("api_base".into(), api_base.clone());
    }
    route.insert(
        "api_key_env".into(),
        gw.get("api_key_env").unwrap_or(&null).clone(),
    );
    route.insert("auth".into(), json!("api_key"));
    route.insert(
        "accounts".into(),
        gw.get("accounts").unwrap_or(&null).clone(),
    );
    if provider == "anthropic" {
        route.insert("api_base".into(), api_base);
    }
    route
}

/// `models.json` parsed once per change. The picker looks up thousands of models in a row, and parsing the file
/// for each one (or cloning the whole map) was what made opening it slow.
type ModelsEntry = (PathBuf, (u64, Option<SystemTime>), Arc<Map<String, Value>>);

static MODELS_CACHE: Mutex<Option<ModelsEntry>> = Mutex::new(None);

pub fn models_cache() -> Arc<Map<String, Value>> {
    with_models(Arc::clone)
}

/// Reads `models.json` under one lock and a cheap freshness stamp, so a caller that only needs a few fields does
/// not clone the whole map.
pub fn with_models<T>(look: impl FnOnce(&Arc<Map<String, Value>>) -> T) -> T {
    let path = home::home().join("models.json");
    let stamp = std::fs::metadata(&path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
        .unwrap_or((0, None));
    let mut slot = MODELS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let stale = slot
        .as_ref()
        .is_none_or(|(cached, at, _)| cached != &path || *at != stamp);
    if stale {
        let map = match read_json(&path) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        *slot = Some((path, stamp, Arc::new(map)));
    }
    let cache = &slot.as_ref().expect("the cache was just filled").2;
    look(cache)
}

/// The model's context window: models.json's cached figure, else the built-in table.
pub fn context_window(model: &str) -> Option<i64> {
    with_models(|cache| context_window_in(cache, model))
}

/// `context_window` against a cache the caller already holds, for a whole list of models.
pub fn context_window_in(cache: &Map<String, Value>, model: &str) -> Option<i64> {
    let cached = cache
        .get("models")
        .and_then(|m| m.get(model))
        .and_then(|e| e.get("context_window"));
    if let Some(window) = cached.filter(|w| truthy(w)).and_then(Value::as_i64) {
        return Some(window);
    }
    let bm = crate::pricing::base_model(model);
    let lookup = |name: &str| {
        CONTEXT_WINDOWS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, w)| *w)
    };
    lookup(model)
        .or_else(|| lookup(&bm))
        .or_else(|| lookup(&bm.to_lowercase()))
}

/// Only explicitly configured per-model options override connection defaults.
fn model_changes(config: &Map<String, Value>, model: &str) -> Map<String, Value> {
    let options = config
        .get("model_options")
        .filter(|o| truthy(o))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let defaults = config
        .get("model_defaults")
        .filter(|d| truthy(d))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut changed = Map::new();
    if options.as_object().is_none_or(Map::is_empty) {
        let window = defaults["context_window"].clone();
        let window = if truthy(&window) {
            window
        } else {
            json!(context_window(model))
        };
        changed.insert("context_window".into(), window);
        return changed;
    }
    for k in ["context_window", "max_output_tokens", "request_extra"] {
        changed.insert(k.into(), defaults.get(k).cloned().unwrap_or(Value::Null));
    }
    changed.insert(
        "reasoning_effort".into(),
        defaults
            .get("reasoning_effort")
            .cloned()
            .unwrap_or_else(|| json!("high")),
    );
    if let Some(Value::Object(mine)) = options.get(model) {
        for (k, v) in mine {
            if !v.is_null() {
                changed.insert(k.clone(), v.clone());
            }
        }
    }
    if !changed.get("context_window").is_some_and(truthy) {
        changed.insert("context_window".into(), json!(context_window(model)));
    }
    changed
}

fn default_model(kind: ProviderKind) -> Value {
    match kind {
        ProviderKind::Responses => json!(DEFAULT_MODEL),
        ProviderKind::Anthropic => json!("claude-opus-5-5"),
        ProviderKind::Chat => Value::Null,
    }
}

/// Apply `--model` and `--effort` to a resumed session's config for this run. A new model brings its own
/// context window and output limits, so the context meter and compaction follow the model in use; repeating the
/// saved model is not a switch and keeps the session's own settings.
pub fn apply_run_overrides(config: &mut crate::config::Config, overrides: &Map<String, Value>) {
    if overrides.is_empty() {
        return;
    }
    if let Some(model) = overrides.get("model").filter(|m| truthy(m)) {
        let model = match model {
            Value::String(s) => s.clone(),
            other => crate::pyjson::default(other),
        };
        if model != config.model() {
            let mut merged = config.0.clone();
            for (k, v) in overrides {
                merged.insert(k.clone(), v.clone());
            }
            for (k, v) in model_changes(&merged, &model) {
                config.set(&k, v);
            }
        }
    }
    // Only inherited settings should be fitted to the model, not an explicit --effort.
    for (k, v) in overrides {
        config.set(k, v.clone());
    }
}

/// The config.json a session started in `cwd` now would get: the settings, the gateway's route, the overrides.
pub fn new_config(
    cwd: &Path,
    interactive: bool,
    overrides: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let settings = load_settings();
    let mut gw = gateway(&settings).cloned();
    if overrides.get("provider").is_some_and(truthy) {
        gw = None;
    }
    let route = gw.as_ref().map(|gw| {
        let model = [overrides.get("model"), settings.get("model")]
            .into_iter()
            .flatten()
            .find(|v| truthy(v))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MODEL)
            .to_string();
        let mut route = Map::new();
        route.insert("model".into(), json!(model));
        route.extend(gateway_route(&model, gw));
        route
    });
    let name = [
        route.as_ref().and_then(|r| r.get("provider")),
        overrides.get("provider"),
        settings.get("provider"),
    ]
    .into_iter()
    .flatten()
    .find(|v| truthy(v))
    .and_then(Value::as_str)
    .unwrap_or("openai-responses")
    .to_string();
    let kind = ProviderKind::parse(Some(&name))?;
    let mut config = Map::new();
    config.insert("provider".into(), json!(name));
    config.insert("model".into(), default_model(kind));
    config.insert("reasoning_effort".into(), json!("high"));
    config.insert("workdir".into(), json!(cwd.display().to_string()));
    config.insert("auth".into(), json!("auto"));
    config.insert("api_key_env".into(), Value::Null);
    config.insert("retry_budget_s".into(), Value::Null);
    if !kind.api_base().is_empty() {
        config.insert("api_base".into(), json!(kind.api_base()));
    }
    let settings_provider = settings
        .get("provider")
        .filter(|v| truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("openai-responses");
    let same = route.is_some() || settings_provider == name;
    for (k, v) in &settings {
        if USER_SETTINGS.contains(&k.as_str()) && (same || !PROVIDER_SETTINGS.contains(&k.as_str()))
        {
            config.insert(k.clone(), v.clone());
        }
    }
    if let Some(route) = &route {
        config.extend(route.clone());
    }
    if interactive {
        config.insert("max_turns".into(), Value::Null);
        config.insert("reasoning_summary".into(), json!("auto"));
        config.entry("progress_updates").or_insert(json!(true));
    }
    config.insert("gateway".into(), gw.map_or(Value::Null, Value::Object));
    let connection = settings
        .get("active_connection")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!("current"));
    config.insert("connection_id".into(), connection);
    let mut model_defaults = Map::new();
    for k in [
        "reasoning_effort",
        "context_window",
        "max_output_tokens",
        "image_max_bytes",
        "request_extra",
    ] {
        let v = overrides
            .get(k)
            .or_else(|| config.get(k))
            .cloned()
            .unwrap_or(Value::Null);
        model_defaults.insert(k.into(), v);
    }
    config.insert("model_defaults".into(), Value::Object(model_defaults));
    let model = [overrides.get("model"), config.get("model")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let changes = model_changes(&config, &model);
    config.extend(changes);
    config.extend(overrides.clone());
    if !config.contains_key("context_window") {
        let window = config
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .and_then(context_window);
        config.insert("context_window".into(), json!(window));
    }
    // Last, once the address is settled: the provider's own key only goes to the provider's own address.
    let env = crate::providers::key_env_map(&config, kind);
    config.insert("api_key_env".into(), env.map_or(Value::Null, Value::String));
    Ok(config)
}

/// Why a session with this config has nothing to sign its requests with, in words for the person. None when it
/// has, and for any service but the two public ones: a gateway or a local server may need no key at all.
pub fn credentials_problem(cfg: &Config) -> Option<String> {
    let kind = ProviderKind::of(cfg).ok()?;
    let mode = cfg.text_or("auth", "auto");
    let env = crate::providers::key_env(cfg, kind).unwrap_or_default();
    if mode == "none" || kind == ProviderKind::Chat {
        return None;
    }
    if cfg
        .text_or("api_base", kind.api_base())
        .trim_end_matches('/')
        != kind.api_base().trim_end_matches('/')
    {
        return None;
    }
    if kind == ProviderKind::Responses
        && (mode == "auto" || mode == "chatgpt")
        && crate::auth::Store::new().has_login()
    {
        return None;
    }
    if (mode == "auto" || mode == "api_key") && crate::auth::api_key(&env).is_some() {
        return None;
    }
    if kind == ProviderKind::Anthropic {
        return Some(format!(
            "No Anthropic API key. Save one with `handfree login anthropic`, or set {env}.\n(Claude subscriptions cannot be used; Claude models need an API key.)"
        ));
    }
    if mode == "chatgpt" {
        return Some("Not signed in with ChatGPT. Run `handfree login`.".into());
    }
    Some(format!(
        "Not signed in. One of these sets handfree up:\n  handfree login             sign in with ChatGPT (uses your Plus or Pro plan)\n  handfree login openai      save an OpenAI API key (or set {env})\n  handfree login anthropic   save an Anthropic API key and use Claude models"
    ))
}

/// `git_root` is asked several times while a session starts (trust, skills, commands, the context block), and on
/// Windows every `git` process costs tens of milliseconds. The answer for one folder is kept for this process: a
/// folder does not become a repository while a session is opening.
fn git_root_cache() -> &'static Mutex<std::collections::HashMap<PathBuf, Option<PathBuf>>> {
    static CACHE: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, Option<PathBuf>>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Git run in a folder nobody has looked at yet: a repository's own config can name a command (core.fsmonitor)
/// that `git status` would run, so opening a folder would run code from it.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let key = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    if let Some(found) = git_root_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
    {
        return found.clone();
    }
    let mut command = Command::new("git");
    command
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stderr(std::process::Stdio::null());
    crate::platform::detach_process_group(&mut command);
    let out = command.output().ok();
    let root = out.and_then(|out| {
        let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !root.is_empty()).then(|| PathBuf::from(root))
    });
    git_root_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, root.clone());
    root
}

/// What a trust decision is recorded for: the repository a folder is in, or the folder itself.
pub fn project_key(cwd: &Path) -> String {
    let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    git_root(&resolved)
        .unwrap_or(resolved)
        .display()
        .to_string()
}

/// Whether the person trusts this folder (`projects` in config.json); None until they have said.
pub fn trust(cwd: &Path) -> Option<bool> {
    let settings = load_settings();
    match settings
        .get("projects")
        .and_then(|p| p.get(project_key(cwd)))
        .and_then(Value::as_str)
    {
        Some("trusted") => Some(true),
        Some("untrusted") => Some(false),
        _ => None,
    }
}

pub fn set_trust(cwd: &Path, trusted: bool) -> Result<(), String> {
    let _lock = lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    let mut projects = data
        .get("projects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    projects.insert(
        project_key(cwd),
        json!(if trusted { "trusted" } else { "untrusted" }),
    );
    data.insert("projects".into(), Value::Object(projects));
    write_settings(&data).map_err(|e| e.to_string())
}

#[cfg(test)]
pub mod test_home {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    /// A scratch FREEHAND_HOME and user home for one test; such tests run one at a time because the variables are
    /// process-wide. The user home matters too: skills are also collected from ~/.agents, ~/.claude and ~/.codex,
    /// and a test must not see the machine's real ones.
    pub struct ScratchHome {
        pub dir: PathBuf,
        old: Vec<(&'static str, Option<OsString>)>,
        _guard: MutexGuard<'static, ()>,
    }

    impl Drop for ScratchHome {
        fn drop(&mut self) {
            for (key, value) in self.old.drain(..) {
                // SAFETY: the lock is still held; this is the same thread that wrote them.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    pub fn scratch_home(name: &str) -> ScratchHome {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("handfree-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let user = dir.join("user-home");
        std::fs::create_dir_all(&user).unwrap();
        let mut old = Vec::new();
        for key in ["FREEHAND_HOME", "HOME", "USERPROFILE", "CODEX_HOME"] {
            old.push((key, std::env::var_os(key)));
        }
        // SAFETY: a test sets these before it starts any thread that reads the environment.
        unsafe {
            std::env::set_var("FREEHAND_HOME", dir.join("home"));
            std::env::set_var("HOME", &user);
            std::env::set_var("USERPROFILE", &user);
            std::env::remove_var("CODEX_HOME");
        }
        ScratchHome {
            dir,
            old,
            _guard: guard,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_routes_claude_to_messages_without_v1() {
        let gw = json!({"api_base": "http://127.0.0.1:4000/v1/", "api_key_env": "GW"})
            .as_object()
            .cloned()
            .unwrap();
        let claude = gateway_route("claude-opus-5-5", &gw);
        assert_eq!(claude["provider"], "anthropic");
        assert_eq!(claude["api_base"], "http://127.0.0.1:4000");
        assert_eq!(
            gateway_route("gemini-4-neon", &gw)["provider"],
            "openai-chat"
        );
        assert_eq!(
            gateway_route("gpt-6-sol", &gw)["api_base"],
            "http://127.0.0.1:4000/v1"
        );
    }

    #[test]
    fn gateway_routes_chat_families_and_honours_model_overrides() {
        let gw = json!({"api_base": "http://127.0.0.1:4000/v1",
            "model_providers": {"private-*": "openai-chat", "private-large": "openai-responses",
                                "team-writer": "anthropic"}})
            .as_object()
            .cloned()
            .unwrap();
        for model in [
            "gw-prod-kimi-k3.1-pro", "team/Qwen3-Coder", "gw-deepseek-v4", "gw/gpt-oss-120b",
            "gw-Mistral-Large", "gw-glm-5", "gw-llama-4", "gw-gemma-3", "gw-phi-4",
        ] {
            assert_eq!(gateway_route(model, &gw)["provider"], "openai-chat", "{model}");
        }
        assert_eq!(gateway_route("claude-opus-5-5", &gw)["provider"], "anthropic");
        assert_eq!(gateway_route("gpt-6-sol", &gw)["provider"], "openai-responses");
        assert_eq!(gateway_route("private-small", &gw)["provider"], "openai-chat");
        assert_eq!(gateway_route("private-large", &gw)["provider"], "openai-responses");
        assert_eq!(gateway_route("team-writer", &gw)["provider"], "anthropic");
        assert!(validate_model_providers(&json!({"bad*name": "openai-chat"})).is_err());
        assert!(validate_model_providers(&json!({"x": "bogus"})).is_err());
        assert!(validate_model_providers(&json!({"x": "openai-chat"})).is_ok());
    }

    #[test]
    fn context_window_falls_back_to_the_base_model() {
        assert_eq!(context_window("gw-gpt-6-astra"), Some(272000));
        assert_eq!(context_window("nonesuch"), None);
    }
}

#[cfg(test)]
mod shell_setting_tests {
    use super::*;

    /// `shell` in ~/.freehand/config.json has to reach a new session's config, or the model is told the wrong
    /// shell and the bash tool starts the wrong one.
    #[test]
    fn the_shell_setting_is_copied_into_a_new_session() {
        assert!(
            USER_SETTINGS.contains(&"shell"),
            "shell must be a user setting"
        );
        let mut settings = Map::new();
        settings.insert("shell".into(), json!("pwsh"));
        // The same walk `new_config` does over the settings.
        let mut config = Map::new();
        for (k, v) in &settings {
            if USER_SETTINGS.contains(&k.as_str()) {
                config.insert(k.clone(), v.clone());
            }
        }
        assert_eq!(config.get("shell").and_then(Value::as_str), Some("pwsh"));
    }
}

#[cfg(test)]
mod key_env_tests {
    use super::*;
    use crate::settings::test_home::scratch_home;

    #[test]
    fn a_new_session_names_a_key_only_for_the_providers_own_address() {
        let _home = scratch_home("new-config-key-env");
        let own = new_config(Path::new("."), false, &Map::new()).unwrap();
        assert_eq!(own["api_key_env"], json!("OPENAI_API_KEY"));

        let mut overrides = Map::new();
        overrides.insert("api_base".into(), json!("https://proxy.example/v1"));
        let proxy = new_config(Path::new("."), false, &overrides).unwrap();
        assert_eq!(proxy["api_key_env"], Value::Null);

        overrides.insert("api_key_env".into(), json!("PROXY_KEY"));
        let named = new_config(Path::new("."), false, &overrides).unwrap();
        assert_eq!(named["api_key_env"], json!("PROXY_KEY"));
    }
}
