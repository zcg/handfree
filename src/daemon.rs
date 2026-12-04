//! The background process that keeps `--persistent` stdio MCP servers alive across calls.
//!
//! One daemon per server spec, behind a 0600 Unix socket whose name changes when the server's command, args, cwd or
//! env change. The daemon starts on the first call, answers one JSON line per connection (`ping`, `tools`, `call`,
//! `stop`), and ends once it has been idle for `DAEMON_IDLE_S`.

use crate::mcp::{expand, Client, McpError, McpSession, Result, TIMEOUT_S};
use crate::config::truthy;
use crate::pyjson::unicode;
use crate::home;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DAEMON_IDLE_S: f64 = 300.0;
const SOCKET_PATH_LIMIT: usize = 96;

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// Stable Unix socket path for a persistent stdio server.
pub fn socket_path(name: &str, spec: &Value) -> PathBuf {
    let env: BTreeMap<String, String> =
        spec["env"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), expand(v))).collect();
    let signature = json!({
        "args": if truthy(&spec["args"]) { spec["args"].clone() } else { json!([]) },
        "command": spec["command"], "cwd": spec["cwd"], "env": env,
    });
    let sig = format!("{:016x}", fnv1a(signature.to_string().as_bytes()))[..12].to_string();
    let root = home::home().join("mcp");
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&root);
    let short: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' })
        .take(20)
        .collect();
    let path = root.join(format!("{short}-{sig}.sock"));
    if path.as_os_str().len() > SOCKET_PATH_LIMIT {
        let uid = unsafe { libc::getuid() };
        return std::env::temp_dir().join(format!("tokencode-mcp-{uid}-{sig}.sock"));
    }
    path
}

fn sock_call(path: &Path, payload: &Value, timeout: Duration) -> Result<Value> {
    let unreachable = |e: std::io::Error| McpError(format!("could not reach the persistent MCP proxy ({e})"));
    let mut stream = UnixStream::connect(path).map_err(unreachable)?;
    stream.set_read_timeout(Some(timeout)).map_err(unreachable)?;
    stream.set_write_timeout(Some(timeout)).map_err(unreachable)?;
    stream.write_all(format!("{}\n", unicode(payload)).as_bytes()).map_err(unreachable)?;
    stream.shutdown(std::net::Shutdown::Write).map_err(unreachable)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(unreachable)?;
    let text = String::from_utf8_lossy(&raw);
    if text.trim().is_empty() {
        return Err(McpError("the persistent MCP proxy closed without answering".into()));
    }
    let data: Value = serde_json::from_str(text.trim())
        .map_err(|e| McpError(format!("the persistent MCP proxy answered something unreadable ({e})")))?;
    if truthy(&data["error"]) {
        return Err(McpError(crate::pyjson::py_str(&data["error"])));
    }
    Ok(data)
}

fn read_request(conn: &mut UnixStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    while !buf.ends_with(b"\n") {
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    buf
}

enum Outcome {
    Reply(Value),
    Stop,
}

fn answer(client: &mut Client, request: &Value) -> Result<Outcome> {
    Ok(Outcome::Reply(match request["op"].as_str() {
        Some("ping") => json!({"ok": true}),
        Some("tools") => json!({"tools": client.tools()?}),
        Some("call") => {
            let arguments = if request["arguments"].is_object() { request["arguments"].clone() } else { json!({}) };
            json!({"result": client.call(request["tool"].as_str().unwrap_or(""), &arguments)?})
        }
        Some("stop") => return Ok(Outcome::Stop),
        _ => json!({"error": format!("unknown op {}", crate::pyjson::py_str(&request["op"]))}),
    }))
}

/// Keep one stdio MCP server alive behind a 0600 Unix domain socket until idle for `idle`.
pub fn serve(name: &str, spec: &Value, idle: Duration) -> i32 {
    let path = socket_path(name, spec);
    let _ = std::fs::remove_file(&path);
    let old_umask = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(&path);
    unsafe { libc::umask(old_umask) };
    let Ok(listener) = bound else { return 1 };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);
    let mut spec = spec.clone();
    spec["persistent"] = json!(false);
    let status = match Client::open(&spec, Duration::from_secs_f64(TIMEOUT_S)) {
        Ok(mut client) => {
            serve_connections(&listener, &mut client, idle);
            0
        }
        Err(_) => 1,
    };
    let _ = std::fs::remove_file(&path);
    status
}

fn serve_connections(listener: &UnixListener, client: &mut Client, idle: Duration) {
    let mut last_active = Instant::now();
    while last_active.elapsed() < idle {
        let mut conn = match listener.accept() {
            Ok((conn, _)) => conn,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let _ = conn.set_nonblocking(false);
        let _ = conn.set_read_timeout(Some(Duration::from_secs_f64(TIMEOUT_S)));
        let text = String::from_utf8_lossy(&read_request(&mut conn)).into_owned();
        let reply = match serde_json::from_str::<Value>(if text.trim().is_empty() { "{}" } else { &text }) {
            Ok(request) => match answer(client, &request) {
                Ok(Outcome::Reply(reply)) => reply,
                Ok(Outcome::Stop) => {
                    let _ = conn.write_all(b"{\"ok\":true}\n");
                    return;
                }
                Err(e) => json!({"error": e.0}),
            },
            Err(e) => json!({"error": e.to_string()}),
        };
        let _ = conn.write_all(format!("{}\n", unicode(&reply)).as_bytes());
        last_active = Instant::now();
    }
}

/// Talks to a persistent stdio MCP daemon (starting it on demand); same interface as a fresh `Client`.
pub struct PersistentClient {
    socket: PathBuf,
    timeout: Duration,
}

impl PersistentClient {
    pub fn open(name: &str, spec: &Value, timeout: Duration) -> Result<PersistentClient> {
        let client = PersistentClient { socket: socket_path(name, spec), timeout };
        client.ensure_running(name)?;
        Ok(client)
    }

    fn answers_ping(&self) -> bool {
        sock_call(&self.socket, &json!({"op": "ping"}), Duration::from_secs(2)).is_ok()
    }

    fn ensure_running(&self, name: &str) -> Result<()> {
        if self.socket.exists() {
            if self.answers_ping() {
                return Ok(());
            }
            let _ = std::fs::remove_file(&self.socket);
        }
        let exe = std::env::current_exe().map_err(|e| McpError(format!("cannot find this program ({e})")))?;
        let mut daemon = Command::new(exe);
        daemon.args(["mcp", "_daemon", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        unsafe {
            daemon.pre_exec(|| {
                libc::setsid();
                Ok(())
            })
        };
        daemon.spawn().map_err(|e| McpError(format!("could not start the persistent server ({e})")))?;
        let deadline = Instant::now() + self.timeout.min(Duration::from_secs(15));
        while Instant::now() < deadline {
            if self.socket.exists() && self.answers_ping() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(McpError("the persistent server did not start in time".into()))
    }
}

impl McpSession for PersistentClient {
    fn tools(&mut self) -> Result<Vec<Value>> {
        let reply = sock_call(&self.socket, &json!({"op": "tools"}), self.timeout)?;
        Ok(reply["tools"].as_array().cloned().unwrap_or_default())
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        let reply = sock_call(&self.socket, &json!({"op": "call", "tool": tool, "arguments": arguments}), self.timeout)?;
        Ok(if reply["result"].is_object() { reply["result"].clone() } else { json!({}) })
    }
}
