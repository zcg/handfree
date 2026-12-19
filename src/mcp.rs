//! MCP servers, reached from the command line: `handfree mcp tools <server>`, `handfree mcp call <server> <tool>`.
//!
//! Servers are named under "mcp_servers" in `~/.freehand/config.json`, the same file and format FreeHand writes.
//! A server with "command" is started for each call and spoken to over standard input and output; one with "url"
//! is spoken to over HTTP (a POST per message, answered as JSON or as an event stream). `${NAME}` in env and
//! headers is taken from the environment. A server's own requests are answered "not supported".

use crate::config::truthy;
use crate::daemon;
use crate::pyjson::{indented, py_str, unicode};
use crate::settings::{read_settings, save_setting};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio as ProcStdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A lock that survives a panicked holder: one panic must not turn every later request into a panic of its own.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub const PROTOCOL: &str = "2025-06-18";
pub const TIMEOUT_S: f64 = 120.0;
const STDERR_LINES: usize = 40;
/// One JSON-RPC line or HTTP body beyond this is a broken or hostile server, not a reply to buffer forever.
const LINE_MAX: u64 = 8 * 1024 * 1024;
const BODY_MAX: u64 = 64 * 1024 * 1024;

/// What went wrong with a server, in words for whoever ran the command.
#[derive(Debug, PartialEq)]
pub struct McpError(pub String);

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub type Result<T> = std::result::Result<T, McpError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(McpError(message.into()))
}

pub fn seconds(s: f64) -> Duration {
    Duration::try_from_secs_f64(s.max(0.0)).unwrap_or(Duration::from_secs_f64(TIMEOUT_S))
}

/// `${NAME}` from the environment; a name that is not set becomes nothing.
pub fn expand(value: &Value) -> String {
    let text = py_str(value);
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let name_len = after
            .char_indices()
            .take_while(|(i, c)| {
                c.is_ascii_alphabetic() || *c == '_' || (*i > 0 && c.is_ascii_digit())
            })
            .count();
        if name_len > 0 && after[name_len..].starts_with('}') {
            out.push_str(&rest[..start]);
            out.push_str(&std::env::var(&after[..name_len]).unwrap_or_default());
            rest = &after[name_len + 1..];
        } else {
            out.push_str(&rest[..start + 2]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// The usable servers of a config, in file order.
pub fn servers(settings: &Map<String, Value>) -> Vec<(String, Value)> {
    let Some(Value::Object(found)) = settings.get("mcp_servers") else {
        return Vec::new();
    };
    found
        .iter()
        .filter(|(_, spec)| spec.is_object() && (truthy(&spec["command"]) || truthy(&spec["url"])))
        .map(|(name, spec)| (name.clone(), spec.clone()))
        .collect()
}

pub fn describe(spec: &Value) -> String {
    if truthy(&spec["url"]) {
        return py_str(&spec["url"]);
    }
    let args = spec["args"].as_array().into_iter().flatten().map(py_str);
    std::iter::once(py_str(&spec["command"]))
        .chain(args)
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn is_persistent_stdio(spec: &Value) -> bool {
    truthy(&spec["persistent"]) && !truthy(&spec["url"])
}

// ---- transports -------------------------------------------------------------------------------------------- //

fn io_reason(e: &std::io::Error) -> String {
    let text = e.to_string();
    match text.rfind(" (os error") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}

fn tail_chars(text: &str, n: usize) -> &str {
    let skip = text.chars().count().saturating_sub(n);
    match text.char_indices().nth(skip) {
        Some((at, _)) => &text[at..],
        None => "",
    }
}

fn exit_status_text(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(c), _) => c.to_string(),
        (None, Some(s)) => (-s).to_string(),
        _ => "unknown".to_string(),
    }
}

/// A server started as a process: one JSON message per line, in and out.
struct Stdio {
    child: Child,
    stdin: Option<ChildStdin>,
    inbox: Receiver<Option<Value>>,
    errors: Arc<Mutex<VecDeque<String>>>,
    stderr_done: Arc<AtomicBool>,
    /// The server's output ended (it exited, or its stdout closed): no later call can be answered.
    broken: Arc<AtomicBool>,
}

impl Stdio {
    fn start(spec: &Value) -> Result<Stdio> {
        let literal = truthy(&spec["_literal"]);
        let command = py_str(&spec["command"]);
        let args: Vec<String> = spec["args"]
            .as_array()
            .into_iter()
            .flatten()
            .map(py_str)
            .collect();
        let mut cmd = Command::new(&command);
        cmd.args(&args)
            .stdin(ProcStdio::piped())
            .stdout(ProcStdio::piped())
            .stderr(ProcStdio::piped());
        for (key, value) in spec["env"].as_object().into_iter().flatten() {
            cmd.env(
                key,
                if literal {
                    py_str(value)
                } else {
                    expand(value)
                },
            );
        }
        if truthy(&spec["cwd"]) {
            cmd.current_dir(py_str(&spec["cwd"]));
        }
        crate::platform::detach_process_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            let argv: Vec<String> = std::iter::once(command.clone())
                .chain(args.iter().cloned())
                .collect();
            McpError(format!(
                "could not start `{}` ({})",
                argv.join(" "),
                io_reason(&e)
            ))
        })?;
        crate::platform::contain(&child);
        let errors = Arc::new(Mutex::new(VecDeque::new()));
        let broken = Arc::new(AtomicBool::new(false));
        let (sender, inbox) = mpsc::channel();
        let stdout = child.stdout.take().expect("stdout is piped");
        let stdout_errors = errors.clone();
        let stdout_broken = broken.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut raw = Vec::new();
                let n = match (&mut reader).take(LINE_MAX + 1).read_until(b'\n', &mut raw) {
                    Ok(n) => n,
                    Err(_) => break,
                };
                if n == 0 {
                    break;
                }
                // A line whose data is exactly LINE_MAX still ends with a newline at LINE_MAX+1 bytes,
                // which is valid. Only a non-newline byte at that position means the line truly exceeds the ceiling.
                if raw.len() as u64 > LINE_MAX && raw.last() != Some(&b'\n') {
                    push_error(
                        &stdout_errors,
                        "the server sent a line too large to read".to_string(),
                    );
                    break;
                }
                let line = String::from_utf8_lossy(&raw).trim().to_string();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&line) {
                    Ok(message) if message.is_object() => {
                        let _ = sender.send(Some(message));
                    }
                    _ => push_error(&stdout_errors, line),
                }
            }
            stdout_broken.store(true, Ordering::SeqCst);
            let _ = sender.send(None);
        });
        let stderr = child.stderr.take().expect("stderr is piped");
        let stderr_errors = errors.clone();
        let stderr_done = Arc::new(AtomicBool::new(false));
        let done = stderr_done.clone();
        std::thread::spawn(move || {
            for raw in BufReader::new(stderr).split(b'\n').map_while(|r| r.ok()) {
                push_error(
                    &stderr_errors,
                    String::from_utf8_lossy(&raw).trim_end().to_string(),
                );
            }
            done.store(true, Ordering::SeqCst);
        });
        let stdin = child.stdin.take();
        Ok(Stdio {
            child,
            stdin,
            inbox,
            errors,
            stderr_done,
            broken,
        })
    }

    /// Whether this server can still answer: its process runs and its output has not ended.
    fn alive(&mut self) -> bool {
        if self.broken.load(Ordering::SeqCst) {
            return false;
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {
                crate::platform::release_tree(&self.child);
                false
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn said(&self) -> String {
        let lines: Vec<String> = lock(&self.errors).iter().cloned().collect();
        let all = lines.join("\n");
        let tail = all.trim();
        if tail.is_empty() {
            String::new()
        } else {
            format!("; it said:\n{}", tail_chars(tail, 2000))
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let stopped = |me: &Stdio| McpError(format!("the server stopped{}", me.said()));
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(stopped(self));
        };
        let line = format!("{}\n", unicode(message));
        match stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.broken.store(true, Ordering::SeqCst);
                Err(stopped(self))
            }
        }
    }

    fn receive(&mut self, timeout: Duration) -> Result<Value> {
        match self.inbox.recv_timeout(timeout) {
            Ok(Some(message)) => Ok(message),
            Err(RecvTimeoutError::Timeout) => fail(format!(
                "no answer from the server in {} seconds{}",
                fmt_g(timeout.as_secs_f64()),
                self.said()
            )),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                // The marker stays set: a second call must fail at once, not wait out its timeout.
                self.broken.store(true, Ordering::SeqCst);
                let status = self.wait_for_exit(Duration::from_secs(5));
                let deadline = Instant::now() + Duration::from_millis(500);
                while !self.stderr_done.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                fail(format!(
                    "the server stopped (exit status {}){}",
                    status,
                    self.said()
                ))
            }
        }
    }

    fn wait_for_exit(&mut self, limit: Duration) -> String {
        let deadline = Instant::now() + limit;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    crate::platform::release_tree(&self.child);
                    let (code, signal) = crate::platform::exit_code_parts(status);
                    return exit_status_text(code, signal);
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => return "unknown".to_string(),
            }
        }
    }

    fn close(&mut self) {
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    crate::platform::release_tree(&self.child);
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => break,
            }
        }
        crate::platform::kill_tree(&self.child);
        let _ = self.child.wait();
        crate::platform::release_tree(&self.child);
    }
}

fn push_error(errors: &Mutex<VecDeque<String>>, line: String) {
    let mut lines = lock(errors);
    if lines.len() == STDERR_LINES {
        lines.pop_front();
    }
    lines.push_back(line);
}

fn fmt_g(seconds: f64) -> String {
    if seconds.fract() == 0.0 {
        format!("{}", seconds as i64)
    } else {
        format!("{seconds}")
    }
}

fn ureq_reason(err: &ureq::Error) -> String {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if let Some(code) = io.raw_os_error() {
                return format!("[Errno {}] {}", code, io_reason(io));
            }
            return io_reason(io);
        }
        cur = e.source();
    }
    err.to_string()
}

/// A server at a URL: each message is a POST; its answer is one JSON message, or an event stream of them.
struct Http {
    url: String,
    headers: Vec<(String, String)>,
    session: Option<String>,
    version: Option<String>,
    inbox: VecDeque<Value>,
    agent: ureq::Agent,
}

impl Http {
    fn start(spec: &Value, timeout: Duration) -> Http {
        let literal = truthy(&spec["_literal"]);
        let headers = spec["headers"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), if literal { py_str(v) } else { expand(v) }))
            .collect();
        // No redirects: a redirect would re-send the configured headers to whatever address it names, and they
        // are for this address only.
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(timeout))
            .timeout_per_read(Some(timeout))
            .tls_config(crate::net::ureq_tls())
            .build();
        let agent = ureq::Agent::new_with_config(config);
        Http {
            url: py_str(&spec["url"]),
            headers,
            session: None,
            version: None,
            inbox: VecDeque::new(),
            agent,
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("User-Agent", crate::agent::USER_AGENT);
        for (key, value) in &self.headers {
            request = request.header(key.as_str(), value.as_str());
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session.as_str());
        }
        if let Some(version) = &self.version {
            request = request.header("MCP-Protocol-Version", version.as_str());
        }
        let redirected = |code: u16,
                          response: &ureq::http::Response<ureq::Body>|
         -> Option<String> {
            matches!(code, 301 | 302 | 303 | 307 | 308).then(|| {
                let where_to = response
                    .headers()
                    .get("Location")
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("another address");
                format!(
                    "the server redirected (HTTP {code}) to {where_to}; redirects are not followed, because the configured headers are for this address only. Check the complete endpoint with the service provider before changing the server's url"
                )
            })
        };
        let response = match request.send(unicode(message)) {
            Ok(mut response) => {
                let code = response.status().as_u16();
                if let Some(message) = redirected(code, &response) {
                    return fail(message);
                }
                if code >= 400 {
                    let mut limited = response.body_mut().with_config().limit(10_000_000).reader();
                    let mut raw = Vec::new();
                    let _ = limited.read_to_end(&mut raw);
                    let body = String::from_utf8_lossy(&raw).into_owned();
                    let detail: String = body.chars().take(500).collect();
                    let detail = detail.trim();
                    return fail(format!(
                        "the server answered HTTP {code}{}",
                        if detail.is_empty() {
                            String::new()
                        } else {
                            format!(": {detail}")
                        }
                    ));
                }
                response
            }
            Err(e) => {
                return fail(format!(
                    "could not reach {} ({})",
                    self.url,
                    ureq_reason(&e)
                ));
            }
        };
        if let Some(session) = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            self.session = Some(session);
        }
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let url = self.url.clone();
        let unreachable =
            move |e: std::io::Error| McpError(format!("could not reach {url} ({})", io_reason(&e)));
        let mut reader = BufReader::new(response.into_body().into_reader());
        if kind == "text/event-stream" {
            let mut data: Vec<String> = Vec::new();
            let mut raw = Vec::new();
            loop {
                raw.clear();
                let mut limited = (&mut reader).take(LINE_MAX + 1);
                if limited.read_until(b'\n', &mut raw).map_err(&unreachable)? == 0 {
                    break;
                }
                if raw.len() as u64 > LINE_MAX && raw.last() != Some(&b'\n') {
                    return fail("the server sent a line too large to read");
                }
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.trim_start().to_string());
                } else if line.is_empty() && !data.is_empty() {
                    self.take(&data.join("\n"));
                    data.clear();
                }
            }
            if !data.is_empty() {
                self.take(&data.join("\n"));
            }
        } else {
            let mut body = Vec::new();
            (&mut reader)
                .take(BODY_MAX + 1)
                .read_to_end(&mut body)
                .map_err(unreachable)?;
            if body.len() as u64 > BODY_MAX {
                return fail("the server's answer is too large to read");
            }
            let text = String::from_utf8_lossy(&body);
            if !text.trim().is_empty() {
                self.take(&text);
            }
        }
        Ok(())
    }

    fn take(&mut self, text: &str) {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => self
                .inbox
                .extend(items.into_iter().filter(Value::is_object)),
            Ok(message) if message.is_object() => self.inbox.push_back(message),
            _ => {}
        }
    }

    fn receive(&mut self) -> Result<Value> {
        self.inbox.pop_front().ok_or_else(|| {
            McpError("the server's answer did not hold the reply that was asked for".to_string())
        })
    }
}

enum Transport {
    Stdio(Stdio),
    Http(Http),
}

impl Transport {
    fn send(&mut self, message: &Value) -> Result<()> {
        match self {
            Transport::Stdio(t) => t.send(message),
            Transport::Http(t) => t.send(message),
        }
    }

    fn receive(&mut self, timeout: Duration) -> Result<Value> {
        match self {
            Transport::Stdio(t) => t.receive(timeout),
            Transport::Http(t) => t.receive(),
        }
    }

    fn alive(&mut self) -> bool {
        match self {
            Transport::Stdio(t) => t.alive(),
            Transport::Http(_) => true,
        }
    }

    fn close(&mut self) {
        if let Transport::Stdio(t) = self {
            t.close();
        }
    }
}

// ---- client ------------------------------------------------------------------------------------------------ //

/// What `mcp tools` and `mcp call` need of a server, whether it is started for the call or kept by the daemon.
pub trait McpSession {
    fn tools(&mut self) -> Result<Vec<Value>>;
    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value>;
}

pub struct Client {
    transport: Transport,
    timeout: Duration,
    last_id: u64,
}

impl Client {
    /// Starts the server (or reaches the URL) and completes the initialize handshake.
    pub fn open(spec: &Value, timeout: Duration) -> Result<Client> {
        let transport = if truthy(&spec["url"]) {
            Transport::Http(Http::start(spec, timeout))
        } else {
            Transport::Stdio(Stdio::start(spec)?)
        };
        let mut client = Client {
            transport,
            timeout,
            last_id: 0,
        };
        if let Err(e) = client.handshake() {
            client.transport.close();
            return Err(e);
        }
        Ok(client)
    }

    /// Whether the transport behind this client can still answer (a stdio server may have crashed).
    pub fn alive(&mut self) -> bool {
        self.transport.alive()
    }

    /// How long a request may wait: set by the daemon from the caller's own timeout.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    fn handshake(&mut self) -> Result<()> {
        let hello = self.request(
            "initialize",
            json!({"protocolVersion": PROTOCOL, "capabilities": {},
                   "clientInfo": {"name": "handfree", "version": env!("CARGO_PKG_VERSION")}}),
        )?;
        if let Transport::Http(http) = &mut self.transport {
            http.version = Some(
                hello["protocolVersion"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .unwrap_or(PROTOCOL)
                    .into(),
            );
        }
        self.transport
            .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.last_id += 1;
        let wanted = json!(self.last_id);
        let mut message = json!({"jsonrpc": "2.0", "id": wanted, "method": method});
        if truthy(&params) {
            message["params"] = params;
        }
        self.transport.send(&message)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return fail(format!(
                    "no answer from the server in {} seconds",
                    fmt_g(self.timeout.as_secs_f64())
                ));
            }
            let message = self.transport.receive(remaining)?;
            if message.get("method").is_some() {
                if let Some(id) = message.get("id") {
                    let reply = if message["method"] == "ping" {
                        json!({"result": {}})
                    } else {
                        json!({"error": {"code": -32601, "message": "not supported by this client"}})
                    };
                    let mut answer = json!({"jsonrpc": "2.0", "id": id});
                    answer
                        .as_object_mut()
                        .unwrap()
                        .extend(reply.as_object().unwrap().clone());
                    self.transport.send(&answer)?;
                }
                continue;
            }
            if message.get("id") != Some(&wanted) {
                continue;
            }
            if truthy(&message["error"]) {
                let err = &message["error"];
                return fail(if err.is_object() {
                    py_str(&err["message"])
                } else {
                    py_str(err)
                });
            }
            return Ok(if message["result"].is_object() {
                message["result"].clone()
            } else {
                json!({})
            });
        }
    }
}

impl McpSession for Client {
    fn tools(&mut self) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        let mut cursor = Value::Null;
        for _ in 0..50 {
            let params = if truthy(&cursor) {
                json!({"cursor": cursor})
            } else {
                json!({})
            };
            let page = self.request("tools/list", params)?;
            found.extend(
                page["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|t| t.is_object() && truthy(&t["name"]))
                    .cloned(),
            );
            cursor = page["nextCursor"].clone();
            if !truthy(&cursor) {
                break;
            }
        }
        Ok(found)
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.transport.close();
    }
}

/// A persistent stdio server is reached through the daemon (started on demand); any other starts for this call.
pub fn open_client(name: &str, spec: &Value, timeout: Duration) -> Result<Box<dyn McpSession>> {
    // A server an ACP client supplied is reached through its broker, not started here.
    if spec.get("_acp_socket").is_some() {
        return crate::acp_mcp::open_client(name, spec, timeout);
    }
    if is_persistent_stdio(spec) {
        return Ok(Box::new(daemon::PersistentClient::open(
            name, spec, timeout,
        )?));
    }
    Ok(Box::new(Client::open(spec, timeout)?))
}

// ---- results and the note ---------------------------------------------------------------------------------- //

fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut bits, mut count) = (0u32, 0);
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    out
}

fn fresh_temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!("handfree-mcp-{}-{nanos:08x}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn safe_extension(mime: &str) -> String {
    let subtype = mime.split_once('/').map_or(mime, |(_, sub)| sub);
    let ext = subtype
        .split('+')
        .next()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let safe = (1..=10).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if safe { ext } else { "bin".to_string() }
}

/// A tool's result as text: its text parts, and for anything else where it was saved or what it is.
pub fn result_text(result: &Value, save_dir: Option<&Path>) -> String {
    let mut out: Vec<String> = Vec::new();
    for part in result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p.is_object())
    {
        let kind = part["type"].as_str().unwrap_or("");
        if kind == "text" {
            out.push(if part.get("text").is_some() {
                py_str(&part["text"])
            } else {
                String::new()
            });
        } else if (kind == "image" || kind == "audio") && truthy(&part["data"]) {
            let mime = if truthy(&part["mimeType"]) {
                py_str(&part["mimeType"])
            } else {
                "application/octet-stream".into()
            };
            let folder = save_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(fresh_temp_dir);
            let path = folder.join(format!(
                "{kind}-{}.{}",
                out.len() + 1,
                safe_extension(&mime)
            ));
            let bytes = base64_decode(&py_str(&part["data"]));
            out.push(match std::fs::write(&path, bytes) {
                Ok(()) => format!("[{kind} ({mime}) saved to {}]", path.display()),
                Err(e) => format!("[{kind} ({mime}) could not be saved: {}]", io_reason(&e)),
            });
        } else if kind == "resource" && part["resource"].is_object() {
            let res = &part["resource"];
            out.push(if res["text"].is_null() {
                format!("[resource {}]", py_str(&res["uri"]))
            } else {
                py_str(&res["text"])
            });
        } else if kind == "resource_link" {
            out.push(format!("[resource {}]", py_str(&part["uri"])));
        } else {
            out.push(unicode(part));
        }
    }
    if out.is_empty() && !result["structuredContent"].is_null() {
        out.push(indented(&result["structuredContent"]));
    }
    out.join("\n")
}

/// What a session's first message says about the servers: their names, and how bash reaches them.
pub fn note(names: &[String], command: &str) -> String {
    let list: Vec<String> = names.iter().map(|n| format!("- {n}")).collect();
    format!(
        "<mcp_servers>\nMCP servers the person has set up, reached from bash: `{command} tools <server>` lists a \
         server's tools, `{command} tools <server> <tool>` shows one with its input schema, and `{command} call \
         <server> <tool> '<JSON arguments>'` calls it.\n{}\n</mcp_servers>",
        list.join("\n")
    )
}

/// How a command the model runs reaches this program: `handfree` when that name on PATH is this binary, else its path.
pub fn own_command() -> String {
    let Ok(me) = std::env::current_exe().and_then(|p| p.canonicalize()) else {
        return "handfree".to_string();
    };
    // `which` applies PATHEXT on Windows, where the file is handfree.exe rather than handfree.
    let on_path = crate::platform::which("handfree")
        .is_some_and(|found| found.canonicalize().is_ok_and(|found| found == me));
    let shown = me.to_string_lossy();
    if on_path {
        "handfree".to_string()
    } else if shown
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b))
    {
        shown.into_owned()
    } else {
        format!("'{}'", shown.replace('\'', "'\"'\"'"))
    }
}

/// The `<mcp_servers>` block for a session's first message, or nothing when no server is set up.
pub fn context_note() -> Option<String> {
    let names: Vec<String> = servers(&read_settings().unwrap_or_default())
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    (!names.is_empty()).then(|| note(&names, &format!("{} mcp", own_command())))
}

// ---- command line ------------------------------------------------------------------------------------------ //

const USAGE: &str = "usage: handfree mcp [list]
       handfree mcp add NAME [--url URL] [--header NAME=VALUE]... [--env NAME=VALUE]... [--persistent] [-- COMMAND [ARGS...]]
       handfree mcp remove NAME
       handfree mcp tools NAME [TOOL] [--json] [--timeout SECONDS]
       handfree mcp call NAME TOOL ['{\"key\": \"value\"}' | -] [--timeout SECONDS]";

#[derive(Default)]
struct Parsed {
    positionals: Vec<String>,
    url: Option<String>,
    headers: Vec<String>,
    env: Vec<String>,
    persistent: bool,
    json: bool,
    timeout: Option<f64>,
    after_dashes: Vec<String>,
}

fn parse_options(args: &[String]) -> std::result::Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            parsed.after_dashes = iter.by_ref().cloned().collect();
            break;
        }
        let (flag, inline) = match arg.split_once('=').filter(|_| arg.starts_with("--")) {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| iter.next().cloned())
                .ok_or(format!("{flag} needs a value"))
        };
        match flag {
            "--url" => parsed.url = Some(value()?),
            "--header" => parsed.headers.push(value()?),
            "--env" => parsed.env.push(value()?),
            "--timeout" => {
                let text = value()?;
                parsed.timeout = Some(
                    text.parse()
                        .map_err(|_| format!("--timeout: invalid number {text:?}"))?,
                );
            }
            "--persistent" => parsed.persistent = true,
            "--json" => parsed.json = true,
            "-" => parsed.positionals.push(arg.clone()),
            f if f.starts_with('-') => return Err(format!("unknown argument {f}")),
            _ => parsed.positionals.push(arg.clone()),
        }
    }
    Ok(parsed)
}

fn usage_error(message: &str) -> i32 {
    eprintln!("{USAGE}\nmini mcp: error: {message}");
    2
}

fn name_is_valid(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn name_value_pairs(items: &[String]) -> std::result::Result<Map<String, Value>, String> {
    let mut pairs = Map::new();
    for item in items {
        let (key, value) = item
            .split_once('=')
            .ok_or(format!("'{item}' is not NAME=VALUE."))?;
        pairs.insert(key.to_string(), json!(value));
    }
    Ok(pairs)
}

/// `handfree mcp ...`; `args` are the words after `mcp`. Returns the exit status.
pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return 0;
    }
    let (action, rest) = match args.split_first() {
        Some((action, rest)) => (action.as_str(), rest),
        None => ("list", args),
    };
    if !matches!(
        action,
        "list" | "add" | "remove" | "tools" | "call" | "_daemon"
    ) {
        return usage_error(&format!(
            "invalid choice: '{action}' (choose from list, add, remove, tools, call)"
        ));
    }
    let parsed = match parse_options(rest) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(&message),
    };
    let settings = read_settings().unwrap_or_default();
    let raw = match settings.get("mcp_servers") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    // Inside an ACP session (FREEHAND_SESSION) the client supplies servers of its own, reached through its
    // broker; what it dropped is a tombstone the broker refuses.
    let session = std::env::var("FREEHAND_SESSION")
        .ok()
        .filter(|s| !s.is_empty());
    let known = match &session {
        Some(dir) if matches!(action, "list" | "tools" | "call") => {
            match crate::acp_mcp::servers(&settings, Path::new(dir)) {
                Ok(found) => found,
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            }
        }
        _ => servers(&settings),
    };
    let positional = |n: usize| parsed.positionals.get(n).map(String::as_str);
    match action {
        "list" => list(&known),
        "add" => add(&parsed, raw),
        "remove" => {
            let Some(name) = positional(0) else {
                return usage_error("remove needs a server name");
            };
            remove(name, raw)
        }
        _ => {
            let Some(name) = positional(0) else {
                return usage_error(&format!("{action} needs a server name"));
            };
            let Some((_, spec)) = known.iter().find(|(n, _)| n == name) else {
                let hint = if known.is_empty() {
                    "; none is set up (`handfree mcp add`).".to_string()
                } else {
                    format!(
                        "; there are: {}.",
                        known
                            .iter()
                            .map(|(n, _)| n.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                eprintln!("No MCP server is called '{name}'{hint}");
                return 2;
            };
            let timeout = seconds(parsed.timeout.unwrap_or(TIMEOUT_S));
            match action {
                "_daemon" => daemon::serve(name, spec, seconds(daemon::DAEMON_IDLE_S)),
                "call" => {
                    let Some(tool) = positional(1) else {
                        return usage_error("call needs a tool name");
                    };
                    call(name, spec, tool, positional(2).unwrap_or("{}"), timeout)
                }
                _ => tools(name, spec, positional(1), parsed.json, timeout),
            }
        }
    }
}

fn list(known: &[(String, Value)]) -> i32 {
    for (name, spec) in known {
        let tag = if truthy(&spec["persistent"]) {
            " (persistent)"
        } else if spec.get("_acp_socket").is_some() {
            " (ACP session server)"
        } else {
            ""
        };
        println!("{name}  {}{tag}", describe(spec));
    }
    if known.is_empty() {
        println!(
            "No MCP servers. Add one with `handfree mcp add NAME -- COMMAND [ARGS...]` or `handfree mcp add NAME --url URL`."
        );
    }
    0
}

fn add(parsed: &Parsed, mut raw: Map<String, Value>) -> i32 {
    let (env, headers) = match (
        name_value_pairs(&parsed.env),
        name_value_pairs(&parsed.headers),
    ) {
        (Ok(env), Ok(headers)) => (env, headers),
        (Err(m), _) | (_, Err(m)) => {
            eprintln!("{m}");
            return 2;
        }
    };
    let Some(name) = parsed.positionals.first() else {
        return usage_error("add needs a server name");
    };
    let argv: Vec<&String> = parsed.positionals[1..]
        .iter()
        .chain(&parsed.after_dashes)
        .collect();
    if !name_is_valid(name) {
        eprintln!("A server's name is letters, digits, `_`, `.` and `-`.");
        return 2;
    }
    if parsed.url.is_some() == !argv.is_empty() {
        eprintln!("Give either --url URL or, after `--`, the command that starts the server.");
        return 2;
    }
    let spec = if let Some(url) = &parsed.url {
        let mut spec = json!({"url": url});
        if !headers.is_empty() {
            spec["headers"] = Value::Object(headers);
        }
        spec
    } else {
        let mut spec = json!({"command": argv[0], "args": &argv[1..]});
        if !env.is_empty() {
            spec["env"] = Value::Object(env);
        }
        if parsed.persistent {
            spec["persistent"] = json!(true);
        }
        spec
    };
    raw.insert(name.clone(), spec.clone());
    if let Err(message) = save_setting("mcp_servers", Value::Object(raw)) {
        eprintln!("{message}");
        return 2;
    }
    println!(
        "Added {name}: {}\nNew sessions are told about it; `handfree mcp tools {name}` checks that it answers.",
        describe(&spec)
    );
    0
}

fn remove(name: &str, mut raw: Map<String, Value>) -> i32 {
    if raw.shift_remove(name).is_none() {
        eprintln!("No MCP server is called '{name}'.");
        return 1;
    }
    if let Err(message) = save_setting("mcp_servers", Value::Object(raw)) {
        eprintln!("{message}");
        return 2;
    }
    println!("Removed {name}.");
    0
}

fn call(name: &str, spec: &Value, tool: &str, text: &str, timeout: Duration) -> i32 {
    let text = if text == "-" {
        let mut input = String::new();
        let _ = std::io::stdin().read_to_string(&mut input);
        input
    } else {
        text.to_string()
    };
    let arguments =
        match serde_json::from_str::<Value>(if text.trim().is_empty() { "{}" } else { &text }) {
            Ok(arguments) => arguments,
            Err(_) => {
                eprintln!(
                    "The arguments are not valid JSON ({}).",
                    crate::pyjson::decode_error(&text)
                );
                return 2;
            }
        };
    if !arguments.is_object() {
        eprintln!("The arguments must be a JSON object, e.g. '{{\"path\": \"README.md\"}}'.");
        return 2;
    }
    let outcome =
        open_client(name, spec, timeout).and_then(|mut client| client.call(tool, &arguments));
    match outcome {
        Ok(result) => {
            println!("{}", result_text(&result, None));
            i32::from(truthy(&result["isError"]))
        }
        Err(e) => {
            eprintln!("{name}: {e}");
            1
        }
    }
}

fn tools(name: &str, spec: &Value, tool: Option<&str>, as_json: bool, timeout: Duration) -> i32 {
    let listed = open_client(name, spec, timeout).and_then(|mut client| client.tools());
    let tools = match listed {
        Ok(tools) => tools,
        Err(e) => {
            eprintln!("{name}: {e}");
            return 1;
        }
    };
    if as_json {
        println!("{}", indented(&Value::Array(tools)));
    } else if let Some(wanted) = tool {
        let Some(found) = tools.iter().find(|t| t["name"].as_str() == Some(wanted)) else {
            let names: Vec<String> = tools.iter().map(|t| py_str(&t["name"])).collect();
            eprintln!(
                "{name} has no tool '{wanted}'; it has: {}.",
                names.join(", ")
            );
            return 1;
        };
        let description = if truthy(&found["description"]) {
            py_str(&found["description"])
        } else {
            String::new()
        };
        let schema = if truthy(&found["inputSchema"]) {
            found["inputSchema"].clone()
        } else {
            json!({})
        };
        println!(
            "{}\n{}\n\nInput schema:\n{}",
            py_str(&found["name"]),
            description.trim(),
            indented(&schema)
        );
    } else {
        for t in &tools {
            let description = if truthy(&t["description"]) {
                py_str(&t["description"])
            } else {
                String::new()
            };
            let first: String = description
                .trim()
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            println!("{}  {first}", py_str(&t["name"]));
        }
        if tools.is_empty() {
            println!("{name} offers no tools.");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    /// A server that exits is not alive: a persistent daemon must notice and let the next call start it again.
    #[test]
    fn a_server_that_exits_is_not_alive() {
        let (command, args) = if cfg!(windows) {
            ("cmd", vec!["/c", "exit", "0"])
        } else {
            ("sh", vec!["-c", "exit 0"])
        };
        let spec = json!({"command": command, "args": args});
        let mut server = Stdio::start(&spec).expect("the shell starts");
        // Five seconds, not one: this runs beside every other test in the binary, and a loaded machine can take
        // a moment to reap a process that exits at once. The check is that the exit is noticed, not that it is
        // fast.
        for _ in 0..500 {
            if !server.alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!server.alive());
    }

    use super::*;

    #[test]
    fn expand_takes_names_from_the_environment_and_blanks_unset_ones() {
        // SAFETY: a test sets one variable before it starts any thread that reads the environment.
        unsafe { std::env::set_var("HANDFREE_TEST_EXPAND", "secret-1") };
        assert_eq!(
            expand(&json!("Bearer ${HANDFREE_TEST_EXPAND}!")),
            "Bearer secret-1!"
        );
        assert_eq!(expand(&json!("a${HANDFREE_TEST_SURELY_UNSET}b")), "ab");
        assert_eq!(expand(&json!("${1bad} ${ }")), "${1bad} ${ }");
        assert_eq!(expand(&json!(5)), "5");
    }

    #[test]
    fn only_entries_with_a_command_or_a_url_are_servers() {
        let settings = json!({"mcp_servers": {"files": {"command": "x"}, "docs": {"url": "http://y"}, "broken": {}, "odd": 3}});
        let names: Vec<String> = servers(settings.as_object().unwrap())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["files", "docs"]);
    }

    #[test]
    fn describe_joins_the_command_with_its_arguments_or_shows_the_url() {
        assert_eq!(
            describe(&json!({"command": "npx", "args": ["-y", "pkg"]})),
            "npx -y pkg"
        );
        assert_eq!(describe(&json!({"url": "http://x/mcp"})), "http://x/mcp");
    }

    #[test]
    fn a_tool_s_image_is_saved_and_its_path_is_what_the_model_gets() {
        let dir = std::env::temp_dir().join(format!("handfree-mcp-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let result = json!({"content": [{"type": "text", "text": "a chart"},
                                        {"type": "image", "data": png, "mimeType": "image/png"}]});
        let text = result_text(&result, Some(&dir));
        assert_eq!(
            text,
            format!(
                "a chart\n[image (image/png) saved to {}]",
                dir.join("image-2.png").display()
            )
        );
        assert!(
            std::fs::read(dir.join("image-2.png"))
                .unwrap()
                .starts_with(b"\x89PNG")
        );
        assert_eq!(
            result_text(&json!({"content": [], "structuredContent": {"n": 1}}), None),
            "{\n \"n\": 1\n}"
        );
    }

    #[test]
    fn unsafe_image_extensions_become_bin_and_other_parts_are_described() {
        assert_eq!(safe_extension("image/svg+xml"), "svg");
        assert_eq!(safe_extension("image/../../etc"), "bin");
        let result = json!({"content": [
            {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
            {"type": "resource", "resource": {"uri": "file:///b"}},
            {"type": "resource_link", "uri": "file:///c"},
            {"type": "weird", "n": 1}]});
        assert_eq!(
            result_text(&result, None),
            "body\n[resource file:///b]\n[resource file:///c]\n{\"type\": \"weird\", \"n\": 1}"
        );
    }

    #[test]
    fn the_note_names_the_servers_and_how_bash_reaches_them() {
        let text = note(&["files".into(), "docs".into()], "handfree mcp");
        assert!(text.starts_with("<mcp_servers>\n"));
        assert!(text.contains("\n- files\n- docs\n</mcp_servers>"));
        assert!(text.contains("`handfree mcp call <server> <tool> '<JSON arguments>'`"));
    }

    #[test]
    fn a_session_is_told_the_servers_that_are_set_up_and_nothing_when_there_are_none() {
        let scratch = crate::settings::test_home::scratch_home("note");
        assert_eq!(context_note(), None);
        let config = json!({"mcp_servers": {"files": {"command": "x"}, "docs": {"url": "http://y"}, "broken": {}}});
        std::fs::write(scratch.dir.join("home/config.json"), config.to_string()).unwrap();
        let block = context_note().unwrap();
        assert!(block.contains("\n- files\n- docs\n</mcp_servers>") && !block.contains("broken"));
    }
}
