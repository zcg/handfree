//! `$FREEHAND_HOME/models.json`: the model list a service reports and the context windows and prices of an
//! external catalog, merged into the cache that new sessions and `handfree models` read.
use crate::auth::{self, HttpFail};
use crate::config::truthy;
use crate::providers::ProviderKind;
use crate::{home, pyjson, settings};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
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

fn anthropic_models(key: &str, base: &str) -> Result<Vec<Value>, String> {
    let mut models = vec![];
    let mut after: Option<String> = None;
    loop {
        let mut url = format!("{}/v1/models", base.trim_end_matches('/'));
        if let Some(id) = &after {
            url.push_str(&format!("?after_id={id}"));
        }
        let page = auth::http_agent(FETCH_TIMEOUT)
            .get(&url)
            .set("Authorization", &format!("Bearer {key}"))
            .set("anthropic-version", ANTHROPIC_VERSION)
            .call();
        let page = match page {
            Ok(r) => serde_json::from_str::<Value>(&r.into_string().map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?,
            Err(ureq::Error::Status(code, r)) => {
                return Err(http_text(HttpFail::Status {
                    code,
                    reason: r.status_text().to_string(),
                    body: String::new(),
                }));
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(http_text(HttpFail::Transport(t.to_string())));
            }
        };
        for m in page["data"].as_array().into_iter().flatten() {
            models.push(json!({"slug": m["id"], "display_name": m["display_name"], "context_window": m["max_input_tokens"], "visibility": "list",
                               "input_modalities": provider_modalities(m)}));
        }
        match (page["has_more"].as_bool(), page["last_id"].as_str()) {
            (Some(true), Some(last)) => after = Some(last.to_string()),
            _ => return Ok(models),
        }
    }
}

/// The key a connection's own model list is cached under: the protocol and the address, without a trailing slash.
pub fn list_key(api_base: &str, provider_name: &str) -> String {
    format!("{provider_name}|{}", api_base.trim_end_matches('/'))
}

/// How long a provider's list is trusted. Half an hour keeps `/model` instant while still noticing a model the
/// gateway added during the day.
pub const REFRESH_AFTER_S: f64 = 30.0 * 60.0;

/// Whether a list is old enough to fetch again; no list at all is always stale.
fn is_stale(age: Option<f64>) -> bool {
    age.is_none_or(|age| age >= REFRESH_AFTER_S)
}

/// When each connection's list was last checked, in a tiny file of its own. Keeping it out of `models.json` is
/// what lets an unchanged list be thrown away without rewriting the whole (several thousand model) cache.
fn stamp_path() -> PathBuf {
    home::home().join("models_stamp.json")
}

fn record_check(key: &str) -> Result<(), String> {
    let path = stamp_path();
    let mut stamps = match home::read_json(&path) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    stamps.insert(key.to_string(), json!(home::now()));
    home::atomic_write_json(&path, &Value::Object(stamps))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// How long ago this connection's list was checked: the small stamp file first, the old in-cache field for
/// sessions written before the split.
fn list_age(api_base: &str, provider_name: &str) -> Option<f64> {
    let key = list_key(api_base, provider_name);
    let stamped = home::read_json(&stamp_path()).and_then(|v| v.get(&key).and_then(Value::as_f64));
    let at = stamped.or_else(|| {
        settings::with_models(|cache| {
            cache
                .get("provider_lists_at")
                .and_then(|times| times.get(&key))
                .and_then(Value::as_f64)
        })
    });
    at.map(|at| home::now() - at)
}

/// Waits, for a first open with nothing cached, until the background fetch has written the list. The caller caps
/// the wait; the interface keeps working either way.
pub fn wait_for_list(api_base: &str, provider_name: &str, timeout: Duration) -> bool {
    let until = Instant::now() + timeout;
    loop {
        if has_cached_list(api_base, provider_name) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

static REFRESHING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// How long a failed list stays quiet: a gateway that is down must not be asked again on every picker and every
/// session start.
const FAIL_QUIET: Duration = Duration::from_secs(60);
static FAILED: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);

fn failed_recently(key: &str) -> bool {
    let mut slot = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(failed) = slot.as_mut() else {
        return false;
    };
    match failed.get(key) {
        Some((at, _)) if at.elapsed() < FAIL_QUIET => true,
        Some(_) => {
            failed.remove(key);
            false
        }
        None => false,
    }
}

fn note_failure(key: &str, error: &str) {
    let error: String = error.chars().take(160).collect();
    let mut slot = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    slot.get_or_insert_with(HashMap::new)
        .insert(key.to_string(), (Instant::now(), error));
}

fn note_success(key: &str) {
    if let Some(failed) = FAILED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        failed.remove(key);
    }
}

/// The last failure of this connection's list, while it is still recent, for the picker to show.
pub fn last_error(api_base: &str, provider_name: &str) -> Option<String> {
    let key = list_key(api_base, provider_name);
    let slot = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref()?
        .get(&key)
        .filter(|(at, _)| at.elapsed() < FAIL_QUIET)
        .map(|(_, error)| error.clone())
}

/// Whether this connection has a list of its own, as opposed to the all-models fallback below.
pub fn has_cached_list(api_base: &str, provider_name: &str) -> bool {
    settings::with_models(|cache| {
        cache
            .get("provider_lists")
            .and_then(|lists| lists.get(list_key(api_base, provider_name)))
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
    })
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

/// Fetches a connection's list in a thread of its own, at most once at a time. Returns whether a fetch was
/// started, so the interface can say it is refreshing instead of waiting for it.
pub fn refresh_models_in_background(
    token: String,
    api_base: String,
    provider_name: String,
) -> bool {
    let key = list_key(&api_base, &provider_name);
    if failed_recently(&key) {
        return refreshing(&key);
    }
    if !is_stale(list_age(&api_base, &provider_name)) {
        return false;
    }
    if start_refresh(token, api_base, provider_name) {
        return true;
    }
    // Another caller (the prefetch at session start) is already fetching: the picker should still wait for it.
    refreshing(&key)
}

fn refreshing(key: &str) -> bool {
    REFRESHING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|running| running.contains(key))
}

/// Starts the fetch when this connection has no list yet. Called when a session opens, so the first `/model` has
/// the provider's list instead of making the person reopen the picker.
pub fn prefetch_models(token: String, api_base: String, provider_name: String) -> bool {
    if failed_recently(&list_key(&api_base, &provider_name))
        || !is_stale(list_age(&api_base, &provider_name))
    {
        return false;
    }
    start_refresh(token, api_base, provider_name)
}

fn start_refresh(token: String, api_base: String, provider_name: String) -> bool {
    let key = list_key(&api_base, &provider_name);
    {
        let mut slot = REFRESHING.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.get_or_insert_with(HashSet::new).insert(key.clone()) {
            return false;
        }
    }
    std::thread::spawn(move || {
        // A panic in the fetch must clear this connection's entry, or it would never be refreshed again.
        struct Done(String);
        impl Drop for Done {
            fn drop(&mut self) {
                if let Some(running) = REFRESHING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    running.remove(&self.0);
                }
            }
        }
        let _done = Done(key.clone());
        match refresh_models(&token, &api_base, &provider_name) {
            Ok(_) => note_success(&key),
            Err(e) => note_failure(&key, &e),
        }
    });
    true
}

/// Fetches the model list with its metadata (context windows) and caches it in `$FREEHAND_HOME/models.json`.
pub fn refresh_models(
    token: &str,
    api_base: &str,
    provider_name: &str,
) -> Result<Vec<Value>, String> {
    let models: Vec<Value> = if provider_name == ProviderKind::Anthropic.name() {
        anthropic_models(token, api_base)?
    } else {
        let data = auth::get_json(
            &format!("{}/models", api_base.trim_end_matches('/')),
            (!token.is_empty()).then_some(token),
            FETCH_TIMEOUT,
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
    // The list itself is only written when it or the metadata changed. A check that found the same list updates
    // the tiny stamp file and throws the parsed copy away, instead of rewriting a megabyte of cache every half
    // hour.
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
    record_check(&key)?;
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
    for key in ["provider_lists", "provider_lists_at"] {
        if let Some(value) = previous.get(key) {
            data[key] = value.clone();
        }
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
    fn a_failure_is_quiet_for_a_minute_and_cleared_by_a_success() {
        let base = "http://fail.invalid/v1";
        let provider = "openai-responses";
        let key = list_key(base, provider);
        note_failure(&key, "boom");
        assert!(failed_recently(&key));
        assert_eq!(last_error(base, provider).as_deref(), Some("boom"));
        note_success(&key);
        assert!(!failed_recently(&key));
        assert!(last_error(base, provider).is_none());
    }

    #[test]
    fn a_check_is_stamped_without_rewriting_models_json() {
        let scratch = scratch_home("models-stamp");
        let base = "http://example.invalid/v1";
        let provider = "openai-responses";
        let key = list_key(base, provider);
        record_check(&key).unwrap();
        let age = list_age(base, provider).expect("a stamp");
        assert!((0.0..5.0).contains(&age), "{age}");
        assert!(
            !scratch.dir.join("home/models.json").is_file(),
            "a check with no new list does not create the big cache"
        );
    }

    #[test]
    fn a_fetch_already_running_counts_as_refreshing() {
        let _scratch = scratch_home("models-inflight");
        let base = "http://example.invalid/v1";
        let provider = "openai-responses";
        let key = list_key(base, provider);
        REFRESHING
            .lock()
            .unwrap()
            .get_or_insert_with(HashSet::new)
            .insert(key.clone());
        let refreshing = refresh_models_in_background(String::new(), base.into(), provider.into());
        if let Some(running) = REFRESHING.lock().unwrap().as_mut() {
            running.remove(&key);
        }
        assert!(
            refreshing,
            "the picker must wait for the fetch already running"
        );
    }

    #[test]
    fn a_list_is_trusted_for_half_an_hour() {
        assert!(is_stale(None), "no list is always worth fetching");
        assert!(!is_stale(Some(0.0)));
        assert!(!is_stale(Some(REFRESH_AFTER_S - 1.0)));
        assert!(is_stale(Some(REFRESH_AFTER_S)));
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
        assert!(has_cached_list(
            "https://api.example.com/v1",
            "openai-responses"
        ));
        assert!(!has_cached_list("https://api.example.com/v1", "anthropic"));
    }
}
