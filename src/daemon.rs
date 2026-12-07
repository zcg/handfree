//! The background process that keeps `--persistent` stdio MCP servers alive across calls.
//!
//! One daemon per server spec, behind a socket private to its owner (a 0600 Unix socket, a named pipe on Windows)
//! whose name changes when the server's command, args, cwd or env change. The daemon starts on the first call,
//! answers one JSON line per connection (`ping`, `tools`, `call`, `stop`), and ends once it has been idle for
//! `DAEMON_IDLE_S`.

use crate::mcp::{expand, Client, McpError, McpSession, Result, TIMEOUT_S};
use crate::config::truthy;
use crate::platform::{self, SocketAddr};
use crate::pyjson::unicode;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DAEMON_IDLE_S: f64 = 300.0;

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// Stable address of a persistent stdio server's daemon.
pub fn socket_path(name: &str, spec: &Value) -> SocketAddr {
    let env: BTreeMap<String, String> =
        spec["env"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), expand(v))).collect();
    let signature = json!({
        "args": if truthy(&spec["args"]) { spec["args"].clone() } else { json!([]) },
        "command": spec["command"], "cwd": spec["cwd"], "env": env,
    });
    let sig = format!("{:016x}", fnv1a(signature.to_string().as_bytes()))[..12].to_string();
    let short: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' })
        .take(20)
        .collect();
    platform::daemon_addr(&short, &sig)
}

fn sock_call(addr: &SocketAddr, payload: &Value, timeout: Duration) -> Result<Value> {
    let unreachable = |e: std::io::Error| McpError(format!("could not reach the persistent MCP proxy ({e})"));
    let mut stream = platform::connect(addr, timeout).map_err(unreachable)?;
    stream.set_timeout(timeout);
    stream.write_all(format!("{}\n", unicode(payload)).as_bytes());
    let raw = stream.read_request();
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

/// Keep one stdio MCP server alive behind a socket private to its owner until idle for `idle`.
pub fn serve(name: &str, spec: &Value, idle: Duration) -> i32 {
    let addr = socket_path(name, spec);
    addr.remove();
    let Some(mut listener) = platform::Listener::bind(&addr) else { return 1 };
    let mut spec = spec.clone();
    spec["persistent"] = json!(false);
    let status = match Client::open(&spec, Duration::from_secs_f64(TIMEOUT_S)) {
        Ok(mut client) => {
            serve_connections(&mut listener, &mut client, idle);
            0
        }
        Err(_) => 1,
    };
    addr.remove();
    status
}

fn serve_connections(listener: &mut platform::Listener, client: &mut Client, idle: Duration) {
    let mut last_active = Instant::now();
    while last_active.elapsed() < idle {
        // The listener is non-blocking on both platforms: a poll that finds nobody returns at once.
        let Some(mut conn) = listener.accept(Duration::from_millis(20)) else { continue };
        conn.set_timeout(Duration::from_secs_f64(TIMEOUT_S));
        let text = String::from_utf8_lossy(&conn.read_request()).into_owned();
        let reply = match serde_json::from_str::<Value>(if text.trim().is_empty() { "{}" } else { &text }) {
            Ok(request) => match answer(client, &request) {
                Ok(Outcome::Reply(reply)) => reply,
                Ok(Outcome::Stop) => {
                    conn.write_all(b"{\"ok\":true}\n");
                    return;
                }
                Err(e) => json!({"error": e.0}),
            },
            Err(e) => json!({"error": e.to_string()}),
        };
        conn.write_all(format!("{}\n", unicode(&reply)).as_bytes());
        last_active = Instant::now();
    }
}

/// Talks to a persistent stdio MCP daemon (starting it on demand); same interface as a fresh `Client`.
pub struct PersistentClient {
    addr: SocketAddr,
    timeout: Duration,
}

impl PersistentClient {
    pub fn open(name: &str, spec: &Value, timeout: Duration) -> Result<PersistentClient> {
        let client = PersistentClient { addr: socket_path(name, spec), timeout };
        client.ensure_running(name)?;
        Ok(client)
    }

    fn answers_ping(&self) -> bool {
        sock_call(&self.addr, &json!({"op": "ping"}), Duration::from_secs(2)).is_ok()
    }

    /// Whether a daemon is already listening: a ping, and nothing else.
    ///
    /// Probing with `exists()` first looks cheaper, but a Windows named pipe has no file to stat, so `exists` has
    /// to open it, and that open connects to the daemon's only waiting instance and hands it straight back. The
    /// daemon then answers an empty request (`{"error": ...}` for `{}`), so the ping that follows is what decides,
    /// and the address must not be probed twice per attempt.
    fn running(&self) -> bool {
        self.answers_ping()
    }

    fn ensure_running(&self, name: &str) -> Result<()> {
        if self.running() {
            return Ok(());
        }
        // A socket left by a daemon that died is taken over: the new daemon binds the same address.
        self.addr.remove();
        let exe = std::env::current_exe().map_err(|e| McpError(format!("cannot find this program ({e})")))?;
        let mut daemon = Command::new(exe);
        daemon.args(["mcp", "_daemon", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // Detached, and without this process's own pipes: the daemon outlives the call, and a caller reading its
        // output would wait for the end of a pipe the daemon is still holding open.
        platform::spawn_detached(&mut daemon)
            .map_err(|e| McpError(format!("could not start the persistent server ({e})")))?;
        let deadline = Instant::now() + self.timeout.min(Duration::from_secs(15));
        while Instant::now() < deadline {
            if self.running() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(McpError("the persistent server did not start in time".into()))
    }
}

impl McpSession for PersistentClient {
    fn tools(&mut self) -> Result<Vec<Value>> {
        let reply = sock_call(&self.addr, &json!({"op": "tools"}), self.timeout)?;
        Ok(reply["tools"].as_array().cloned().unwrap_or_default())
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        let reply = sock_call(&self.addr, &json!({"op": "call", "tool": tool, "arguments": arguments}), self.timeout)?;
        Ok(if reply["result"].is_object() { reply["result"].clone() } else { json!({}) })
    }
}
