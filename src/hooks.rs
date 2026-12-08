//! The person's lifecycle hooks, configured only in $FREEHAND_HOME/config.json (never from a repository):
//!
//!     {"hooks": {"pre_bash": [{"command": "~/.freehand/hooks/check.sh", "timeout_s": 10}],
//!                "post_bash": ["~/.freehand/hooks/log.sh"], "post_turn": ["~/.freehand/hooks/notify.sh"]}}
//!
//! Each hook gets a JSON event on stdin. A non-zero exit from `pre_bash` blocks the command and returns its stderr
//! (or stdout) to the model as the reason; the other hooks only observe and never fail a turn.

use crate::pyjson;
use crate::settings::load_settings;
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_S: f64 = 15.0;
const MAX_TIMEOUT_S: f64 = 120.0;

pub struct Hook {
    pub command: String,
    pub timeout_s: f64,
}

pub fn configured(event: &str) -> Vec<Hook> {
    let settings = load_settings();
    let entries = match settings.get("hooks").and_then(|h| h.get(event)) {
        Some(v @ (Value::String(_) | Value::Object(_))) => vec![v.clone()],
        Some(Value::Array(list)) => list.clone(),
        _ => return Vec::new(),
    };
    entries
        .iter()
        .filter_map(|item| match item {
            Value::String(s) if !s.trim().is_empty() => Some(Hook {
                command: s.trim().into(),
                timeout_s: DEFAULT_TIMEOUT_S,
            }),
            Value::Object(o) => {
                let command = o.get("command")?.as_str()?.trim();
                if command.is_empty() {
                    return None;
                }
                let timeout = match o.get("timeout_s") {
                    None => DEFAULT_TIMEOUT_S,
                    Some(v) => crate::config::number(v)
                        .map_or(DEFAULT_TIMEOUT_S, |t| t.clamp(1.0, MAX_TIMEOUT_S)),
                };
                Some(Hook {
                    command: command.into(),
                    timeout_s: timeout,
                })
            }
            _ => None,
        })
        .collect()
}

enum Outcome {
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
}

fn run(hook: &Hook, body: &[u8], cwd: Option<&Path>) -> std::io::Result<Outcome> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&hook.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body);
    }
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut o = Vec::new();
        let mut e = Vec::new();
        if let Some(s) = out.as_mut() {
            let _ = s.read_to_end(&mut o);
        }
        if let Some(s) = err.as_mut() {
            let _ = s.read_to_end(&mut e);
        }
        (o, e)
    });
    let deadline = Instant::now() + Duration::from_secs_f64(hook.timeout_s);
    loop {
        if let Some(status) = child.try_wait()? {
            let (stdout, stderr) = reader.join().unwrap_or_default();
            return Ok(Outcome::Exited {
                code: status.code().unwrap_or(-1),
                stdout,
                stderr,
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Outcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs every hook for `event`. When `blocking`, the first refusal is returned as the reason.
pub fn run_event(
    event: &str,
    payload: Map<String, Value>,
    cwd: Option<&Path>,
    blocking: bool,
) -> Option<String> {
    let hooks = configured(event);
    if hooks.is_empty() {
        return None;
    }
    let mut body = Map::new();
    body.insert("event".into(), json!(event));
    body.extend(payload);
    let body = (pyjson::unicode(&Value::Object(body)) + "\n").into_bytes();
    for hook in &hooks {
        match run(hook, &body, cwd) {
            Ok(Outcome::TimedOut) if blocking => {
                return Some(format!(
                    "hook timed out after {}s",
                    pyjson::float_repr(hook.timeout_s).trim_end_matches(".0")
                ));
            }
            Err(e) if blocking => return Some(format!("hook could not run ({e})")),
            Ok(Outcome::Exited {
                code,
                stdout,
                stderr,
            }) if blocking && code != 0 => {
                let raw = if stderr.is_empty() { stdout } else { stderr };
                let msg = String::from_utf8_lossy(&raw).trim().to_string();
                return Some(if msg.is_empty() {
                    format!("hook exited with status {code}")
                } else {
                    msg.chars().take(1000).collect()
                });
            }
            _ => {}
        }
    }
    None
}

/// The session's hooks for its bash commands, and the session-start event.
pub struct SessionHooks {
    pub session: String,
    pub cwd: std::path::PathBuf,
}

impl SessionHooks {
    pub fn attach(session_dir: &Path, cwd: &Path) -> SessionHooks {
        let hooks = SessionHooks {
            session: session_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            cwd: cwd.to_path_buf(),
        };
        run_event("on_session_start", hooks.payload(&[]), Some(cwd), false);
        hooks
    }

    fn payload(&self, extra: &[(&str, Value)]) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("session".into(), json!(self.session));
        m.insert("cwd".into(), json!(self.cwd.display().to_string()));
        for (k, v) in extra {
            m.insert(k.to_string(), v.clone());
        }
        m
    }

    pub fn pre_bash(&self, command: &str) -> Option<String> {
        run_event(
            "pre_bash",
            self.payload(&[("command", json!(command))]),
            Some(&self.cwd),
            true,
        )
    }

    pub fn post_bash(&self, command: &str, exit_code: i32, duration_s: f64) {
        let extra = [
            ("command", json!(command)),
            ("exit_code", json!(exit_code)),
            ("duration_s", json!(pyjson::round(duration_s, 3))),
        ];
        run_event("post_bash", self.payload(&extra), Some(&self.cwd), false);
    }
}
