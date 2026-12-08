//! Small, offline model capabilities shared by catalog sync and the connection editor.

use crate::home;
use crate::pyjson;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

const LIMITS: [&str; 2] = ["context_window", "max_output_tokens"];
/// Freehand's reasoning effort levels, in order; "none" turns thinking off where a model allows that.
pub const LEVELS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
/// What a model without published levels is offered.
pub const DEFAULT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// A service decides which levels a model takes, so they are kept per service: by the host of its API address, or by
/// the catalog's provider name where the catalog gives no address. Several names may serve one host, tried in order.
const HOST_PROVIDERS: [(&str, &str); 13] = [
    ("api.openai.com", "openai"),
    ("chatgpt.com", "openai"),
    ("api.anthropic.com", "anthropic"),
    ("generativelanguage.googleapis.com", "google"),
    ("api.x.ai", "xai"),
    ("api.groq.com", "groq"),
    ("api.mistral.ai", "mistral"),
    ("amazonaws.com", "amazon-bedrock"),
    ("openai.azure.com", "azure"),
    ("services.ai.azure.com", "azure-cognitive-services"),
    ("services.ai.azure.com", "azure"),
    ("aiplatform.googleapis.com", "google-vertex"),
    ("aiplatform.googleapis.com", "google-vertex-anthropic"),
];

/// `{service: {model: levels}}`, the service being an API host or, without an address, the provider's name.
pub type Efforts = BTreeMap<String, BTreeMap<String, String>>;

static BUNDLED: OnceLock<Map<String, Value>> = OnceLock::new();
static BUNDLED_EFFORTS: OnceLock<Efforts> = OnceLock::new();

/// Only public, well-formed capability fields may reach the connection editor.
pub fn clean(value: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(source) = value.as_object() else {
        return result;
    };
    for key in LIMITS {
        // `type(v) is int`: a bool is not an int here, and neither is 1.5; only a real integer in range is kept.
        if let Some(n) = source
            .get(key)
            .and_then(Value::as_i64)
            .filter(|n| *n > 0 && *n <= 100_000_000)
        {
            result.insert(key.to_string(), json!(n));
        }
    }
    if let Some(modalities) = source.get("input_modalities").and_then(Value::as_array)
        && !modalities.is_empty()
        && modalities
            .iter()
            .all(|m| m.as_str().is_some_and(|m| !m.is_empty()))
    {
        result.insert(
            "input_modalities".into(),
            json!(sorted_set(
                modalities
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
            )),
        );
    }
    if let Some(Value::Bool(reasoning)) = source.get("reasoning") {
        result.insert("reasoning".into(), json!(reasoning));
    }
    result
}

/// Only the level tables that are well formed: a service that is not an object, a model whose levels are not a
/// string, and a level Freehand does not have are all left out.
pub fn clean_efforts(value: &Value) -> Efforts {
    let mut result = Efforts::new();
    let Some(source) = value.as_object() else {
        return result;
    };
    for (service, models) in source {
        let Some(models) = models.as_object() else {
            continue;
        };
        let mut kept = BTreeMap::new();
        for (name, levels) in models {
            if let Some(levels) = levels.as_str()
                && levels
                    .split_whitespace()
                    .all(|level| LEVELS.contains(&level))
            {
                kept.insert(name.clone(), levels.to_string());
            }
        }
        result.insert(service.clone(), kept);
    }
    result
}

/// The levels the service at `api_base` publishes for `model`: `[]` when they cannot be set, None when unknown.
pub fn efforts(tables: &[Efforts], api_base: &Value, model: &str) -> Option<Vec<String>> {
    let host = hostname(&str_or_empty(api_base)).to_lowercase();
    if host.is_empty() || model.is_empty() {
        return None;
    }
    let mut services: Vec<&str> = HOST_PROVIDERS
        .iter()
        .filter(|(suffix, _)| host == *suffix || host.ends_with(&format!(".{suffix}")))
        .map(|(_, name)| *name)
        .collect();
    services.push(&host);
    let plain = model.split('@').next().unwrap_or("");
    let bare = plain.rsplit('/').next().unwrap_or("");
    let with_default = format!("{plain}@default");
    let mut names: Vec<&str> = Vec::new();
    for candidate in [model, plain, bare, with_default.as_str()] {
        if !names.contains(&candidate) {
            names.push(candidate);
        }
    }
    for table in tables {
        for service in &services {
            let Some(found) = table.get(*service) else {
                continue;
            };
            for name in &names {
                if let Some(levels) = found.get(*name) {
                    return Some(levels.split_whitespace().map(str::to_string).collect());
                }
            }
        }
    }
    None
}

/// The bundled `model-metadata.json` next to the executable's data: `$FREEHAND_HOME/model-metadata.json`. No
/// refresh here: installing, building and using Freehand must not depend on the catalog service being up.
pub fn bundled() -> &'static Map<String, Value> {
    BUNDLED.get_or_init(|| {
        let Some(data) = home::read_json(&home::home().join("model-metadata.json")) else {
            return Map::new();
        };
        let Some(models) = data
            .get("models")
            .filter(|m| m.is_object())
            .and_then(Value::as_object)
        else {
            return Map::new();
        };
        models
            .iter()
            .map(|(name, info)| (name.clone(), Value::Object(clean(info))))
            .collect()
    })
}

/// The bundled effort tables, read once.
pub fn bundled_efforts() -> &'static Efforts {
    BUNDLED_EFFORTS.get_or_init(|| {
        let Some(data) = home::read_json(&home::home().join("model-metadata.json")) else {
            return Efforts::new();
        };
        clean_efforts(data.get("efforts").unwrap_or(&Value::Null))
    })
}

/// The bundled capabilities of `model`; an independent value every time, so a caller may edit what it gets.
pub fn lookup(model: &str) -> Map<String, Value> {
    clean(bundled().get(model).unwrap_or(&Value::Null))
}

/// `urllib.parse.urlparse(url).hostname`: the host without user info, port or brackets, lower-cased; empty when
/// the address has no host at all.
pub fn hostname(url: &str) -> String {
    let rest = match url.find("://") {
        Some(at) => &url[at + 3..],
        // Without a scheme urlsplit puts everything in the path, unless the address starts with "//".
        None if url.starts_with("//") => &url[2..],
        None => return String::new(),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let host = if let Some(end) = authority.strip_prefix('[').and_then(|a| a.find(']')) {
        &authority[1..=end]
    } else {
        match authority.rfind(':') {
            Some(at)
                if !authority[at + 1..].is_empty()
                    && authority[at + 1..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                &authority[..at]
            }
            _ => authority,
        }
    };
    host.to_lowercase()
}

/// `str(value or "")`: what Python turns a config value into before it parses it as an address.
fn str_or_empty(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
        Value::Array(a) if a.is_empty() => String::new(),
        Value::Object(o) if o.is_empty() => String::new(),
        other => pyjson::default(other),
    }
}

/// The set of distinct strings in `values`, sorted, as `sorted(set(...))` gives it.
fn sorted_set(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let set: HashSet<String> = values.into_iter().collect();
    let mut sorted: Vec<String> = set.into_iter().collect();
    sorted.sort();
    sorted
}
