//! How much of a plan is left, for the services that can say.
//!
//! One reader per service, keyed by the row ID of `Hub.credentials()`; a reader returns the same shape whatever is
//! behind it, so the page draws every service the same way and a new one is added here only:
//!
//! ```text
//! {"state": "ok", "plan": "plus", "source": "Codex CLI",
//!  "windows": [{"id": "primary", "minutes": 300, "used_percent": 4.0, "resets_at": 1796487151}]}
//! ```
//!
//! or a state that says why there is nothing: "missing" (the program that knows is not installed), "signed_out" or
//! "error", each with a `detail` the page can show. Nothing is estimated: a service without a reader has no row.
//!
//! ChatGPT: the sign-in's own token cannot read the plan's limits (api.openai.com reports none, checked 2026-12-05),
//! but the Codex CLI can, through its app server (`account/rateLimits/read`). So that is asked, when it is installed
//! and signed in; its numbers are those of the account Codex is signed in to.

use crate::auth::USAGE_URL;
use crate::home;
use crate::platform;
use crate::proc::{self, RunError};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const CODEX_TIMEOUT_S: u64 = 15;
pub const INSTALL_TIMEOUT_S: u64 = 300;
/// The page may be opened often; the service is asked at most this often.
pub const CACHE_S: f64 = 60.0;
pub const CODEX_INSTALL: &str = "npm install -g @openai/codex";
pub const CODEX_LOGIN: &str = "codex login";

/// The services a reader and an installer know about. Anything else has no row and nothing to install.
const SERVICES: [&str; 1] = ["chatgpt"];

static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The Codex CLI: on PATH, or where npm puts global programs, which a server started from the desktop (with the
/// short PATH of a graphical session) would not find by PATH alone.
pub fn find_codex() -> Option<PathBuf> {
    if let Some(found) = platform::which("codex") {
        return Some(found);
    }
    let mut places = vec![
        home::user_home().join(".local").join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    let node = platform::which("node");
    if let Some(node) = &node {
        // Python's os.path.realpath follows a link to the program itself; npm's shims are links in the same folder.
        places.insert(0, proc::realpath(node).parent().map(Path::to_path_buf)?);
    }
    places
        .into_iter()
        .map(|place| place.join("codex"))
        .find(|candidate| proc::can_execute(candidate))
}

pub fn find_npm() -> Option<PathBuf> {
    if let Some(found) = platform::which("npm") {
        return Some(found);
    }
    let node = platform::which("node")?;
    let beside = proc::realpath(&node).parent()?.join("npm");
    proc::can_execute(&beside).then_some(beside)
}

/// Installs the Codex CLI with npm, as the person asked with the page's button. The command is fixed: nothing the
/// page sends becomes part of it.
pub fn install_codex() -> Value {
    let Some(npm) = find_npm() else {
        return json!({"ok": false, "detail": "npm was not found. Install Node.js first, then try again."});
    };
    let mut command = Command::new(&npm);
    // `npm` is a shim script (a `.cmd` on Windows): the OS starts the interpreter it names, so it takes the
    // arguments as they are given, in order.
    command.args(["install", "-g", "@openai/codex"]);
    let done = match proc::output(command, Duration::from_secs(INSTALL_TIMEOUT_S)) {
        Ok(done) => done,
        Err(RunError::Timeout) => {
            return json!({"ok": false, "detail": "The installation did not finish in time."});
        }
        Err(RunError::Io(e)) => {
            return json!({"ok": false, "detail": proc::truncate_chars(&e.to_string(), 300)});
        }
    };
    let shown = proc::text(if done.stderr.is_empty() {
        &done.stdout
    } else {
        &done.stderr
    });
    let tail = proc::truncate_chars(&last_lines(shown.trim_end(), 6), 600);
    json!({"ok": done.ok() && find_codex().is_some(), "detail": tail})
}

/// `"\n".join(text.splitlines()[-n:])`: the last `n` lines, joined by one newline each.
fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let from = lines.len().saturating_sub(n);
    lines[from..].join("\n")
}

/// Runs an app server over standard input and output (a JSON object a line) and returns the reply to each call.
fn rpc(
    command: &[&str],
    calls: &[(&str, Option<Value>)],
    timeout: Duration,
) -> Result<Vec<Value>, String> {
    let mut runner = Command::new(command[0]);
    runner
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    platform::detach_process_group(&mut runner);
    let mut child = runner.spawn().map_err(|e| e.to_string())?;
    platform::contain(&child);
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    // A server that never answers must not hold the request: the deadline ends it from another thread, which is
    // what Python's threading.Timer(proc.kill) does.
    let deadline = Instant::now() + timeout;
    let killer = std::thread::spawn(move || {
        let mut child = child;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                platform::release_tree(&child);
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        platform::kill_tree(&child);
        let _ = child.wait();
        platform::release_tree(&child);
    });
    let mut reply = |want: i64| -> Result<Value, String> {
        let mut line = String::new();
        loop {
            line.clear();
            match stdout.read_line(&mut line) {
                Ok(0) => return Err("the app server closed before it answered".to_string()),
                Ok(_) => {}
                Err(e) => return Err(e.to_string()),
            }
            // Notifications arrive between replies, and a line that is not JSON is noise: both are skipped.
            if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&line)
                && data.get("id").and_then(Value::as_i64) == Some(want)
            {
                return Ok(Value::Object(data));
            }
        }
    };
    let result = (|| {
        let send = |stdin: &mut std::process::ChildStdin, obj: &Value| -> Result<(), String> {
            stdin
                .write_all(format!("{}\n", crate::pyjson::default(obj)).as_bytes())
                .map_err(|e| e.to_string())?;
            stdin.flush().map_err(|e| e.to_string())
        };
        send(
            &mut stdin,
            &json!({"id": 0, "method": "initialize", "params": {"clientInfo": {
                "name": "freehand", "title": "Freehand", "version": env!("CARGO_PKG_VERSION")}}}),
        )?;
        reply(0)?;
        send(&mut stdin, &json!({"method": "initialized"}))?;
        let mut out = Vec::new();
        for (n, (method, params)) in calls.iter().enumerate() {
            let mut call = Map::new();
            call.insert("id".into(), json!(n + 1));
            call.insert("method".into(), json!(method));
            if let Some(params) = params {
                call.insert("params".into(), params.clone());
            }
            send(&mut stdin, &Value::Object(call))?;
            out.push(reply(n as i64 + 1)?);
        }
        Ok(out)
    })();
    // Closing stdin lets the server end by itself; the thread above kills whatever is still running.
    drop(stdin);
    drop(stdout);
    let _ = killer.join();
    result
}

/// The `primary` and `secondary` windows of a Codex snapshot, as the page draws them.
fn codex_windows(snapshot: &Map<String, Value>) -> Vec<Value> {
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(w) = snapshot.get(key).filter(|w| w.is_object()) else {
            continue;
        };
        let Some(used) = w
            .get("usedPercent")
            .filter(|u| u.is_number())
            .and_then(Value::as_f64)
        else {
            continue;
        };
        let minutes = w
            .get("windowDurationMins")
            .filter(|m| m.is_number())
            .and_then(Value::as_f64)
            .filter(|m| *m > 0.0);
        let resets = w
            .get("resetsAt")
            .filter(|r| r.is_number())
            .and_then(Value::as_f64)
            .filter(|r| *r > 0.0);
        windows.push(json!({
            "id": key,
            "used_percent": used.clamp(0.0, 100.0),
            "minutes": minutes.map(|m| m as i64),
            "resets_at": resets,
        }));
    }
    windows
}

/// The ChatGPT plan's limits as the Codex CLI reports them.
pub fn chatgpt() -> Value {
    // "service" is the name ui.service_text gives a session on this plan: how the page pairs the two.
    let mut out = Map::new();
    out.insert("source".into(), json!("Codex CLI"));
    out.insert("manage".into(), json!(USAGE_URL));
    out.insert("service".into(), json!("ChatGPT plan"));
    let Some(codex) = find_codex() else {
        out.insert("state".into(), json!("missing"));
        out.insert("install".into(), json!(CODEX_INSTALL));
        out.insert("login".into(), json!(CODEX_LOGIN));
        out.insert("can_install".into(), json!(find_npm().is_some()));
        return Value::Object(out);
    };
    let program = codex.to_string_lossy().into_owned();
    // account/read first: it refreshes a token that has expired since Codex was last used.
    let calls = [
        ("account/read", Some(json!({"refreshToken": true}))),
        ("account/rateLimits/read", None),
    ];
    let limits = match rpc(
        &[&program, "app-server"],
        &calls,
        Duration::from_secs(CODEX_TIMEOUT_S),
    ) {
        Ok(mut replies) if replies.len() == 2 => replies.remove(1),
        Ok(_) => {
            out.insert("state".into(), json!("error"));
            out.insert(
                "detail".into(),
                json!("the app server closed before it answered"),
            );
            return Value::Object(out);
        }
        Err(e) => {
            out.insert("state".into(), json!("error"));
            out.insert("detail".into(), json!(proc::truncate_chars(&e, 200)));
            return Value::Object(out);
        }
    };
    if let Some(error) = limits.get("error") {
        // str(error.get("message") or ""): a string as it is, a number as Python's str() writes it, null or false
        // (or an error that is not an object at all) as nothing.
        let message = error
            .as_object()
            .and_then(|e| e.get("message"))
            .map(|m| match m {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"]
            .iter()
            .any(|word| message.to_lowercase().contains(word));
        out.insert(
            "state".into(),
            json!(if signed_out { "signed_out" } else { "error" }),
        );
        out.insert("login".into(), json!(CODEX_LOGIN));
        let first = message
            .split('\n')
            .next()
            .unwrap_or("")
            .trim_end_matches('\r');
        out.insert("detail".into(), json!(proc::truncate_chars(first, 200)));
        return Value::Object(out);
    }
    let result = limits
        .get("result")
        .filter(|r| r.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let by_id = result
        .get("rateLimitsByLimitId")
        .filter(|r| r.is_object())
        .and_then(|r| r.get("codex"))
        .filter(|c| c.is_object())
        .cloned();
    let snapshot = by_id
        .or_else(|| result.get("rateLimits").filter(|r| r.is_object()).cloned())
        .unwrap_or_else(|| json!({}));
    let windows = snapshot.as_object().map(codex_windows).unwrap_or_default();
    if windows.is_empty() {
        out.insert("state".into(), json!("error"));
        out.insert(
            "detail".into(),
            json!("Codex returned no limits for this account."),
        );
        return Value::Object(out);
    }
    let plan = snapshot.get("planType").map(|p| match p {
        Value::String(s) => s.clone(),
        other if other.is_null() || matches!(other, Value::Bool(false)) => String::new(),
        other => crate::pyjson::default(other),
    });
    out.insert("state".into(), json!("ok"));
    out.insert("plan".into(), json!(plan.unwrap_or_default()));
    out.insert("windows".into(), Value::Array(windows));
    Value::Object(out)
}

/// Installs the program that reports `service`'s limits, then forgets what was read before it was there.
pub fn install(service: &str) -> Value {
    if !SERVICES.contains(&service) {
        return json!({"ok": false, "detail": "Nothing to install for this service."});
    }
    let result = install_codex();
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(service);
    result
}

/// The limits of one service, or `null` when nothing can report them. Cached for a minute unless `fresh`.
pub fn read(service: &str, fresh: bool) -> Value {
    if !SERVICES.contains(&service) {
        return Value::Null;
    }
    let now = Instant::now();
    if !fresh
        && let Some((at, value)) = cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(service)
        && now.duration_since(*at).as_secs_f64() < CACHE_S
    {
        return value.clone();
    }
    let mut value = chatgpt();
    if let Some(map) = value.as_object_mut() {
        map.insert("checked".into(), json!(home::now()));
    }
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(service.to_string(), (now, value.clone()));
    value
}
