//! `$FREEHAND_HOME/models.json`: the model list a service reports and the context windows and prices of an
//! external catalog, merged into the cache that new sessions and `handfree models` read.
use crate::auth::{self, HttpFail};
use crate::config::truthy;
use crate::providers::ProviderKind;
use crate::{home, pyjson, settings};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_CATALOG_URL: &str = "https://models.dev/api.json";

fn known_models(cache: &Map<String, Value>) -> Map<String, Value> {
    cache
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn merge(prev: Option<&Value>, update: impl IntoIterator<Item = (String, Value)>) -> Value {
    let mut merged = prev.and_then(Value::as_object).cloned().unwrap_or_default();
    merged.extend(update);
    Value::Object(merged)
}

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

fn http_text(e: HttpFail) -> String {
    e.to_string()
}

/// The modalities a provider's model list publishes, in the shape the cache keeps: `["text", "image", ...]`.
///
/// A service may say `modalities.input`, `input_modalities`, or just `attachment: true` (the catalog's word for an
/// image-capable model); each is read where it appears, and a missing answer stays missing rather than guessed.
fn provider_modalities(m: &Value) -> Value {
    if let Some(list) = m["modalities"]["input"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        return Value::Array(list.clone());
    }
    if let Some(list) = m["input_modalities"].as_array().filter(|a| !a.is_empty()) {
        return Value::Array(list.clone());
    }
    if let Some(list) = m["architecture"]["input_modalities"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        return Value::Array(list.clone());
    }
    if m["attachment"].as_bool() == Some(true) {
        return json!(["text", "image"]);
    }
    Value::Null
}

fn write_cache(data: &Value) -> Result<(), String> {
    let path = home::home().join("models.json");
    home::atomic_write_json(&path, data)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// What the Anthropic SDK that FreeHand uses sends: a Bearer key and this API version.
const ANTHROPIC_VERSION: &str = "2026-10-21";

fn anthropic_models(key: &str, base: &str, timeout: Duration) -> Result<Vec<Value>, String> {
    let deadline = Instant::now() + timeout;
    let mut models = vec![];
    let mut after: Option<String> = None;
    for _ in 0..100 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("listing models timed out".to_string());
        }
        let mut url = format!("{}/v1/models", base.trim_end_matches('/'));
        if let Some(id) = &after {
            url.push_str(&format!("?after_id={id}"));
        }
        let page = auth::http_agent(&url, left)
            .get(&url)
            .header("Authorization", format!("Bearer {key}"))
            .header("anthropic-version", ANTHROPIC_VERSION)
            .call();
        let page = match page {
            Ok(mut r) => {
                let status = r.status().as_u16();
                let reason = r.status().canonical_reason().unwrap_or("").to_string();
                let mut bytes = Vec::new();
                let mut limited = r.body_mut().with_config().limit(10_000_000).reader();
                limited.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if (300..400).contains(&status) {
                    return Err(crate::providers::http::REDIRECT_ERROR.to_string());
                }
                if status >= 400 {
                    return Err(http_text(HttpFail::Status {
                        code: status,
                        reason,
                        body: text,
                    }));
                }
                serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?
            }
            Err(e) => return Err(http_text(HttpFail::Transport(e.to_string()))),
        };
        for m in page["data"].as_array().into_iter().flatten() {
            models.push(json!({"slug": m["id"], "display_name": m["display_name"], "context_window": m["max_input_tokens"], "visibility": "list",
                               "input_modalities": provider_modalities(m)}));
        }
        match (page["has_more"].as_bool(), page["last_id"].as_str()) {
            (Some(true), Some(last)) if after.as_deref() != Some(last) => {
                after = Some(last.to_string())
            }
            (Some(true), Some(_)) => {
                return Err("the model list repeated its cursor".to_string());
            }
            _ => return Ok(models),
        }
    }
    Err("the model list has too many pages".to_string())
}

/// The key a connection's own model list is cached under: the protocol and the address, without a trailing slash.
pub fn list_key(api_base: &str, provider_name: &str) -> String {
    format!("{provider_name}|{}", api_base.trim_end_matches('/'))
}

/// How long `/model` waits for a connection's current list before showing the cached one. The list is fetched when
/// the picker is opened, not on a timer, so a model added to or changed on the gateway shows up on the next open.
pub const PICKER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `/model` trusts an in-memory list before refreshing it in the background.
pub const PICKER_FRESH: Duration = Duration::from_secs(600);

struct PickerEntry {
    at: Instant,
    models: Vec<Value>,
}

static PICKER_CACHE: OnceLock<Mutex<HashMap<String, PickerEntry>>> = OnceLock::new();
static PICKER_LOADING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn picker_cache() -> &'static Mutex<HashMap<String, PickerEntry>> {
    PICKER_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn picker_loading() -> &'static Mutex<HashSet<String>> {
    PICKER_LOADING.get_or_init(|| Mutex::new(HashSet::new()))
}

fn picker_key(api_base: &str, provider_name: &str) -> String {
    format!(
        "{}|{}",
        home::home().display(),
        list_key(api_base, provider_name)
    )
}

fn remember_picker_models(api_base: &str, provider_name: &str, models: &[Value]) {
    let key = picker_key(api_base, provider_name);
    let mut cache = picker_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(
        key,
        PickerEntry {
            at: Instant::now(),
            models: models.to_vec(),
        },
    );
}

/// Refreshes one connection in the background; at most one request per connection runs at a time.
fn spawn_picker_refresh(token: String, api_base: String, provider_name: String) {
    let key = picker_key(&api_base, &provider_name);
    {
        let mut loading = picker_loading().lock().unwrap_or_else(|e| e.into_inner());
        if !loading.insert(key.clone()) {
            return;
        }
    }
    std::thread::spawn(move || {
        let _ = refresh_models(&token, &api_base, &provider_name);
        let mut loading = picker_loading().lock().unwrap_or_else(|e| e.into_inner());
        loading.remove(&key);
    });
}

/// The list `/model` shows: a fresh in-memory answer without touching the network; a stale answer shown at once
/// while a background refresh updates the cache; the connection's cached list when only that is known; and a
/// synchronous fetch only when there is nothing to show at all.
pub fn models_for_picker(
    token: &str,
    api_base: &str,
    provider_name: &str,
) -> (Vec<Value>, Option<String>) {
    models_for_picker_within(token, api_base, provider_name, PICKER_FRESH)
}

fn models_for_picker_within(
    token: &str,
    api_base: &str,
    provider_name: &str,
    fresh: Duration,
) -> (Vec<Value>, Option<String>) {
    let key = picker_key(api_base, provider_name);
    let memory = {
        let cache = picker_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(&key)
            .map(|entry| (entry.models.clone(), entry.at.elapsed() < fresh))
    };
    if let Some((models, is_fresh)) = memory {
        if is_fresh {
            return (models, None);
        }
        if !models.is_empty() {
            spawn_picker_refresh(
                token.to_string(),
                api_base.to_string(),
                provider_name.to_string(),
            );
            return (models, None);
        }
    }
    let disk = cached_models(api_base, provider_name);
    if !disk.is_empty() {
        remember_picker_models(api_base, provider_name, &disk);
        spawn_picker_refresh(
            token.to_string(),
            api_base.to_string(),
            provider_name.to_string(),
        );
        return (disk, None);
    }
    match refresh_models_within(token, api_base, provider_name, PICKER_TIMEOUT) {
        Ok(models) => {
            remember_picker_models(api_base, provider_name, &models);
            (models, None)
        }
        Err(error) => (cached_models(api_base, provider_name), Some(error)),
    }
}

/// The model list this connection last published, from `models.json`, without touching the network. The catalog's
/// five thousand entries are metadata for models no provider listed; they are never this connection's list.
pub fn cached_models(api_base: &str, provider_name: &str) -> Vec<Value> {
    settings::with_models(|cache| {
        let Some(known) = cache.get("models").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(list) = cache
            .get("provider_lists")
            .and_then(|lists| lists.get(list_key(api_base, provider_name)))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let slugs: Vec<&str> = list
            .iter()
            .filter_map(Value::as_str)
            .filter(|slug| known.contains_key(*slug))
            .collect();
        slugs
            .into_iter()
            .map(|slug| {
                let meta = known.get(slug);
                let field = |name: &str| {
                    meta.map_or(Value::Null, |m| m.get(name).cloned().unwrap_or(Value::Null))
                };
                json!({
                    "slug": slug,
                    "display_name": field("display_name"),
                    "context_window": field("context_window"),
                    "input_modalities": field("input_modalities"),
                })
            })
            .collect()
    })
}

/// Fetches a connection's model list now, for an interface the person just opened (`/model`, `/provider`). On
/// success the fresh list is returned; on failure the cached list is returned with the error so the picker still
/// opens and says what went wrong.
pub fn models_now(
    token: &str,
    api_base: &str,
    provider_name: &str,
) -> (Vec<Value>, Option<String>) {
    models_now_within(token, api_base, provider_name, PICKER_TIMEOUT)
}

fn models_now_within(
    token: &str,
    api_base: &str,
    provider_name: &str,
    timeout: Duration,
) -> (Vec<Value>, Option<String>) {
    match refresh_models_within(token, api_base, provider_name, timeout) {
        Ok(models) => (models, None),
        Err(error) => (cached_models(api_base, provider_name), Some(error)),
    }
}

/// Fetches the model list with its metadata (context windows) and caches it in `$FREEHAND_HOME/models.json`.
pub fn refresh_models(
    token: &str,
    api_base: &str,
    provider_name: &str,
) -> Result<Vec<Value>, String> {
    refresh_models_within(token, api_base, provider_name, FETCH_TIMEOUT)
}

fn refresh_models_within(
    token: &str,
    api_base: &str,
    provider_name: &str,
    timeout: Duration,
) -> Result<Vec<Value>, String> {
    let models: Vec<Value> = if provider_name == ProviderKind::Anthropic.name() {
        anthropic_models(token, api_base, timeout)?
    } else {
        let data = auth::get_json(
            &format!("{}/models", api_base.trim_end_matches('/')),
            (!token.is_empty()).then_some(token),
            timeout,
        )
        .map_err(http_text)?;
        match data["models"].as_array().filter(|m| !m.is_empty()) {
            Some(models) => models.clone(),
            None => data["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m.is_object())
                .map(|m| {
                    let first = |keys: &[&Value]| keys.iter().find(|v| truthy(v)).map_or(Value::Null, |v| (*v).clone());
                    json!({
                        "slug": m["id"],
                        "display_name": first(&[&m["name"], &m["display_name"]]),
                        "context_window": first(&[&m["context_window"], &m["context_length"], &m["max_model_len"], &m["input_token_limit"], &m["top_provider"]["context_length"]]),
                        "input_modalities": provider_modalities(m),
                    })
                })
                .collect(),
        }
    };
    let _lock =
        settings::lock().map_err(|e| format!("cannot lock {}: {e}", home::home().display()))?;
    let cached = settings::models_cache();
    let mut known = known_models(&cached);
    for m in &models {
        let Some(slug) = m["slug"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let update = [
            "display_name",
            "context_window",
            "visibility",
            "input_modalities",
        ]
        .iter()
        .filter(|k| !m[**k].is_null())
        .map(|k| (k.to_string(), m[*k].clone()));
        let merged = merge(known.get(slug), update);
        known.insert(slug.to_string(), merged);
    }
    // The list itself, in this connection's own order, so a picker can open on it without a request.
    let key = list_key(api_base, provider_name);
    let mut lists = cached
        .get("provider_lists")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let slugs: Vec<Value> = models
        .iter()
        .filter_map(|m| m["slug"].as_str())
        .map(|slug| json!(slug))
        .collect();
    lists.insert(key.clone(), Value::Array(slugs));
    let lists = Value::Object(lists);
    // The list itself is only written when it or the metadata changed, so an unchanged list does not rewrite the
    // cache.
    let same = cached
        .get("models")
        .and_then(Value::as_object)
        .is_some_and(|old| *old == known)
        && cached.get("provider_lists") == Some(&lists);
    if !same {
        // Keep `catalog_synced`: it is what the background refresh measures its 24 hours from, and losing it here
        // would make every later start fetch the catalog again.
        let mut cache = json!({"fetched": home::now(), "models": known, "provider_lists": lists});
        if let Some(synced) = settings::models_cache().get("catalog_synced").cloned() {
            cache["catalog_synced"] = synced;
        }
        write_cache(&cache)?;
    }
    remember_picker_models(api_base, provider_name, &models);
    Ok(models)
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|_| v.is_number())
}

/// Syncs model context windows and per-token pricing from an external JSON catalog (default models.dev) into
/// models.json. Returns how many model entries were updated; 0 when catalog sync is disabled.
pub fn sync_catalog(url: Option<&str>) -> Result<usize, String> {
    sync_catalog_into(url, "catalog_synced")
}

/// How long a catalog sync is trusted before a background one is worth starting.
pub const CATALOG_FRESH_S: f64 = 24.0 * 3600.0;

/// Syncs the catalog when the last one is older than `CATALOG_FRESH_S`, at most once per process, and never
/// blocks the caller on the network: the result lands in models.json for the next capability lookup.
///
/// This is what makes a model released after this build understood: its provider lists it, and the catalog says
/// what it takes. A missing or failed sync changes nothing, and a model nobody lists stays `unknown`.
pub fn refresh_catalog_in_background() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let settings = settings::load_settings();
        if matches!(settings.get("model_catalog_url"), Some(v) if !truthy(v)) {
            return; // the person turned it off
        }
        let last = settings::models_cache()
            .get("catalog_synced")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if home::now() - last < CATALOG_FRESH_S {
            return;
        }
        std::thread::spawn(|| {
            let _ = sync_catalog(None);
        });
    });
}

/// `sync_catalog`, recording when it ran under `stamp` so a background refresh can tell how old it is.
fn sync_catalog_into(url: Option<&str>, stamp: &str) -> Result<usize, String> {
    let settings = settings::load_settings();
    let target = match url {
        Some(u) => u.to_string(),
        None => match settings.get("model_catalog_url") {
            None => DEFAULT_CATALOG_URL.to_string(),
            Some(v) if !truthy(v) => return Ok(0),
            Some(v) => v
                .as_str()
                .map_or_else(|| pyjson::default(v), str::to_string),
        },
    };
    if target.is_empty() {
        return Ok(0);
    }
    let raw = auth::get_json(&target, None, Duration::from_secs(15)).map_err(http_text)?;
    let Some(raw) = raw.as_object() else {
        return Ok(0);
    };
    let mut updates: Map<String, Value> = Map::new();
    for prov in raw.values() {
        let Some(models) = prov.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (slug, info) in models {
            let Some(info) = info.as_object() else {
                continue;
            };
            let mut entry = Map::new();
            if let Some(name) = info.get("name").filter(|v| truthy(v)) {
                entry.insert(
                    "display_name".into(),
                    json!(
                        name.as_str()
                            .map_or_else(|| pyjson::default(name), str::to_string)
                    ),
                );
            }
            let modalities = info
                .get("modalities")
                .and_then(|m| m.get("input"))
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .cloned()
                .or_else(|| {
                    (info.get("attachment").and_then(Value::as_bool) == Some(true))
                        .then(|| vec![json!("text"), json!("image")])
                });
            if let Some(modalities) = modalities {
                entry.insert("input_modalities".into(), Value::Array(modalities));
            }
            if let Some(ctx) = info
                .get("limit")
                .and_then(|l| l.get("context"))
                .and_then(number)
                .filter(|c| *c > 0.0)
            {
                entry.insert("context_window".into(), json!(ctx as i64));
            }
            if let Some(cost) = info.get("cost").and_then(Value::as_object)
                && let (Some(input), Some(output)) = (
                    cost.get("input").and_then(number),
                    cost.get("output").and_then(number),
                )
            {
                let (input, output) = (input / 1e6, output / 1e6);
                let cache_read = cost.get("cache_read").and_then(number).unwrap_or(0.0) / 1e6;
                let cache_write = cost
                    .get("cache_write")
                    .and_then(number)
                    .map_or(input, |w| w / 1e6);
                entry.insert("pricing".into(), json!({"input": input, "cached_input": cache_read, "cache_write": cache_write, "output": output}));
            }
            if !entry.is_empty() {
                let short = slug.rsplit('/').next().unwrap_or(slug);
                for key in [slug.as_str(), short] {
                    updates.insert(key.to_string(), Value::Object(entry.clone()));
                }
            }
        }
    }
    if updates.is_empty() {
        return Ok(0);
    }
    let _lock =
        settings::lock().map_err(|e| format!("cannot lock {}: {e}", home::home().display()))?;
    let previous = settings::models_cache();
    let mut known = known_models(&previous);
    for (slug, entry) in &updates {
        let merged = merge(
            known.get(slug),
            entry.as_object().cloned().unwrap_or_default(),
        );
        known.insert(slug.clone(), merged);
    }
    let now = home::now();
    let mut data = json!({"fetched": now, "models": known});
    // A catalog sync refreshes metadata; the provider's own lists (and their order) belong to the connections.
    if let Some(value) = previous.get("provider_lists") {
        data["provider_lists"] = value.clone();
    }
    data[stamp] = json!(now);
    write_cache(&data)?;
    Ok(updates.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_home::scratch_home;

    #[test]
    fn models_now_always_asks_the_service_and_sees_a_changed_list() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let _scratch = scratch_home("models-now");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for reply in ["first", "second"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = json!({"data": [{"id": reply}]}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let (first, first_error) =
            models_now_within("key", &base, "openai-responses", Duration::from_secs(2));
        assert!(first_error.is_none(), "{first_error:?}");
        assert_eq!(first[0]["slug"], "first");
        // No freshness window: the next open asks the service again and gets the changed list.
        let (second, second_error) =
            models_now_within("key", &base, "openai-responses", Duration::from_secs(2));
        assert!(second_error.is_none(), "{second_error:?}");
        assert_eq!(second[0]["slug"], "second");
        server.join().unwrap();
    }

    #[test]
    fn anthropic_pagination_stops_on_a_repeated_cursor() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"data":[{"id":"m"}],"has_more":true,"last_id":"same"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let err = refresh_models_within(
            "key",
            &base,
            ProviderKind::Anthropic.name(),
            Duration::from_secs(2),
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(err.contains("repeated its cursor"), "{err}");
    }

    #[test]
    fn models_now_falls_back_to_the_cached_list_when_the_service_fails() {
        let scratch = scratch_home("models-now-fail");
        let base = "http://127.0.0.1:1/v1";
        let key = list_key(base, "openai-responses");
        let mut lists = Map::new();
        lists.insert(key, json!(["cached-model"]));
        let data = json!({
            "models": {"cached-model": {"display_name": "Cached Model"}},
            "provider_lists": lists
        });
        std::fs::write(scratch.dir.join("home/models.json"), data.to_string()).unwrap();
        let (models, error) =
            models_now_within("key", base, "openai-responses", Duration::from_millis(300));
        assert!(error.is_some());
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["slug"], "cached-model");
    }

    #[test]
    fn a_cached_list_is_read_without_a_request() {
        let scratch = scratch_home("models-list");
        let key = list_key("https://api.example.com/v1/", "openai-responses");
        let mut lists = Map::new();
        lists.insert(key, json!(["beta", "alpha"]));
        let data = json!({
            "models": {
                "alpha": {"display_name": "Alpha", "context_window": 1000},
                "beta": {"context_window": 2000}
            },
            "provider_lists": lists
        });
        std::fs::write(scratch.dir.join("home/models.json"), data.to_string()).unwrap();
        let listed = cached_models("https://api.example.com/v1", "openai-responses");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["slug"], "beta");
        assert_eq!(listed[0]["context_window"], 2000);
        assert_eq!(listed[1]["display_name"], "Alpha");
    }

    #[test]
    fn picker_uses_a_fresh_cache_without_another_request() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let _scratch = scratch_home("picker-fresh");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = json!({"data": [{"id": "first"}]}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        let (first, first_error) =
            models_for_picker_within("key", &base, "openai-responses", Duration::from_secs(60));
        assert!(first_error.is_none(), "{first_error:?}");
        assert_eq!(first[0]["slug"], "first");
        let (second, second_error) =
            models_for_picker_within("key", &base, "openai-responses", Duration::from_secs(60));
        assert!(second_error.is_none(), "{second_error:?}");
        assert_eq!(second[0]["slug"], "first");
        server.join().unwrap();
    }

    #[test]
    fn picker_shows_the_cached_list_and_refreshes_in_the_background() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let scratch = scratch_home("picker-stale");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let key = list_key(&base, "openai-responses");
        let mut lists = Map::new();
        lists.insert(key, json!(["cached"]));
        let data = json!({
            "models": {"cached": {"display_name": "Cached"}},
            "provider_lists": lists
        });
        std::fs::write(scratch.dir.join("home/models.json"), data.to_string()).unwrap();
        let (served_tx, served_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = json!({"data": [{"id": "fresh"}]}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = served_tx.send(());
        });
        let (first, error) =
            models_for_picker_within("key", &base, "openai-responses", Duration::from_secs(600));
        assert!(error.is_none(), "{error:?}");
        assert_eq!(first[0]["slug"], "cached");
        served_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the background refresh reaches the service");
        server.join().unwrap();
        let mut saw_fresh = false;
        for _ in 0..200 {
            let (models, error) = models_for_picker_within(
                "key",
                &base,
                "openai-responses",
                Duration::from_secs(600),
            );
            if error.is_none() && models.first().and_then(|m| m["slug"].as_str()) == Some("fresh") {
                saw_fresh = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_fresh, "the background refresh lands in the cache");
        std::thread::sleep(Duration::from_millis(50));
    }
}
