//! The environment bash commands get (`shell_environment_policy`). Not a security boundary: it keeps API keys and
//! tokens out of commands for people who ask for that, so the model does not see them in output by accident.

use serde_json::Value;
use std::collections::BTreeMap;

const CORE_ENV: [&str; 14] = [
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "FREEHAND_HOME",
    "HANDFREE_HOME",
    "FREEHAND_SESSION",
];
const DEFAULT_ENV_EXCLUDES: [&str; 3] = ["*KEY*", "*SECRET*", "*TOKEN*"];

/// Shell-style pattern match (`*`, `?`, `[...]`), case-sensitive as fnmatchcase.
pub fn fnmatch(name: &str, pattern: &str) -> bool {
    fn go(n: &[char], p: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| go(&n[i..], &p[1..])),
            Some('?') => !n.is_empty() && go(&n[1..], &p[1..]),
            Some('[') => {
                let Some(end) = p.iter().skip(1).position(|&c| c == ']').map(|i| i + 1) else {
                    return n.first() == Some(&'[') && go(&n[1..], &p[1..]);
                };
                let Some(&c) = n.first() else { return false };
                let set = &p[1..end];
                let (negate, set) = match set.first() {
                    Some('!') => (true, &set[1..]),
                    _ => (false, set),
                };
                let mut hit = false;
                let mut i = 0;
                while i < set.len() {
                    if i + 2 < set.len() && set[i + 1] == '-' {
                        hit |= set[i] <= c && c <= set[i + 2];
                        i += 3;
                    } else {
                        hit |= set[i] == c;
                        i += 1;
                    }
                }
                hit != negate && go(&n[1..], &p[end + 1..])
            }
            Some(&c) => n.first() == Some(&c) && go(&n[1..], &p[1..]),
        }
    }
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    go(&n, &p)
}

fn patterns(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| p.as_str().map(str::to_uppercase))
                .collect()
        })
        .unwrap_or_default()
}

pub fn filter_env(env: BTreeMap<String, String>, policy: &Value) -> BTreeMap<String, String> {
    let Some(policy) = policy.as_object().filter(|p| !p.is_empty()) else {
        return env;
    };
    let inherit = policy
        .get("inherit")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("all")
        .to_lowercase();
    let mut out: BTreeMap<String, String> = match inherit.as_str() {
        "none" => BTreeMap::new(),
        "core" => env
            .into_iter()
            .filter(|(k, _)| CORE_ENV.contains(&k.as_str()))
            .collect(),
        _ => env,
    };
    let mut excludes: Vec<String> =
        if policy.get("ignore_default_excludes") == Some(&Value::Bool(false)) {
            DEFAULT_ENV_EXCLUDES.iter().map(|s| s.to_string()).collect()
        } else {
            Vec::new()
        };
    excludes.extend(patterns(policy.get("exclude").unwrap_or(&Value::Null)));
    if !excludes.is_empty() {
        out.retain(|k, _| !excludes.iter().any(|p| fnmatch(&k.to_uppercase(), p)));
    }
    let only = patterns(policy.get("include_only").unwrap_or(&Value::Null));
    if !only.is_empty() {
        out.retain(|k, _| only.iter().any(|p| fnmatch(&k.to_uppercase(), p)));
    }
    if let Some(Value::Object(set)) = policy.get("set") {
        for (k, v) in set {
            match v {
                Value::Null => {}
                Value::String(s) => {
                    out.insert(k.clone(), s.clone());
                }
                Value::Bool(b) => {
                    out.insert(k.clone(), if *b { "True" } else { "False" }.into());
                }
                Value::Number(n) if n.is_f64() => {
                    out.insert(
                        k.clone(),
                        crate::pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
                    );
                }
                other => {
                    out.insert(k.clone(), crate::pyjson::default(other));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env() -> BTreeMap<String, String> {
        [
            ("PATH", "/bin"),
            ("OPENAI_API_KEY", "k"),
            ("MY_TOKEN", "t"),
            ("HOME", "/h"),
            ("X", "x"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn no_policy_inherits_everything() {
        assert_eq!(filter_env(env(), &Value::Null).len(), 5);
    }

    #[test]
    fn default_excludes_drop_secrets_when_asked() {
        let out = filter_env(env(), &json!({"ignore_default_excludes": false}));
        assert!(
            !out.contains_key("OPENAI_API_KEY")
                && !out.contains_key("MY_TOKEN")
                && out.contains_key("X")
        );
    }

    #[test]
    fn core_include_only_and_set() {
        let out = filter_env(
            env(),
            &json!({"inherit": "core", "include_only": ["p*"], "set": {"A": 1, "B": null}}),
        );
        assert_eq!(out.keys().collect::<Vec<_>>(), vec!["A", "PATH"]);
        assert_eq!(out["A"], "1");
    }

    #[test]
    fn fnmatch_handles_classes() {
        assert!(fnmatch("AB1", "A[A-C][0-9]"));
        assert!(!fnmatch("AD1", "A[A-C][0-9]"));
        assert!(fnmatch("X", "[!Y]"));
    }
}
