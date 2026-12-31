//! Connection profiles (`connections` in config.json) and the services `handfree login` knows, as FreeHand's
//! connections.py keeps them: switching the default provider keeps the earlier connection as a profile.
use crate::config::truthy;
use crate::home;
use crate::providers::ProviderKind;
use crate::settings::{self, CONNECTION_SETTINGS, PROVIDER_SETTINGS, connection_config};
use serde_json::{Map, Value, json};

#[path = "services_table.rs"]
mod services_table;

pub struct Service {
    pub name: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    pub api_key_env: &'static str,
    pub api_base: &'static str,
    pub model: &'static str,
}

pub fn services() -> impl Iterator<Item = Service> {
    services_table::SERVICES
        .iter()
        .map(
            |&(name, label, provider, api_key_env, api_base, model)| Service {
                name,
                label,
                provider,
                api_key_env,
                api_base,
                model,
            },
        )
}

pub fn service(name: &str) -> Option<Service> {
    services().find(|s| s.name == name)
}

#[derive(PartialEq)]
pub(crate) struct Identity {
    name: String,
    base: String,
    env: String,
    mode: String,
    gateway: Value,
}

pub(crate) fn text_or(config: &Map<String, Value>, key: &str, default: &str) -> String {
    config
        .get(key)
        .filter(|v| truthy(v))
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

/// What a connection *is*, for deciding whether two configs name the same service: the provider, the address, the
/// key variable, how requests are signed and the gateway. `auth: auto` on anything but OpenAI's own Responses
/// endpoint means an API key, so an unset mode still tells two connections apart.
pub(crate) fn identity(config: &Map<String, Value>) -> Result<Identity, String> {
    let name = text_or(config, "provider", ProviderKind::Responses.name());
    let kind = ProviderKind::parse(Some(&name))?;
    let base = text_or(config, "api_base", kind.api_base())
        .trim_end_matches('/')
        .to_string();
    let mut mode = text_or(config, "auth", "auto");
    if mode == "auto"
        && (kind != ProviderKind::Responses || base != kind.api_base().trim_end_matches('/'))
    {
        mode = "api_key".to_string();
    }
    Ok(Identity {
        env: crate::providers::key_env_map(config, kind).unwrap_or_default(),
        name,
        base,
        mode,
        gateway: config.get("gateway").cloned().unwrap_or(Value::Null),
    })
}

fn label(config: &Map<String, Value>) -> Result<String, String> {
    if config.get("gateway").is_some_and(truthy) {
        return Ok("Gateway".to_string());
    }
    let mine = identity(config)?;
    for spec in services() {
        let theirs = identity(&Map::from_iter([
            ("provider".to_string(), json!(spec.provider)),
            ("api_key_env".to_string(), json!(spec.api_key_env)),
            ("api_base".to_string(), json!(spec.api_base)),
        ]))?;
        if (&mine.name, &mine.base, &mine.env) == (&theirs.name, &theirs.base, &theirs.env) {
            return Ok(spec.label.to_string());
        }
    }
    Ok("Current connection".to_string())
}

fn materialize(settings: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut data = settings.clone();
    let profiles = data.entry("connections").or_insert_with(|| json!({}));
    let shaped = profiles.as_object().is_some_and(|p| {
        p.len() <= 100
            && p.values().all(|v| {
                v.get("name").is_some_and(Value::is_string)
                    && v.get("config").is_some_and(Value::is_object)
            })
    });
    if !shaped {
        return Err("Invalid connection profiles.".to_string());
    }
    let known = |data: &Map<String, Value>, cid: &str| data["connections"].get(cid).is_some();
    let active = data
        .get("active_connection")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    if !active.as_ref().is_some_and(|c| known(&data, c)) {
        if data["connections"].as_object().map_or(0, Map::len) >= 100 {
            return Err(
                "Choose an active connection in config.json before adding another.".to_string(),
            );
        }
        let cid = if known(&data, "current") {
            home::uuid4_hex()[..12].to_string()
        } else {
            "current".to_string()
        };
        let config = connection_config(&data);
        let profile = json!({"name": label(&config)?, "config": config});
        data["connections"][&cid] = profile;
        data.insert("active_connection".into(), json!(cid));
    }
    settings::sync_connection(&mut data);
    Ok(data)
}

fn activate(data: &mut Map<String, Value>, cid: &str) {
    settings::sync_connection(data);
    for key in CONNECTION_SETTINGS {
        data.shift_remove(key);
    }
    if let Some(config) = data["connections"][cid]["config"].as_object().cloned() {
        data.extend(config);
    }
    data.entry("provider")
        .or_insert_with(|| json!(ProviderKind::Responses.name()));
    data.insert("active_connection".into(), json!(cid));
}

/// Switches new sessions to provider `name` (with preset keys such as `api_base`, `api_key_env`, `model`). Earlier
/// connections are kept as profiles. Returns the settings that no longer apply, for the notice.
fn switch_provider(
    settings: &Map<String, Value>,
    name: &str,
    extra: &Map<String, Value>,
) -> Result<(Map<String, Value>, Vec<String>), String> {
    let mut data = materialize(settings)?;
    let mut config = Map::new();
    config.insert("provider".into(), json!(name));
    config.extend(
        extra
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    let changed = identity(&config)? != identity(&connection_config(&data))?;
    let dropped: Vec<String> = if changed {
        PROVIDER_SETTINGS
            .iter()
            .filter(|k| data.contains_key(**k) && !extra.contains_key(**k))
            .map(|k| k.to_string())
            .collect()
    } else {
        vec![]
    };
    let mut found = None;
    for (cid, profile) in data["connections"].as_object().into_iter().flatten() {
        if identity(
            profile["config"]
                .as_object()
                .ok_or("Invalid connection profiles.")?,
        )? == identity(&config)?
        {
            found = Some(cid.clone());
            break;
        }
    }
    let cid = match found {
        Some(cid) => cid,
        None => {
            let cid = home::uuid4_hex()[..12].to_string();
            let profile = json!({"name": label(&config)?, "config": config});
            data["connections"][&cid] = profile;
            cid
        }
    };
    activate(&mut data, &cid);
    Ok((data, dropped))
}

pub fn set_default_provider(name: &str, extra: &Map<String, Value>) -> Result<Vec<String>, String> {
    let _lock =
        settings::lock().map_err(|e| format!("cannot lock {}: {e}", home::home().display()))?;
    let (updated, dropped) = switch_provider(&settings::read_settings()?, name, extra)?;
    settings::write_settings(&updated)
        .map_err(|e| format!("cannot write {}: {e}", settings::settings_path().display()))?;
    Ok(dropped)
}

// ---- editing profiles (the web settings) ---------------------------------------------------------------------- //

/// A rejected request: the message for the person and the HTTP status the page answers with.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbenchError {
    pub message: String,
    pub status: u16,
    pub code: &'static str,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>, status: u16) -> WorkbenchError {
        WorkbenchError {
            message: message.into(),
            status,
            code: "workbench",
        }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `workbench.require`: an error that says what is wrong and with which status, instead of going on.
fn require(ok: bool, message: &str, status: u16) -> Result<(), WorkbenchError> {
    if ok {
        Ok(())
    } else {
        Err(WorkbenchError::new(message, status))
    }
}

fn is_int(value: &Value) -> bool {
    value.as_i64().is_some()
}

/// `workbench.endpoint`: an http(s) URL without credentials, a query or a fragment, and HTTPS for anything but
/// loopback. Returned without a trailing slash.
fn endpoint(value: &Value) -> Result<String, WorkbenchError> {
    let Some(text) = value.as_str() else {
        return Err(WorkbenchError::new("An endpoint must be a URL.", 400));
    };
    let Some((scheme, rest)) = text.split_once("://") else {
        return Err(WorkbenchError::new(ENDPOINT_SHAPE, 400));
    };
    let scheme = scheme.to_lowercase(); // urlsplit lower-cases the scheme
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    if netloc.contains('[') != netloc.contains(']') {
        return Err(WorkbenchError::new("Invalid endpoint URL.", 400));
    }
    let (userinfo, hostinfo) = match netloc.rsplit_once('@') {
        Some((user, host)) => (user, host),
        None => ("", netloc),
    };
    // A name or a password is a credential; an empty one (`http://@host`) is not what urlsplit calls one.
    let credentials = match userinfo.split_once(':') {
        Some((user, password)) => !user.is_empty() || !password.is_empty(),
        None => !userinfo.is_empty(),
    };
    // urlsplit takes the host between brackets, else up to the first colon: a port is not part of it.
    let host = match hostinfo.find('[') {
        Some(open) => hostinfo[open + 1..].split(']').next().unwrap_or(""),
        None => hostinfo.split(':').next().unwrap_or(""),
    };
    let host = host.to_lowercase(); // and it lower-cases the host name
    // A query or a fragment must be empty, so a trailing `?` is still no query.
    let (before_fragment, fragment) = text.split_once('#').unwrap_or((text, ""));
    let query = before_fragment
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("");
    let ok = matches!(scheme.as_str(), "http" | "https")
        && !host.is_empty()
        && !credentials
        && query.is_empty()
        && fragment.is_empty();
    if !ok {
        return Err(WorkbenchError::new(ENDPOINT_SHAPE, 400));
    }
    if scheme != "https" && !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(WorkbenchError::new(
            "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
            400,
        ));
    }
    Ok(text.trim_end_matches('/').to_string())
}

const ENDPOINT_SHAPE: &str =
    "Use an http(s) endpoint without credentials, query parameters or fragments.";

fn is_env_name(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `workbench.validate_advanced`: what one Advanced setting may hold. A null value is the setting being unset and is
/// always accepted; every other value is checked by key. The one copy: `workbench.rs` calls it for the Advanced
/// panel, so a setting cannot be accepted by one and refused by the other.
pub fn validate_advanced(values: &Map<String, Value>) -> Result<(), WorkbenchError> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => {
                crate::compaction::validate(value).map_err(|e| WorkbenchError::new(e, 400))?;
            }
            "api_base" => {
                endpoint(value)?;
            }
            "gateway" => {
                let Some(gw) = value.as_object() else {
                    return Err(WorkbenchError::new(GATEWAY_SHAPE, 400));
                };
                if !gw.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "api_base" | "api_key_env" | "accounts" | "anthropic_api_base" | "model_providers"
                    )
                }) {
                    return Err(WorkbenchError::new(GATEWAY_SHAPE, 400));
                }
                crate::settings::validate_model_providers(
                    gw.get("model_providers").unwrap_or(&json!({})),
                )
                .map_err(|e| WorkbenchError::new(e, 400))?;
                endpoint(gw.get("api_base").unwrap_or(&Value::Null))?;
                if let Some(other) = gw.get("anthropic_api_base") {
                    endpoint(other)?;
                }
                let accounts = gw.get("accounts").cloned().unwrap_or_else(|| json!({}));
                // `all(isinstance(k, str) and isinstance(v, str) ...)`: a key of a JSON object is a string already,
                // and an empty prefix is not something Freehand refuses.
                let accounts_ok = accounts
                    .as_object()
                    .is_some_and(|a| a.len() <= 100 && a.values().all(Value::is_string));
                require(
                    accounts_ok,
                    "Gateway accounts must map model prefixes to account names.",
                    400,
                )?;
                let key_env = gw
                    .get("api_key_env")
                    .and_then(Value::as_str)
                    .unwrap_or("OPENAI_API_KEY");
                require(
                    is_env_name(key_env),
                    "Choose the environment variable containing the gateway key.",
                    400,
                )?;
            }
            "provider" => {
                // `value in providers.PROVIDERS`: a name, and one of them. ProviderKind::parse would take a missing
                // or empty name as the Responses API.
                require(
                    crate::providers::NAMES.contains(&value.as_str().unwrap_or_default()),
                    "Unknown provider.",
                    400,
                )?;
            }
            "auth" => {
                let known = value.as_str().is_some_and(|v| {
                    matches!(v, "auto" | "chatgpt" | "api_key" | "google" | "none")
                });
                require(known, "Unknown authentication method.", 400)?;
            }
            "api_key_env" => {
                require(
                    value.as_str().is_some_and(is_env_name),
                    "Choose the environment variable containing the API key.",
                    400,
                )?;
            }
            "service_tier" => {
                let ok = value.as_str().is_some_and(|v| {
                    !v.is_empty() && v.chars().count() <= 100 && !v.chars().any(char::is_whitespace)
                });
                require(
                    ok,
                    "Service tier must be a nonempty name, or null to leave it unspecified.",
                    400,
                )?;
            }
            "context_window" | "max_output_tokens" => {
                let ok = is_int(value) && (1..=100_000_000).contains(&value.as_i64().unwrap_or(0));
                require(ok, &format!("Invalid {key} token limit."), 400)?;
            }
            "image_max_bytes" => {
                // The same window the page offers: below the smallest useful copy, above the envelope.
                let ok = is_int(value)
                    && (crate::attachments::OUTPUT_MIN as i64
                        ..=crate::attachments::OUTPUT_MAX as i64)
                        .contains(&value.as_i64().unwrap_or(-1));
                require(ok, "Invalid image byte limit.", 400)?;
            }
            "model_options" => {
                let Some(options) = value.as_object().filter(|o| o.len() <= 200) else {
                    return Err(WorkbenchError::new(
                        "Model options must be an object of model IDs.",
                        400,
                    ));
                };
                let allowed = [
                    "context_window",
                    "max_output_tokens",
                    "image_max_bytes",
                    "reasoning_effort",
                    "request_extra",
                    "service_tier",
                ];
                for (model, mine) in options {
                    let shaped = (1..=1000).contains(&model.chars().count())
                        && mine
                            .as_object()
                            .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str())));
                    require(shaped, "Invalid model options.", 400)?;
                    if let Some(mine) = mine.as_object() {
                        validate_advanced(mine)?;
                    }
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(
                    value.is_object(),
                    &format!("{key} must be a JSON object."),
                    400,
                )?;
            }
            "bash_timeout_s" => {
                let ok =
                    value.is_number() && (1.0..=86400.0).contains(&value.as_f64().unwrap_or(0.0));
                require(ok, &format!("{key} must be 1\u{2013}86400 seconds."), 400)?;
            }
            "retry_budget_s" => {
                // A wait cap, not a timeout: 0 and fractional seconds are meaningful, with no upper bound.
                let ok = value
                    .as_f64()
                    .is_some_and(|v| v.is_finite() && v >= 0.0)
                    && !value.is_string();
                require(ok, "retry_budget_s must be 0 or more seconds.", 400)?;
            }
            "request_max_retries" | "stream_max_retries" => {
                let ok = is_int(value) && (0..=100).contains(&value.as_i64().unwrap_or(-1));
                require(ok, &format!("{key} must be 0\u{2013}100 retries."), 400)?;
            }
            "stream_idle_timeout_ms" => {
                let ok = is_int(value) && (1..=86_400_000).contains(&value.as_i64().unwrap_or(0));
                require(
                    ok,
                    "stream_idle_timeout_ms must be 1\u{2013}86400000 milliseconds.",
                    400,
                )?;
            }
            "unbounded_connection_retries" => {
                require(
                    value.is_boolean(),
                    "unbounded_connection_retries must be true or false.",
                    400,
                )?;
            }
            other => {
                require(
                    value.as_str().is_some_and(|v| v.chars().count() <= 1000),
                    &format!("Invalid {other}."),
                    400,
                )?;
            }
        }
    }
    Ok(())
}

const GATEWAY_SHAPE: &str =
    "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.";

/// `connections.validate`: a connection's configuration as it may be saved, with the defaults it must have.
pub fn validate(config: &Value) -> Result<Map<String, Value>, WorkbenchError> {
    let Some(given) = config.as_object() else {
        return Err(WorkbenchError::new("Unknown connection setting.", 400));
    };
    require(
        given
            .keys()
            .all(|k| CONNECTION_SETTINGS.contains(&k.as_str())),
        "Unknown connection setting.",
        400,
    )?;
    require(
        crate::pyjson::default(config).chars().count() <= 100_000,
        "Connection is too large.",
        400,
    )?;
    validate_advanced(given)?;
    let mut config: Map<String, Value> = given
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    config
        .entry("provider".to_string())
        .or_insert_with(|| json!(ProviderKind::Responses.name()));
    let provider = config["provider"]
        .as_str()
        .unwrap_or(ProviderKind::Responses.name())
        .to_string();
    let kind = ProviderKind::parse(Some(&provider)).map_err(|e| WorkbenchError::new(e, 400))?;
    let auth = config.get("auth").and_then(Value::as_str).unwrap_or("auto");
    require(
        !(auth == "none" && kind == ProviderKind::Anthropic),
        "Anthropic Messages currently requires an API key; use an API-key connection.",
        400,
    )?;
    if auth == "google" {
        // Vertex AI signs requests with the Google Cloud sign-in, which handfree does not have: a connection that
        // could never sign its requests is refused rather than saved.
        return Err(WorkbenchError::new(
            "The Google Cloud sign-in is not part of handfree; use an API key.",
            400,
        ));
    }
    if auth == "chatgpt" {
        let base = config
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or("https://api.openai.com/v1")
            .trim_end_matches('/');
        let ok = kind == ProviderKind::Responses
            && !config.get("gateway").is_some_and(truthy)
            && base == "https://api.openai.com/v1";
        require(
            ok,
            "ChatGPT sign-in requires the official OpenAI Responses endpoint.",
            400,
        )?;
    }
    if let Some(base) = config.get("api_base").filter(|b| truthy(b)) {
        require(
            !base.as_str().unwrap_or_default().contains('{'),
            "Fill in the region, resource or project in the service's address.",
            400,
        )?;
        config.insert("api_base".into(), json!(endpoint(base)?));
    }
    Ok(config)
}

/// `connections.clean_models`: the model list a connection saves: nonempty IDs without control characters,
/// de-duplicated in order, within the same bounds as the rest of a connection. The error names the limit and the
/// offending count.
pub fn clean_models(models: &Value) -> Result<Vec<String>, WorkbenchError> {
    let Some(list) = models.as_array() else {
        return Err(WorkbenchError::new("models is a list of model IDs.", 400));
    };
    let mut clean: Vec<String> = Vec::new();
    for name in list {
        let Some(name) = name.as_str() else {
            return Err(WorkbenchError::new("models is a list of model IDs.", 400));
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let len = name.chars().count();
        require(
            len <= 1000,
            &format!("Each model ID is 1-1000 characters (got {len})."),
            400,
        )?;
        require(
            !name.chars().any(|c| (c as u32) < 32 || c as u32 == 127),
            "Each model ID must be a single line without control characters.",
            400,
        )?;
        if !clean.iter().any(|seen| seen == name) {
            clean.push(name.to_string());
        }
    }
    require(
        clean.len() <= 1000,
        &format!(
            "models is a list of up to 1000 model IDs (got {}).",
            clean.len()
        ),
        400,
    )?;
    let encoded = crate::pyjson::default(&json!(clean));
    let size = encoded.chars().count();
    require(
        size <= 100_000,
        &format!("models is a list whose JSON is up to 100000 characters (got {size})."),
        400,
    )?;
    Ok(clean)
}

/// `connections.saved_models`: the model list saved for the connection a config names, when the profile still
/// describes the same service: an old session whose profile's endpoint was edited keeps discovering, as does a
/// config without a connection or with a gateway that changed.
pub fn saved_models(cfg: &Map<String, Value>) -> Option<Vec<String>> {
    let all = settings::load_settings();
    let cid = cfg.get("connection_id")?.as_str()?;
    let profiles = all.get("connections")?;
    let profile = profiles.get(cid)?;
    let models = profile.get("models")?.as_array()?;
    if models.is_empty()
        || !models
            .iter()
            .all(|m| m.as_str().is_some_and(|m| !m.is_empty()))
    {
        return None;
    }
    let config = profile.get("config")?.as_object()?;
    let gateway = cfg.get("gateway").filter(|v| truthy(v));
    let profile_gateway = config.get("gateway").filter(|v| truthy(v));
    if gateway != profile_gateway {
        return None;
    }
    if gateway.is_none() && identity(cfg).ok()? != identity(config).ok()? {
        return None;
    }
    Some(
        models
            .iter()
            .filter_map(|m| m.as_str().map(str::to_string))
            .collect(),
    )
}

/// `connections.credential`: what signs a connection's requests, and whether it is there.
pub fn credential(config: &Map<String, Value>) -> Value {
    let kind = ProviderKind::parse(config.get("provider").and_then(Value::as_str))
        .unwrap_or(ProviderKind::Responses);
    let mode = text_or(config, "auth", "auto");
    let env = config
        .get("gateway")
        .and_then(|g| g.get("api_key_env"))
        .filter(|v| truthy(v))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| crate::providers::key_env_map(config, kind))
        .unwrap_or_default();
    let saved = crate::auth::Store::new()
        .api_keys()
        .into_iter()
        .any(|(name, _)| name == env);
    let source = if mode == "none" {
        "none"
    } else if kind == ProviderKind::Responses
        && matches!(mode.as_str(), "auto" | "chatgpt")
        && text_or(config, "api_base", kind.api_base()).trim_end_matches('/') == kind.api_base()
        && !config.get("api_key_env").is_some_and(|e| {
            e.as_str() != Some(kind.api_key_env()) && crate::auth::api_key(&env).is_some()
        })
        && crate::auth::Store::new().has_login()
    {
        "sign-in"
    } else if std::env::var(&env).is_ok_and(|v| !v.is_empty()) {
        "environment"
    } else if saved {
        "saved"
    } else {
        ""
    };
    json!({"source": source, "variable": env, "ready": !source.is_empty(), "saved": saved})
}

/// `connections.overview`: every saved connection and the built-in services the page offers, with what each would
/// be signed with. Reading it migrates nothing: `materialize` only runs on an explicit write.
pub fn overview() -> Result<Value, WorkbenchError> {
    let data = materialize(&settings::read_settings().map_err(|e| WorkbenchError::new(e, 400))?)
        .map_err(|e| WorkbenchError::new(e, 400))?;
    let mut items = vec![];
    for (cid, profile) in data["connections"].as_object().into_iter().flatten() {
        let config = profile.get("config").cloned().unwrap_or_else(|| json!({}));
        let provider = config
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(ProviderKind::Responses.name());
        let models = profile
            .get("models")
            .filter(|m| m.is_array())
            .cloned()
            .unwrap_or(Value::Null);
        items.push(json!({
            "id": cid, "name": profile.get("name").cloned().unwrap_or(Value::Null), "config": config,
            "credential": credential(config.as_object().unwrap_or(&Map::new())),
            "default_model": default_model_of(provider), "models": models,
        }));
    }
    let presets: Vec<Value> = services()
        .map(|spec| json!({"id": spec.name, "name": spec.label, "config": service_config(&spec), "address": spec.api_base}))
        .collect();
    Ok(json!({"active": data["active_connection"], "items": items, "presets": presets}))
}

/// The provider's own model, offered first for a connection that names none.
fn default_model_of(provider: &str) -> Value {
    match ProviderKind::parse(Some(provider)) {
        Ok(ProviderKind::Responses) => json!(settings::DEFAULT_MODEL),
        Ok(ProviderKind::Anthropic) => json!("claude-opus-5-5"),
        _ => Value::Null,
    }
}

fn service_config(spec: &Service) -> Value {
    let mut config = Map::new();
    config.insert("provider".into(), json!(spec.provider));
    config.insert("auth".into(), json!("api_key"));
    if !spec.api_key_env.is_empty() {
        config.insert("api_key_env".into(), json!(spec.api_key_env));
    }
    if !spec.api_base.is_empty() {
        config.insert("api_base".into(), json!(spec.api_base));
    }
    if !spec.model.is_empty() {
        config.insert("model".into(), json!(spec.model));
    }
    Value::Object(config)
}

/// What `connections.mutate` did: the connection's ID and whether the person should be asked to check it.
#[derive(Debug, Clone, PartialEq)]
pub struct Mutation {
    pub id: String,
    pub check_required: bool,
}

fn is_connection_id(cid: &str) -> bool {
    !cid.is_empty()
        && cid.chars().count() <= 80
        && cid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `connections.mutate`: one change to the saved connections, under config.json's lock: `save` a profile (new or
/// edited, with an optional key), `activate` one, replace its `models`, or `delete` it.
pub fn mutate(request: &Map<String, Value>) -> Result<Mutation, WorkbenchError> {
    let operation = request
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("save");
    require(
        matches!(operation, "save" | "activate" | "delete" | "models"),
        "Unknown connection operation.",
        400,
    )?;
    for flag in ["default", "remove_key", "confirm"] {
        if let Some(value) = request.get(flag) {
            require(
                value.is_boolean(),
                &format!("{flag} must be true or false."),
                400,
            )?;
        }
    }
    let mut cid = match request.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if is_connection_id(id) => Some(id.clone()),
        Some(_) => return Err(WorkbenchError::new("Invalid connection ID.", 400)),
    };
    let mut config = if operation == "save" {
        Some(validate(request.get("config").unwrap_or(&Value::Null))?)
    } else {
        None
    };
    let mut name = String::new();
    let mut key: Option<&str> = None;
    if operation == "save" {
        let given = request.get("name").and_then(Value::as_str);
        let trimmed = given.map(str::trim).unwrap_or("");
        let len = trimmed.chars().count();
        require(
            given.is_some() && len > 0 && len <= 80,
            "Name the connection (1\u{2013}80 characters).",
            400,
        )?;
        name = trimmed.to_string();
        match request.get("key") {
            None | Some(Value::Null) => {}
            Some(Value::String(k)) => {
                let len = k.trim().chars().count();
                require(len > 0 && len <= 20_000, "Invalid API key.", 400)?;
                key = Some(k.as_str());
            }
            Some(_) => return Err(WorkbenchError::new("Invalid API key.", 400)),
        }
        let remove_key = request
            .get("remove_key")
            .is_some_and(|v| v == &Value::Bool(true));
        require(
            !(key.is_some() && remove_key),
            "Choose either replacing or removing the key.",
            400,
        )?;
    }
    let models = if operation == "models" {
        Some(clean_models(request.get("models").unwrap_or(&Value::Null))?)
    } else {
        None
    };
    if operation == "models" {
        require(cid.is_some(), "Choose a connection.", 400)?;
    }
    let mut check_required = false;
    let _lock = settings::lock()
        .map_err(|e| WorkbenchError::new(format!("config.lock cannot be opened ({e})."), 500))?;
    let mut data =
        materialize(&settings::read_settings().map_err(|e| WorkbenchError::new(e, 400))?)
            .map_err(|e| WorkbenchError::new(e, 400))?;
    let active = data
        .get("active_connection")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(id) = &cid {
        require(
            data["connections"].get(id).is_some(),
            "Connection not found.",
            404,
        )?;
    }
    match operation {
        "save" => {
            let mut config = config.take().unwrap_or_default();
            let provider = config["provider"]
                .as_str()
                .unwrap_or(ProviderKind::Responses.name())
                .to_string();
            let is_default = request.get("default") == Some(&Value::Bool(true));
            if cid.as_deref() == Some(active.as_str()) || is_default {
                let has_model = config.get("model").is_some_and(truthy)
                    || default_model_of(&provider).is_string();
                require(
                    has_model,
                    "Choose a default model before using this connection for new conversations.",
                    400,
                )?;
            }
            let count = data["connections"].as_object().map_or(0, Map::len);
            require(
                cid.is_some() || count < 100,
                "At most 100 connections may be saved.",
                400,
            )?;
            let id = cid
                .clone()
                .unwrap_or_else(|| home::uuid4_hex()[..12].to_string());
            // A custom connection gets a variable of its own, so its key cannot be mistaken for another service's.
            if !config.get("api_key_env").is_some_and(truthy)
                && !config.get("gateway").is_some_and(truthy)
                && id != "current"
                && config.get("auth").and_then(Value::as_str) != Some("google")
            {
                config.insert(
                    "api_key_env".into(),
                    json!(format!("FREEHAND_CONNECTION_{}_API_KEY", id.to_uppercase())),
                );
            }
            let previous = data["connections"].get(&id).cloned();
            let same = previous
                .as_ref()
                .and_then(|p| p.get("config"))
                .and_then(Value::as_object)
                .is_some_and(|old| {
                    identity(old).ok() == identity(&config).ok() && identity(old).is_ok()
                });
            check_required = previous.is_none()
                || !same
                || key.is_some()
                || request
                    .get("remove_key")
                    .is_some_and(|v| v == &Value::Bool(true));
            if key.is_some()
                || request
                    .get("remove_key")
                    .is_some_and(|v| v == &Value::Bool(true))
            {
                let kind = ProviderKind::parse(Some(&provider)).unwrap_or(ProviderKind::Responses);
                let env = config
                    .get("gateway")
                    .and_then(|g| g.get("api_key_env"))
                    .filter(|v| truthy(v))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| crate::providers::key_env_map(&config, kind));
                // Never under the provider's own name for another address: that would replace the provider's key.
                let Some(env) = env else {
                    return Err(WorkbenchError::new(
                        "Name the environment variable that holds the key for this address.",
                        400,
                    ));
                };
                crate::auth::Store::new()
                    .set_api_key(&env, key.map(str::trim))
                    .map_err(|e| WorkbenchError::new(e, 500))?;
            }
            if id == active {
                for setting in CONNECTION_SETTINGS {
                    data.shift_remove(setting);
                }
                data.extend(config.clone());
            }
            let mut profile = Map::new();
            profile.insert("name".into(), json!(name));
            profile.insert("config".into(), Value::Object(config));
            // A rename or a model save keeps a saved list; any other hand-edited value is dropped here.
            if let Some(saved) = previous
                .as_ref()
                .and_then(|p| p.get("models"))
                .filter(|m| m.is_array() && truthy(m))
            {
                profile.insert("models".into(), saved.clone());
            }
            data["connections"][&id] = Value::Object(profile);
            cid = Some(id.clone());
            if is_default {
                activate(&mut data, &id);
            }
        }
        "activate" => {
            let id = cid
                .clone()
                .ok_or_else(|| WorkbenchError::new("Choose a connection.", 400))?;
            let mut stored = data["connections"][&id]["config"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            if let Some(model) = request.get("model").filter(|m| !m.is_null()) {
                // A pick from the grouped picker for a connection without a default model: only the model is set on
                // the stored profile, never a config snapshot from the client (edits made elsewhere survive).
                let picked = model.as_str().map(str::trim).unwrap_or("");
                let len = picked.chars().count();
                require(
                    model.is_string() && len > 0 && len <= 200,
                    "Choose a model (1\u{2013}200 characters).",
                    400,
                )?;
                stored.insert("model".into(), json!(picked));
                data["connections"][&id]["config"] = Value::Object(stored.clone());
            }
            let provider = stored
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(ProviderKind::Responses.name())
                .to_string();
            let has_model =
                stored.get("model").is_some_and(truthy) || default_model_of(&provider).is_string();
            require(
                has_model,
                "Choose a default model before using this connection for new conversations.",
                400,
            )?;
            activate(&mut data, &id);
        }
        "models" => {
            let id = cid
                .clone()
                .ok_or_else(|| WorkbenchError::new("Choose a connection.", 400))?;
            // Saving none removes the key: with a list and without one are the only two states.
            match models.unwrap_or_default() {
                listed if !listed.is_empty() => data["connections"][&id]["models"] = json!(listed),
                _ => {
                    if let Some(profile) = data["connections"][&id].as_object_mut() {
                        profile.shift_remove("models");
                    }
                }
            }
        }
        _ => {
            let id = cid.clone().ok_or_else(|| {
                WorkbenchError::new(
                    "Choose another default connection before deleting this one.",
                    409,
                )
            })?;
            require(
                id != active,
                "Choose another default connection before deleting this one.",
                409,
            )?;
            require(
                request.get("confirm") == Some(&Value::Bool(true)),
                "Confirm connection removal.",
                400,
            )?;
            if let Some(profiles) = data["connections"].as_object_mut() {
                profiles.shift_remove(&id);
            }
            // Removing a connection never removes a shared key or changes existing sessions.
        }
    }
    settings::write_settings(&data).map_err(|_| {
        WorkbenchError::new(
            "Could not save the connection. A submitted credential change may already be saved; check disk permissions and try again.",
            500,
        )
    })?;
    Ok(Mutation {
        id: cid.unwrap_or_default(),
        check_required,
    })
}

#[cfg(test)]
mod saved_models_tests {
    use super::*;
    use crate::settings::test_home::scratch_home;

    #[test]
    fn saved_models_accept_a_missing_gateway_key() {
        let _home = scratch_home("saved-models-no-gateway");
        let settings = json!({
            "active_connection": "conn1",
            "connections": {
                "conn1": {
                    "name": "Test",
                    "config": {
                        "provider": "openai-chat",
                        "api_base": "https://example.test/v1",
                        "api_key_env": "TEST_KEY"
                    },
                    "models": ["model-a", "model-b"]
                }
            }
        });
        settings::write_settings(settings.as_object().unwrap()).unwrap();
        let cfg = json!({
            "provider": "openai-chat",
            "api_base": "https://example.test/v1",
            "api_key_env": "TEST_KEY",
            "connection_id": "conn1",
            "gateway": null
        });
        assert_eq!(
            saved_models(cfg.as_object().unwrap()),
            Some(vec!["model-a".to_string(), "model-b".to_string()])
        );
    }
}

#[cfg(test)]
mod new_validation_tests {
    use super::*;

    #[test]
    fn retry_budget_accepts_zero_and_fractions_and_rejects_negatives() {
        for value in [json!(0), json!(0.25), json!(12)] {
            let map = json!({"retry_budget_s": value}).as_object().cloned().unwrap();
            assert!(validate_advanced(&map).is_ok(), "{value}");
        }
        for value in [json!(-1), json!(-0.1), json!("1")] {
            let map = json!({"retry_budget_s": value}).as_object().cloned().unwrap();
            assert!(validate_advanced(&map).is_err(), "{value}");
        }
        let map = json!({"bash_timeout_s": 0}).as_object().cloned().unwrap();
        assert!(validate_advanced(&map).is_err());
    }

    #[test]
    fn gateway_model_providers_are_validated() {
        let good = json!({"gateway": {"api_base": "http://127.0.0.1:4000/v1",
            "model_providers": {"private-*": "openai-chat"}}})
            .as_object()
            .cloned()
            .unwrap();
        assert!(validate_advanced(&good).is_ok());
        let bad = json!({"gateway": {"api_base": "http://127.0.0.1:4000/v1",
            "model_providers": {"x": "bogus"}}})
            .as_object()
            .cloned()
            .unwrap();
        assert!(validate_advanced(&bad).is_err());
    }
}
