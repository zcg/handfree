//! Private, lifetime-bound MCP connections supplied by an ACP client.
//!
//! Only names and a socket address are persisted. Connection details travel over private pipes, never argv or config.
//! A separate process group per server lets cancellation stop HTTP requests as well as stdio server descendants.
//!
//! What a session reaches is decided here, not by `mcp.rs`: `servers` adds the client's servers (as specs that only
//! name the broker's address) and tombstones the names the client has since dropped, so a removed server never
//! silently becomes a global one on a later load.

use crate::config::{number, truthy};
use crate::home;
use crate::mcp::{self, McpError, McpSession, Result};
use crate::platform::{self, SocketAddr};
use crate::pyjson;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A lock that survives a panicked holder: one panic must not turn every later request into a panic of its own.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub const MARKER: &str = ".state/acp-mcp.json";
/// How many requests a broker answers at once; more are refused so a flood cannot exhaust the session.
const CAPACITY: usize = 32;
/// The private worker is this program, started as `handfree acp-mcp-worker`.
pub const WORKER: &str = "acp-mcp-worker";

fn invalid<T>(message: impl Into<String>) -> std::result::Result<T, String> {
    Err(message.into())
}

/// `[A-Za-z0-9][A-Za-z0-9_.-]{0,127}`
pub fn name_is_valid(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && name.chars().count() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// A header name as HTTP defines it: `[!#$%&'*+.^_`|~0-9A-Za-z-]+`
fn header_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'-'
                )
        })
}

/// What `urlsplit` says about a URL, as the checks `validate` makes. `None` when the URL is one `urlsplit` (or
/// reading a port from it) refuses.
struct UrlParts {
    scheme: String,
    /// `""` when there is none.
    hostname: String,
    username: Option<String>,
    password: Option<String>,
    /// `None` when there is no port; `Some(0)` when it is `:0`.
    port: Option<u32>,
    fragment: String,
}

fn urlsplit(url: &str) -> Option<UrlParts> {
    let (scheme, rest) = url.split_once(':')?;
    if scheme.is_empty() || !scheme.bytes().next()?.is_ascii_alphabetic() {
        return None;
    }
    if !scheme
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    // Without `//` there is no authority, which leaves no host to speak of.
    let rest = rest.strip_prefix("//")?;
    let (authority, after) = match rest.find(['/', '?', '#']) {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, ""),
    };
    let fragment = after
        .split_once('#')
        .map(|(_, f)| f.to_string())
        .unwrap_or_default();
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    let (username, password) = match userinfo {
        None => (None, None),
        Some(user) => match user.split_once(':') {
            Some((u, p)) => (Some(u.to_string()), Some(p.to_string())),
            None => (Some(user.to_string()), None),
        },
    };
    let port_of = |text: &str| -> Option<u32> {
        let port: u32 = text.parse().ok()?;
        (port <= 65535).then_some(port)
    };
    let (hostname, port) = if let Some(end) = hostport.strip_prefix('[') {
        let (host, tail) = end.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(p) => Some(port_of(p)?),
            None if tail.is_empty() => None,
            None => return None,
        };
        (format!("[{host}]"), port)
    } else {
        match hostport.rsplit_once(':') {
            // An unbracketed IPv6 literal is refused, as urlsplit refuses it.
            Some((host, p)) if !host.contains(':') => (host.to_string(), Some(port_of(p)?)),
            Some(_) => return None,
            None => (hostport.to_string(), None),
        }
    };
    Some(UrlParts {
        scheme: scheme.to_ascii_lowercase(),
        hostname,
        username,
        password,
        port,
        fragment,
    })
}

/// The client-supplied servers, checked: names unique and not shadowing a global server, values taken literally.
pub fn validate(raw: &Value, cwd: &Path) -> std::result::Result<Map<String, Value>, String> {
    let Some(items) = raw.as_array() else {
        return invalid("mcpServers must be a list of at most 64 servers.");
    };
    if items.len() > 64 {
        return invalid("mcpServers must be a list of at most 64 servers.");
    }
    let mut out = Map::new();
    let global: Vec<String> = mcp::servers(&crate::settings::load_settings())
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for item in items {
        let Some(item) = item.as_object() else {
            return invalid("Each MCP server must be an object.");
        };
        let name = match item.get("name") {
            Some(Value::String(name)) if name_is_valid(name) => name.clone(),
            _ => return invalid("MCP names must use letters, digits, underscore, dot or hyphen."),
        };
        if out.contains_key(&name) || global.contains(&name) {
            return invalid("MCP server names must be unique and must not shadow global servers.");
        }
        // An absent `type` is stdio, as an ACP client sends it; a type that is neither is refused below.
        let kind = match item.get("type") {
            None => "stdio",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => "",
        };
        let field = if kind == "http" { "headers" } else { "env" };
        let Some(pairs) = item.get(field).and_then(Value::as_array) else {
            return invalid("MCP env/headers must be lists of name/value pairs.");
        };
        let mut values = Map::new();
        for pair in pairs {
            if !pair.is_object() {
                return invalid("Invalid MCP env/header pair.");
            }
            let (Some(Value::String(key)), Some(Value::String(value))) =
                (pair.get("name"), pair.get("value"))
            else {
                return invalid("Invalid MCP env/header pair.");
            };
            if key.is_empty()
                || values.contains_key(key)
                || key.contains('\0')
                || value.contains('\0')
            {
                return invalid("Invalid MCP env/header pair.");
            }
            if kind == "http" && (!header_name_is_valid(key) || value.contains(['\r', '\n'])) {
                return invalid("Invalid MCP HTTP header.");
            }
            values.insert(key.clone(), json!(value));
        }
        let mut spec = Map::new();
        if kind == "http" {
            let Some(Value::String(url)) = item.get("url") else {
                return invalid("MCP HTTP servers require a URL.");
            };
            let valid = urlsplit(url).is_some_and(|p| {
                (p.scheme == "http" || p.scheme == "https")
                    && !p.hostname.is_empty()
                    && p.fragment.is_empty()
                    && p.username.is_none()
                    && p.password.is_none()
                    && p.port != Some(0)
            });
            if !valid {
                return invalid("MCP URLs must use HTTP(S), without userinfo or fragments.");
            }
            spec.insert("url".into(), json!(url));
            spec.insert("headers".into(), Value::Object(values));
        } else if kind == "stdio" {
            let command_ok = matches!(item.get("command"), Some(Value::String(c)) if !c.is_empty() && !c.contains('\0'));
            let args_ok = item.get("args").and_then(Value::as_array).is_some_and(|a| {
                a.iter()
                    .all(|x| matches!(x, Value::String(s) if !s.contains('\0')))
            });
            if !command_ok || !args_ok || values.keys().any(|k| k.contains('=')) {
                return invalid("MCP stdio servers require command, args and env.");
            }
            spec.insert("command".into(), item["command"].clone());
            spec.insert("args".into(), item["args"].clone());
            spec.insert("env".into(), Value::Object(values));
            spec.insert("cwd".into(), json!(cwd.display().to_string()));
        } else {
            return invalid("Only MCP stdio and Streamable HTTP are supported, not legacy SSE.");
        }
        spec.insert("_literal".into(), json!(true));
        out.insert(name, Value::Object(spec));
    }
    Ok(out)
}

/// session.json as an object; `{}` when there is no file. `Err` when the file is there and is not an object.
pub fn metadata(directory: &Path) -> std::result::Result<Map<String, Value>, ()> {
    match std::fs::read(directory.join("session.json")) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(data)) => Ok(data),
            _ => Err(()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(_) => Err(()),
    }
}

/// What the session's ACP client bound to it: the broker's address, the live names and the tombstones.
pub struct Binding {
    pub socket: String,
    pub names: Vec<String>,
    pub removed: Vec<String>,
}

/// Reads the binding. `None` when this session never had one; an error when it had one and the record is gone or
/// unreadable. With `reconnect` a missing marker is a fresh binding, because a new broker is about to take over.
pub fn binding(directory: &Path, reconnect: bool) -> Result<Option<Binding>> {
    let unreadable =
        || McpError("The session MCP binding is unreadable; reconnect the ACP client.".into());
    let info = metadata(directory).map_err(|_| unreadable())?;
    let historic: Vec<Value> = match info.get("acp_mcp_names") {
        None => Vec::new(),
        Some(Value::Array(list)) => list.clone(),
        Some(_) => return Err(unreadable()),
    };
    let data = match std::fs::read(directory.join(MARKER)) {
        Ok(raw) => serde_json::from_slice::<Value>(&raw).map_err(|_| unreadable())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !info.contains_key("acp_mcp_names") {
                return Ok(None);
            }
            if !reconnect {
                return Err(unreadable());
            }
            json!({"names": [], "removed": historic, "socket": ""})
        }
        Err(_) => return Err(unreadable()),
    };
    let Some(obj) = data.as_object() else {
        return Err(unreadable());
    };
    let (Some(Value::Array(names)), Some(Value::String(socket))) =
        (obj.get("names"), obj.get("socket"))
    else {
        return Err(unreadable());
    };
    let removed = match obj.get("removed") {
        None => Vec::new(),
        Some(Value::Array(list)) => list.clone(),
        Some(_) => return Err(unreadable()),
    };
    let mut all: Vec<String> = Vec::new();
    for name in names.iter().chain(removed.iter()).chain(historic.iter()) {
        match name.as_str() {
            Some(n) if name_is_valid(n) => all.push(n.to_string()),
            _ => return Err(unreadable()),
        }
    }
    let live: Vec<String> = names
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let mut gone: Vec<String> = all.into_iter().filter(|n| !live.contains(n)).collect();
    gone.sort();
    gone.dedup();
    Ok(Some(Binding {
        socket: socket.clone(),
        names: live,
        removed: gone,
    }))
}

/// The servers a session in `directory` can reach: the global ones, plus what the ACP client supplies through its
/// broker (and a tombstone for every name it has dropped).
pub fn servers(settings: &Map<String, Value>, directory: &Path) -> Result<Vec<(String, Value)>> {
    let mut known: Map<String, Value> = mcp::servers(settings).into_iter().collect();
    if let Some(bound) = binding(directory, false)? {
        for name in bound.names.iter().chain(bound.removed.iter()) {
            known.insert(
                name.clone(),
                json!({"_acp_socket": bound.socket, "_acp_removed": !bound.names.contains(name)}),
            );
        }
    }
    Ok(known.into_iter().collect())
}

/// The address a broker listens on, from what the marker persisted.
fn socket_addr(socket: &str) -> SocketAddr {
    #[cfg(unix)]
    {
        SocketAddr::Unix(std::path::PathBuf::from(socket))
    }
    #[cfg(windows)]
    {
        SocketAddr::Pipe(socket.to_string())
    }
}

fn addr_text(addr: &SocketAddr) -> String {
    match addr {
        #[cfg(unix)]
        SocketAddr::Unix(path) => path.display().to_string(),
        #[cfg(windows)]
        SocketAddr::Pipe(name) => name.clone(),
    }
}

/// One request to a session's broker, answered with its `result`.
fn sock_call(socket: &str, payload: &Value, timeout: Duration) -> Result<Value> {
    let disconnected =
        || McpError("Session MCP request failed or disconnected; reconnect the ACP client.".into());
    let mut stream =
        platform::connect(&socket_addr(socket), timeout).map_err(|_| disconnected())?;
    stream.set_timeout(timeout);
    stream.write_all(format!("{}\n", pyjson::unicode(payload)).as_bytes());
    let raw = stream.read_request();
    let text = String::from_utf8_lossy(&raw);
    let text = text.trim();
    if text.is_empty() {
        return Err(disconnected());
    }
    let data: Value = serde_json::from_str(text).map_err(|_| disconnected())?;
    if data.get("error").is_some_and(truthy) {
        return Err(disconnected());
    }
    match data.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err(disconnected()),
    }
}

/// A client-supplied server as the model reaches it from bash: every call goes to the session's broker, which owns
/// the connection and the credentials.
pub struct Remote {
    name: String,
    spec: Value,
    timeout: f64,
}

impl Remote {
    pub fn new(name: &str, spec: &Value, timeout: f64) -> Remote {
        Remote {
            name: name.to_string(),
            spec: spec.clone(),
            timeout,
        }
    }

    fn request(&self, method: &str, params: &[(&str, Value)]) -> Result<Value> {
        if truthy(&self.spec["_acp_removed"]) {
            return Err(McpError(
                "This MCP server is no longer supplied by the ACP client.".into(),
            ));
        }
        let mut payload = Map::new();
        payload.insert("name".into(), json!(self.name));
        payload.insert("method".into(), json!(method));
        payload.insert("timeout".into(), json!(self.timeout));
        for (k, v) in params {
            payload.insert((*k).to_string(), v.clone());
        }
        sock_call(
            self.spec["_acp_socket"].as_str().unwrap_or_default(),
            &Value::Object(payload),
            mcp::seconds(self.timeout + 2.0),
        )
    }
}

impl McpSession for Remote {
    fn tools(&mut self) -> Result<Vec<Value>> {
        Ok(self
            .request("tools", &[])?
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        self.request(
            "call",
            &[("tool", json!(tool)), ("arguments", arguments.clone())],
        )
    }
}

/// The client for a spec that came out of `servers`: a session server, or what `mcp` opens otherwise.
pub fn open_client(name: &str, spec: &Value, timeout: Duration) -> Result<Box<dyn McpSession>> {
    if spec.get("_acp_socket").is_some() {
        return Ok(Box::new(Remote::new(name, spec, timeout.as_secs_f64())));
    }
    mcp::open_client(name, spec, timeout)
}

// ---- the broker --------------------------------------------------------------------------------------------- //

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Shared with the request in flight, so cancelling can take the worker away while that request waits.
    replies: Arc<Mutex<Receiver<Option<Vec<u8>>>>>,
}

/// One server's worker process: started for the first request, kept for the next, killed on cancel or failure.
struct Slot {
    name: String,
    spec: Value,
    /// Held for the length of one request; a second request while one is in flight is refused.
    busy: AtomicBool,
    active: AtomicBool,
    inner: Mutex<Option<Worker>>,
}

impl Slot {
    fn new(name: &str, spec: &Value) -> Slot {
        Slot {
            name: name.to_string(),
            spec: spec.clone(),
            busy: AtomicBool::new(false),
            active: AtomicBool::new(false),
            inner: Mutex::new(None),
        }
    }

    /// Stops the worker and everything it started: killing the whole group also closes any browser/MCP descendants.
    fn stop(&self) {
        let worker = lock(&self.inner).take();
        if let Some(mut worker) = worker {
            platform::kill_tree(&worker.child);
            let _ = worker.child.wait();
            worker.stdin.take();
        }
    }

    fn request(&self, msg: &Value, allowed: &dyn Fn() -> bool) -> Result<Value> {
        // Do not execute queued tool calls after their CLI process has timed out or its turn was cancelled.
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(McpError("This session MCP server is busy.".into()));
        }
        let outcome = self.request_inner(msg, allowed);
        if outcome.is_err() {
            self.stop();
        }
        self.active.store(false, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);
        outcome
    }

    fn request_inner(&self, msg: &Value, allowed: &dyn Fn() -> bool) -> Result<Value> {
        let failed = || McpError("Session MCP request failed.".into());
        let timeout = match msg.get("timeout") {
            None => 120.0,
            Some(value) => number(value).ok_or_else(failed)?,
        };
        let replies = {
            let mut guard = lock(&self.inner);
            if !allowed() {
                return Err(McpError("Session MCP request cancelled.".into()));
            }
            self.active.store(true, Ordering::SeqCst);
            if guard.is_none() {
                *guard = Some(start_worker(&self.name, &self.spec)?);
            }
            let worker = guard.as_mut().expect("a worker was just started");
            let stdin = worker.stdin.as_mut().ok_or_else(failed)?;
            let line = format!("{}\n", pyjson::unicode(msg));
            use std::io::Write;
            if stdin
                .write_all(line.as_bytes())
                .and_then(|_| stdin.flush())
                .is_err()
            {
                return Err(failed());
            }
            worker.replies.clone()
        };
        // The worker is not held while the answer is waited for: cancel() takes it and kills the process.
        let raw =
            match lock(&replies).recv_timeout(Duration::from_secs_f64(timeout.clamp(0.1, 120.0))) {
                Ok(Some(raw)) => raw,
                Ok(None) | Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(failed());
                }
            };
        let result: Value = serde_json::from_slice(&raw).map_err(|_| failed())?;
        if result.get("error").is_some() {
            return Err(failed());
        }
        Ok(result.get("result").cloned().unwrap_or(Value::Null))
    }
}

fn start_worker(name: &str, spec: &Value) -> Result<Worker> {
    let failed = || McpError("Session MCP request failed.".into());
    let exe = std::env::current_exe().map_err(|_| failed())?;
    let mut command = Command::new(exe);
    command
        .arg(WORKER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    platform::detach_process_group(&mut command);
    let mut child = command.spawn().map_err(|_| failed())?;
    platform::contain(&child);
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or_else(failed)?;
    let (sender, replies) = mpsc::channel::<Option<Vec<u8>>>();
    std::thread::spawn(move || read_lines(stdout, sender));
    let mut worker = Worker {
        child,
        stdin,
        replies: Arc::new(Mutex::new(replies)),
    };
    let line = format!(
        "{}\n",
        pyjson::unicode(&json!({"name": name, "spec": spec}))
    );
    use std::io::Write;
    let wrote = worker.stdin.as_mut().is_some_and(|stdin| {
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .is_ok()
    });
    if !wrote {
        return Err(failed());
    }
    Ok(worker)
}

/// One JSON message per line from a worker; `None` when it stops.
fn read_lines(stdout: std::process::ChildStdout, sender: Sender<Option<Vec<u8>>>) {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(stdout);
    loop {
        let mut raw = Vec::new();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if sender.send(Some(raw)).is_err() {
                    return;
                }
            }
        }
    }
    let _ = sender.send(None);
}

/// The session's MCP broker: the lease on the session, the private address the model reaches it through, and one
/// worker per server.
pub struct Broker {
    lease: Option<home::FileLock>,
    addr: Option<SocketAddr>,
    slots: Vec<Arc<Slot>>,
    closed: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    capacity: Arc<Mutex<usize>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// What the marker records: the address `handfree mcp` connects back to.
    pub path: String,
}

impl Broker {
    /// Takes the session's ACP lease and starts serving. Fails when another ACP client already holds the lease.
    pub fn new(
        directory: &Path,
        specs: &Map<String, Value>,
    ) -> std::result::Result<Broker, String> {
        let state = directory.join(".state");
        std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        let lease = match home::FileLock::acquire(&state.join("acp.lock"), false) {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                return Err("This session is already connected to another ACP client.".into());
            }
            Err(e) => {
                return Err(format!(
                    "This session is already connected to another ACP client ({e})."
                ));
            }
        };
        let mut broker = Broker {
            lease: Some(lease),
            addr: None,
            slots: specs
                .iter()
                .map(|(name, spec)| Arc::new(Slot::new(name, spec)))
                .collect(),
            closed: Arc::new(AtomicBool::new(false)),
            epoch: Arc::new(AtomicU64::new(0)),
            capacity: Arc::new(Mutex::new(CAPACITY)),
            thread: None,
            path: String::new(),
        };
        match broker.serve(directory, specs) {
            Ok(()) => Ok(broker),
            Err(problem) => {
                // A failed setup leaves nothing behind: the address goes, and with the lease gone another client
                // can connect.
                broker.close();
                Err(problem)
            }
        }
    }

    fn serve(
        &mut self,
        directory: &Path,
        specs: &Map<String, Value>,
    ) -> std::result::Result<(), String> {
        let old = binding(directory, true)
            .map_err(|e| e.0)?
            .unwrap_or(Binding {
                socket: String::new(),
                names: Vec::new(),
                removed: Vec::new(),
            });
        // Private to the user who started it, and named for this session and this connection only.
        let sid: String = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .take(20)
            .collect();
        let addr = platform::daemon_addr(&format!("acp-{sid}"), &home::random_hex(6));
        addr.remove();
        let listener = platform::Listener::bind(&addr)
            .ok_or_else(|| "The session MCP socket could not be created.".to_string())?;
        self.addr = Some(addr.clone());
        self.path = addr_text(&addr);
        let mut removed: Vec<String> = old
            .names
            .iter()
            .chain(old.removed.iter())
            .filter(|n| !specs.contains_key(*n))
            .cloned()
            .collect();
        removed.sort();
        removed.dedup();
        // Keep names outside transient state too: losing the socket marker must not enable global fallback.
        let mut info =
            metadata(directory).map_err(|_| "session.json is not a JSON object.".to_string())?;
        let mut all: Vec<String> = removed.iter().chain(specs.keys()).cloned().collect();
        all.sort();
        all.dedup();
        info.insert("acp_mcp_names".into(), json!(all));
        home::atomic_write_json(&directory.join("session.json"), &Value::Object(info))
            .map_err(|e| e.to_string())?;
        home::atomic_write_json(
            &directory.join(MARKER),
            &json!({"socket": self.path, "names": specs.keys().collect::<Vec<_>>(), "removed": removed}),
        )
        .map_err(|e| e.to_string())?;
        let shared = Shared {
            closed: self.closed.clone(),
            epoch: self.epoch.clone(),
            capacity: self.capacity.clone(),
            slots: self.slots.clone(),
        };
        let listener = SendListener(listener);
        self.thread = Some(
            std::thread::Builder::new()
                .name("handfree-acp-mcp".into())
                .spawn(move || serve_loop(listener, shared))
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    /// Stops what the running turn started: queued requests are refused, and a request in flight is cut short.
    pub fn cancel(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        for slot in &self.slots {
            if slot.active.load(Ordering::SeqCst) {
                slot.stop();
            }
        }
    }

    pub fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        for slot in &self.slots {
            slot.stop();
        }
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if let Some(addr) = self.addr.take() {
            addr.remove();
        }
        self.lease = None;
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.close();
    }
}

/// The platform's listener and stream are OS handles, which the standard library does not mark `Send` on Windows.
/// A handle is a plain value any thread may use as long as only one thread uses it at a time, which is what moving
/// it into the thread that owns it gives: neither is ever shared, and both are only reached through `&mut`.
struct SendListener(platform::Listener);
unsafe impl Send for SendListener {}

struct SendStream(platform::Stream);
unsafe impl Send for SendStream {}

/// What the serving thread shares with the request handlers.
struct Shared {
    closed: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    capacity: Arc<Mutex<usize>>,
    slots: Vec<Arc<Slot>>,
}

fn serve_loop(mut listener: SendListener, shared: Shared) {
    while !shared.closed.load(Ordering::SeqCst) {
        let Some(conn) = listener.0.accept(Duration::from_millis(100)) else {
            continue;
        };
        {
            let mut free = lock(&shared.capacity);
            if *free == 0 {
                continue;
            }
            *free -= 1;
        }
        let epoch = shared.epoch.load(Ordering::SeqCst);
        let slots = shared.slots.clone();
        let closed = shared.closed.clone();
        let current = shared.epoch.clone();
        let capacity = shared.capacity.clone();
        let conn = SendStream(conn);
        let _ = std::thread::Builder::new().spawn(move || {
            handle(conn, &slots, &closed, &current, epoch);
            *lock(&capacity) += 1;
        });
    }
}

fn handle(
    mut conn: SendStream,
    slots: &[Arc<Slot>],
    closed: &AtomicBool,
    current: &AtomicU64,
    epoch: u64,
) {
    let conn = &mut conn.0;
    conn.set_timeout(Duration::from_secs(5));
    let raw = conn.read_request();
    // Servers can put authorization headers or URLs in their errors. Never echo those to the model.
    let failed = json!({"error": "Session MCP request failed."});
    let answer = match serde_json::from_slice::<Value>(&raw) {
        Ok(msg) if !closed.load(Ordering::SeqCst) => {
            let name = msg["name"].as_str().unwrap_or_default();
            match slots.iter().find(|slot| slot.name == name) {
                Some(slot) => {
                    let allowed = || {
                        !closed.load(Ordering::SeqCst) && current.load(Ordering::SeqCst) == epoch
                    };
                    match slot.request(&msg, &allowed) {
                        Ok(result) => json!({"result": result}),
                        Err(_) => failed,
                    }
                }
                None => failed,
            }
        }
        _ => failed,
    };
    conn.write_all(format!("{}\n", pyjson::unicode(&answer)).as_bytes());
}

// ---- the worker --------------------------------------------------------------------------------------------- //

/// `handfree acp-mcp-worker`: one server, one JSON request per line on stdin, one JSON reply per line on stdout.
/// The connection details arrive on stdin, so they are never in a command line or a config file.
pub fn run_worker(_args: &[String]) -> i32 {
    use std::io::{BufRead, BufReader, Read, Write};
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut hello = Vec::new();
    if reader
        .by_ref()
        .take(MAX_BYTES as u64 + 1)
        .read_until(b'\n', &mut hello)
        .unwrap_or(0)
        == 0
    {
        return 1;
    }
    let Ok(hello) = serde_json::from_slice::<Value>(&hello) else {
        return 1;
    };
    let mut spec = hello["spec"].clone();
    // What the client sent is literal: `${NAME}` in an env value or a header is not expanded here.
    spec["_literal"] = json!(true);
    let mut client = match mcp::Client::open(&spec, mcp::seconds(mcp::TIMEOUT_S)) {
        Ok(client) => client,
        Err(_) => return 1,
    };
    let mut out = std::io::stdout().lock();
    for raw in reader.by_ref().split(b'\n') {
        let Ok(raw) = raw else { break };
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&raw) {
            Ok(msg) => {
                let outcome = if msg["method"] == "tools" {
                    client.tools().map(Value::Array)
                } else {
                    let arguments = if msg["arguments"].is_object() {
                        msg["arguments"].clone()
                    } else {
                        json!({})
                    };
                    client.call(msg["tool"].as_str().unwrap_or_default(), &arguments)
                };
                match outcome {
                    Ok(result) => json!({"result": result}),
                    Err(_) => json!({"error": "Session MCP request failed."}),
                }
            }
            Err(_) => json!({"error": "Session MCP request failed."}),
        };
        if writeln!(out, "{}", pyjson::unicode(&reply))
            .and_then(|_| out.flush())
            .is_err()
        {
            return 1;
        }
    }
    0
}
