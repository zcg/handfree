//! Newer releases: a daily check in the background and one line in the terminal that names `handfree update`.
//! Only interactive sessions call this; headless runs never do.

use crate::home;
use serde_json::{Map, Value, json};
use std::time::Duration;

const INDEX: &str = "https://api.github.com/repos/zcg/handfree/releases/latest";
const DAY_S: f64 = 24.0 * 3600.0;
const MAX_VERSION_LENGTH: usize = 128;

/// A final release as numbers; None for anything else, which is then neither compared nor shown.
fn version(text: &str) -> Option<Vec<u64>> {
    if text.len() > MAX_VERSION_LENGTH {
        return None;
    }
    let text = text.strip_prefix('v').unwrap_or(text);
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let parts: Option<Vec<u64>> = text.split('.').map(|p| p.parse().ok()).collect();
    let mut parts = parts?;
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

fn state() -> Map<String, Value> {
    home::read_json(&home::home().join("update.json"))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn checked_today(state: &Map<String, Value>) -> bool {
    state
        .get("checked")
        .and_then(Value::as_f64)
        .is_some_and(|at| (0.0..DAY_S).contains(&(home::now() - at)))
}

pub fn enabled() -> bool {
    let off = std::env::var("FREEHAND_NO_UPDATE_CHECK").is_ok_and(|v| !v.is_empty())
        || std::env::var("HANDFREE_NO_UPDATE_CHECK").is_ok_and(|v| !v.is_empty());
    if off {
        return false;
    }
    let setting = crate::settings::load_settings()
        .get("update_check")
        .cloned()
        .unwrap_or(Value::Bool(true));
    setting != Value::Bool(false)
}

/// The latest release the last check saw, when it is newer than this one.
pub fn newer() -> Option<String> {
    let latest = state()
        .get("latest")
        .and_then(Value::as_str)
        .map(str::to_string)?;
    let found = version(&latest)?;
    let current = version(crate::cli::VERSION)?;
    (found > current).then_some(latest)
}

fn check_once() {
    if !enabled() || checked_today(&state()) {
        return;
    }
    let mut state = state();
    if checked_today(&state) {
        return;
    }
    state.insert("checked".into(), json!(home::now()));
    let _ = home::atomic_write_json(
        &home::home().join("update.json"),
        &Value::Object(state.clone()),
    );
    let Ok(data) = crate::auth::get_json(INDEX, None, Duration::from_secs(10)) else {
        return;
    };
    let Some(tag) = data["tag_name"].as_str() else {
        return;
    };
    let latest = tag.strip_prefix('v').unwrap_or(tag);
    if version(latest).is_some() {
        state.insert("latest".into(), json!(latest));
        let _ = home::atomic_write_json(&home::home().join("update.json"), &Value::Object(state));
    }
}

/// Check once, or keep checking daily until the interactive session ends. A full-day wait can miss time spent
/// asleep; the shared timestamp decides when one of the running terminals can contact the release index again.
pub fn check_later() {
    if !enabled() {
        return;
    }
    std::thread::spawn(|| {
        loop {
            if !enabled() {
                return;
            }
            if !checked_today(&state()) {
                check_once();
            }
            std::thread::sleep(Duration::from_secs(15 * 60));
        }
    });
}

/// The line for the start of an interactive session.
pub fn notice() -> Option<String> {
    let latest = newer()?;
    enabled().then(|| format!("handfree {latest} is available: handfree update"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_final_numbers_and_trailing_zeroes_do_not_matter() {
        assert_eq!(version("v0.4.1"), Some(vec![0, 4, 1]));
        assert_eq!(version("0.4.1.0"), Some(vec![0, 4, 1]));
        assert_eq!(version("0.5"), Some(vec![0, 5]));
        assert!(version("0.5.0-beta").is_none());
        assert!(version("").is_none());
        assert!(version("nightly").is_none());
    }
}
