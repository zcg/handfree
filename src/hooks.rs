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
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_S: f64 = 15.0;
const MAX_TIMEOUT_S: f64 = 120.0;
/// After a hook exits, how long its output readers may take to finish. A hook that leaves a background process
/// holding its pipes is not waited for indefinitely.
const PIPE_GRACE: Duration = Duration::from_secs(1);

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
    let shell = crate::platform::shell(None)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e))?;
    // Hooks are commands, not interactive sessions. A login shell would read the person's profile and change the
    // environment (and sometimes print to stdout); keep the POSIX `-c` semantics the hooks had before Windows.
    let mut args = shell.args.clone();
    if crate::platform::shell_family(None) == crate::platform::Family::Posix {
        args = vec!["-c".into()];
    }
    let mut cmd = Command::new(&shell.program);
    cmd.args(&args)
        .arg(&hook.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    crate::platform::detach_process_group(&mut cmd);
    let mut child = cmd.spawn()?;
    crate::platform::contain(&child);
    if let Some(mut stdin) = child.stdin.take() {
        let body = body.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&body);
        });
    }
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    if let Some(mut out) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            let _ = out_tx.send(buf);
        });
    } else {
        let _ = out_tx.send(Vec::new());
    }
    if let Some(mut err) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            let _ = err_tx.send(buf);
        });
    } else {
        let _ = err_tx.send(Vec::new());
    }
    let deadline = Instant::now() + Duration::from_secs_f64(hook.timeout_s);
    let grace = PIPE_GRACE;
    let finish = |exited: Option<i32>| -> Outcome {
        let stdout = out_rx.recv_timeout(grace).unwrap_or_default();
        let stderr = err_rx.recv_timeout(grace).unwrap_or_default();
        match exited {
            Some(code) => Outcome::Exited {
                code,
                stdout,
                stderr,
            },
            None => Outcome::TimedOut,
        }
    };
    loop {
        if let Some(status) = child.try_wait()? {
            crate::platform::release_tree(&child);
            return Ok(finish(Some(status.code().unwrap_or(-1))));
        }
        if Instant::now() >= deadline {
            crate::platform::kill_tree(&child);
            let _ = child.wait();
            return Ok(finish(None));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_home::scratch_home;

    #[test]
    fn a_blocking_hook_runs_and_reports_its_exit_status() {
        let scratch = scratch_home("hook-exit");
        let config = json!({"hooks": {"pre_bash": [{"command": "exit 7"}]}});
        std::fs::write(scratch.dir.join("home/config.json"), config.to_string()).unwrap();
        let result = run_event("pre_bash", Map::new(), None, true);
        assert_eq!(result.as_deref(), Some("hook exited with status 7"));
    }
}
