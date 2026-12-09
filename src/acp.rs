//! ACP v1 over newline-delimited JSON-RPC on stdio; no changes to the agent's tools or loop.
//!
//! An editor (or any other ACP client) starts `handfree acp`, initializes once, then creates or loads sessions and
//! sends prompts. A prompt runs one of the agent's own turns in a thread of its own, so the connection keeps
//! reading; what the turn does is mirrored to the client as `session/update` notifications, and the prompt's reply
//! goes out when the turn ends.
//!
//! The agent has no way to attach an image to a message, so a prompt's images are put into the transcript here, as
//! the one user message the turn starts from. That is also what a loaded session is shown again from: the journal's
//! messages, thoughts and tool calls, with the images that were stored beside them.

use crate::acp_mcp::{self, Broker};
use crate::agent::{Agent, Stop};
use crate::cancel;
use crate::config::{Config, int_of, truthy};
use crate::export;
use crate::home::{self, FileLock};
use crate::mcp;
use crate::pyjson;
use crate::session;
use crate::settings;
use base64::Engine;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A lock that survives a panicked holder: one panic must not turn every later request into a panic of its own.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Characters of a command's output sent to an interface; the whole is in the session.
const OUTPUT_MAX: usize = 20000;
const IMAGES_MAX: usize = 8;
/// How long a closing connection waits for the turn it cancelled.
const TURN_JOIN_S: f64 = 10.0;
/// What an editor shows as this agent's name, and what `initialize` tells it.
const AGENT_NAME: &str = "handfree";

pub const USAGE: &str = "usage: handfree acp [--model MODEL] [--effort LEVEL] [--provider NAME] [--api-base URL] [--api-key-env NAME]

ACP v1 agent over stdio for editors and other clients: newline-delimited JSON-RPC on standard input and output.";

/// A JSON-RPC error: the code and message the client sees.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> RpcError {
        RpcError {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

type Rpc<T> = Result<T, RpcError>;

/// What a prompt's content blocks come to: its text, and its images as (MIME type, bytes).
type Prompt = (String, Vec<(String, Vec<u8>)>);

fn invalid_params<T>(message: impl Into<String>) -> Rpc<T> {
    Err(RpcError::new(-32602, message))
}

/// A nonempty string parameter without a NUL in it.
fn string(obj: &Map<String, Value>, key: &str) -> Rpc<String> {
    match obj.get(key) {
        Some(Value::String(value)) if !value.is_empty() && !value.contains('\0') => {
            Ok(value.clone())
        }
        _ => invalid_params(format!("{key} must be a nonempty string.")),
    }
}

/// Strict base64, as `base64.b64decode(text, validate=True)` takes it: no whitespace and no other alphabet.
///
/// The `base64` crate's `STANDARD` engine is the strict one: it rejects every character outside the alphabet and
/// requires the padding a whole number of quadruples needs, which is exactly what `validate=True` means. The
/// encoding side of this file already used it.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// An `input_image` part for `data`, or `None` when it is not a png/jpeg/gif/webp image.
fn image_part(data: &[u8]) -> Option<Value> {
    crate::inputs::image_part(data)
}

/// The prompt's content blocks as (text, images): each block is text, a resource link, an embedded resource or an
/// image. An image must be one the agent's APIs accept, with the MIME type the client declared.
pub fn content(blocks: &Value) -> Rpc<Prompt> {
    let Some(blocks) = blocks.as_array().filter(|b| !b.is_empty()) else {
        return invalid_params("prompt must be a nonempty list of content blocks.");
    };
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    for block in blocks {
        let Some(block) = block.as_object() else {
            return invalid_params("Content blocks must be objects.");
        };
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => match block.get("text") {
                Some(Value::String(text)) => texts.push(text.clone()),
                _ => return invalid_params("Text content must be a string."),
            },
            "resource_link" => texts.push(format!(
                "{}: {}",
                string(block, "name")?,
                string(block, "uri")?
            )),
            "image" | "resource" => {
                let resource = if kind == "image" {
                    block
                } else {
                    match block.get("resource").and_then(Value::as_object) {
                        Some(resource) => resource,
                        None => return invalid_params("resource must be an object."),
                    }
                };
                let label = if kind == "image" {
                    "image".to_string()
                } else {
                    string(resource, "uri")?
                };
                if kind == "resource"
                    && let Some(Value::String(text)) = resource.get("text")
                {
                    texts.push(format!("{label}:\n{text}"));
                    continue;
                }
                let field = if kind == "image" { "data" } else { "blob" };
                let Some(data) = base64_decode(&string(resource, field)?) else {
                    return invalid_params("Invalid base64 content.");
                };
                let mime = match resource.get("mimeType") {
                    Some(Value::String(mime)) => mime.as_str(),
                    _ => "",
                };
                if mime.starts_with("image/") {
                    let matches = image_part(&data)
                        .as_ref()
                        .and_then(|p| p["image_url"].as_str().map(str::to_string))
                        .is_some_and(|url| url.starts_with(&format!("data:{mime};")));
                    if !matches {
                        return invalid_params("Unsupported image format or mismatched MIME type.");
                    }
                    images.push((label, data));
                } else if kind == "resource" {
                    match String::from_utf8(data) {
                        Ok(text) => texts.push(format!("{label}:\n{text}")),
                        Err(_) => {
                            return invalid_params(
                                "Binary resources other than images are not supported.",
                            );
                        }
                    }
                } else {
                    return invalid_params("Image content requires a supported image MIME type.");
                }
            }
            _ => return invalid_params("Unsupported prompt content type."),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > IMAGES_MAX || (text.trim().is_empty() && images.is_empty()) {
        return invalid_params("The prompt is empty or contains too many images (maximum 8).");
    }
    Ok((text, images))
}

/// The reply a turn's status ends a prompt with.
fn stop_reply(cancelled: bool, status: &str, not_sent: bool) -> Value {
    let reasons = [
        ("replied", "end_turn"),
        ("done", "end_turn"),
        ("stopped_refusal", "refusal"),
        ("stopped_max_turns", "max_turn_requests"),
        ("context_full", "max_tokens"),
    ];
    if not_sent {
        // -32000 as for the busy check in prompt(): nothing was recorded, so the client may resend.
        json!({"error": {"code": -32000, "message": "Session is running in another Freehand process; the prompt was not sent."}})
    } else if cancelled || status == "interrupted" {
        json!({"result": {"stopReason": "cancelled"}})
    } else if let Some((_, reason)) = reasons.iter().find(|(s, _)| *s == status) {
        json!({"result": {"stopReason": reason}})
    } else {
        json!({"error": {"code": -32603, "message": "The Freehand turn failed or reached a usage limit."}})
    }
}

/// A bash result as `(output, succeeded)`: the body without the `[exit 0, 1.2s]` tail the tool appends.
fn bash_parts(result: &str) -> (String, bool) {
    match result.rsplit_once('\n') {
        Some((body, tail)) if tail.starts_with('[') => {
            (body.to_string(), tail.starts_with("[exit 0"))
        }
        _ => (result.to_string(), false),
    }
}

fn clip(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit / 2).collect();
    let tail: String = text.chars().skip(total - limit / 2).collect();
    format!("{head}\n… {} characters …\n{tail}", total - limit)
}

/// What a session's journal holds that a loaded session is shown again.
#[derive(Clone, Debug, PartialEq)]
pub enum HistoryEvent {
    Message {
        kind: &'static str,
        text: String,
        pictures: Vec<String>,
        queued: bool,
    },
    Tool {
        name: String,
        args: Map<String, Value>,
        output: String,
        ok: bool,
    },
}

/// The session so far as the events an interface shows, from its journal. The images sent with each message are
/// stored in order; they are matched to the messages by when each was sent.
pub fn history(dir: &Path) -> Vec<HistoryEvent> {
    let journal = export::journal(dir);
    let mut stored: Vec<String> = std::fs::read_dir(dir.join("images"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    stored.sort();
    let mut stored = stored.into_iter();
    let mut pictures: HashMap<String, Vec<String>> = HashMap::new();
    for ev in &journal {
        if ev["kind"] == "user" {
            let count = int_of(&ev["images"]).max(0) as usize;
            if count > 0 {
                let names: Vec<String> = (0..count).filter_map(|_| stored.next()).collect();
                pictures.insert(pyjson::default(&ev["ts"]), names);
            }
        }
    }
    let known = export::known_calls(dir);
    enum Raw {
        Entry(HistoryEvent),
        Rewind(usize),
    }
    let mut raw: Vec<Raw> = Vec::new();
    let mut pending: Option<HistoryEvent> = None;
    let flush = |pending: &mut Option<HistoryEvent>, raw: &mut Vec<Raw>| {
        if let Some(entry) = pending.take() {
            raw.push(Raw::Entry(entry));
        }
    };
    for ev in &journal {
        let kind = ev["kind"].as_str().unwrap_or("");
        if matches!(kind, "user" | "interrupt" | "assistant" | "rewind") {
            flush(&mut pending, &mut raw);
        }
        match kind {
            "user" => {
                if truthy(&ev["context_only"]) {
                    continue;
                }
                let text = if ev["text"].is_null() {
                    String::new()
                } else {
                    export::user_text(&export::pystr(&ev["text"]))
                };
                let queued = truthy(&ev["queued"]);
                let pictures = pictures
                    .get(&pyjson::default(&ev["ts"]))
                    .cloned()
                    .unwrap_or_default();
                raw.push(Raw::Entry(HistoryEvent::Message {
                    kind: "user",
                    text,
                    pictures,
                    queued,
                }));
            }
            "assistant" => {
                let text = if ev["text"].is_null() {
                    String::new()
                } else {
                    export::pystr(&ev["text"])
                };
                raw.push(Raw::Entry(HistoryEvent::Message {
                    kind: "assistant",
                    text,
                    pictures: Vec::new(),
                    queued: false,
                }));
            }
            "reasoning" => {
                let text = if ev["text"].is_null() {
                    String::new()
                } else {
                    export::pystr(&ev["text"])
                };
                raw.push(Raw::Entry(HistoryEvent::Message {
                    kind: "thought",
                    text,
                    pictures: Vec::new(),
                    queued: false,
                }));
            }
            "tool_call" => {
                flush(&mut pending, &mut raw);
                if ev["tool"] == "finish" {
                    continue;
                }
                let name = export::pystr(&ev["tool"]);
                // An interface shows the tools a person can read; the rest of what a journal recorded is left out.
                if !matches!(name.as_str(), "bash" | "apply_patch" | "view_image") {
                    continue;
                }
                let mut args = export::call_args(ev["args"].as_str().unwrap_or(""), &known);
                if let Some(Value::String(raw)) = args.get("_truncated").cloned() {
                    // An old journal kept only the head of the arguments: the command is all there is to show.
                    args = Map::from_iter([("command".to_string(), json!(raw))]);
                }
                pending = Some(HistoryEvent::Tool {
                    name,
                    args,
                    output: String::new(),
                    ok: false,
                });
            }
            "tool_result" => {
                let matches = pending.as_ref().is_some_and(|p| match p {
                    HistoryEvent::Tool { name, .. } => Value::String(name.clone()) == ev["tool"],
                    _ => false,
                });
                if matches && let Some(HistoryEvent::Tool { name, args, .. }) = pending.take() {
                    let (output, ok) = tool_output(&name, &args, ev);
                    raw.push(Raw::Entry(HistoryEvent::Tool {
                        name,
                        args,
                        output,
                        ok,
                    }));
                }
            }
            "rewind" => raw.push(Raw::Rewind(int_of(&ev["users"]).max(0) as usize)),
            _ => {}
        }
    }
    flush(&mut pending, &mut raw);
    let mut out: Vec<HistoryEvent> = Vec::new();
    for item in raw {
        match item {
            Raw::Entry(entry) => out.push(entry),
            Raw::Rewind(n) => {
                let starts: Vec<usize> = out
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        matches!(
                            e,
                            HistoryEvent::Message {
                                kind: "user",
                                queued: false,
                                ..
                            }
                        )
                    })
                    .map(|(i, _)| i)
                    .collect();
                out.truncate(starts.get(n).copied().unwrap_or(out.len()));
            }
        }
    }
    out
}

/// A finished tool call as an interface shows it: a bash command's output from its file, without the `$ command`
/// line it starts with, and whether it succeeded.
fn tool_output(name: &str, args: &Map<String, Value>, result: &Value) -> (String, bool) {
    if name != "bash" {
        return (String::new(), true);
    }
    let text = std::fs::read(Path::new(&export::pystr(&result["output"])))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let body = match args
        .get("command")
        .and_then(Value::as_str)
        .map(|c| format!("$ {c}\n"))
    {
        Some(prefix) if text.starts_with(&prefix) => text[prefix.len()..].to_string(),
        _ => text
            .split_once('\n')
            .map_or(text.clone(), |(_, rest)| rest.to_string()),
    };
    let ok = result["exit_code"] == 0 && !truthy(&result["killed"]);
    (clip(body.trim_end_matches('\n'), OUTPUT_MAX), ok)
}

/// An image file of a session, read for a replayed message: only an image, and only from the session's own folder.
fn image_file(path: &Path) -> Option<(Vec<u8>, &'static str)> {
    const IMAGE_FILE_MAX: u64 = 20_000_000;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > IMAGE_FILE_MAX {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let mime = export::image_mime(&data);
    (!mime.is_empty()).then_some((data, mime))
}

/// An image stored beside a session, as `export.store_image` numbers them: its file name, or `None` when the
/// folder cannot be written.
fn store_image(dir: &Path, data: &[u8]) -> Option<String> {
    let path = export::store_image(dir, data);
    path.is_file()
        .then(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .flatten()
}

// ---- the wire ----------------------------------------------------------------------------------------------- //

/// Where messages to the client go: a bounded queue, so a client that stops reading cannot exhaust memory, and a
/// writer thread, so a blocked write cannot hold up cancellation.
///
/// A burst (the replay of a long session on session/load) outruns the writer even while the client reads, so
/// `send` waits for room instead of dropping the message. A client that has stopped reading is detected after
/// `STALL_S` without room: `stopped` is set, the connection stops reading and closes, and `finish` waits half a
/// second for the writer instead of the six it gives a connection that is draining.
pub struct Wire {
    queue: SyncSender<Value>,
    stopped: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// A handle any thread may send on.
#[derive(Clone)]
pub struct Sender {
    queue: SyncSender<Value>,
    stopped: Arc<AtomicBool>,
}

const STALL_S: Duration = Duration::from_secs(5);

impl Sender {
    pub fn send(&self, message: Value) {
        self.send_within(message, STALL_S);
    }

    /// Wait for room, but not forever: a client that reads nothing must not hold a turn (or a cancellation) up.
    fn send_within(&self, mut message: Value, stall: Duration) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let deadline = Instant::now() + stall;
        loop {
            match self.queue.try_send(message) {
                Ok(()) => return,
                Err(TrySendError::Full(returned)) => {
                    message = returned;
                    if self.stopped.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        self.stopped.store(true, Ordering::SeqCst);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.stopped.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    }
}

impl Wire {
    pub fn new() -> Wire {
        let (queue, inbox) = mpsc::sync_channel::<Value>(128);
        let stopped = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let thread = {
            let stopped = stopped.clone();
            let done = done.clone();
            std::thread::Builder::new()
                .name("handfree-acp-stdout".into())
                .spawn(move || write_loop(inbox, stopped, done))
                .ok()
        };
        Wire {
            queue,
            stopped,
            done,
            thread: Mutex::new(thread),
        }
    }

    pub fn sender(&self) -> Sender {
        Sender {
            queue: self.queue.clone(),
            stopped: self.stopped.clone(),
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Lets the writer finish what is queued, then waits for it (a client that never reads must not keep us).
    fn finish(&self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(thread) = lock(&self.thread).take() {
            // Nothing more can be delivered once the queue overflowed, so a writer stuck on a full pipe is not waited for.
            let limit = if self.stopped() { 0.5 } else { 6.0 };
            let deadline = Instant::now() + Duration::from_secs_f64(limit);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn write_loop(inbox: Receiver<Value>, stopped: Arc<AtomicBool>, done: Arc<AtomicBool>) {
    let mut out = std::io::stdout();
    while !stopped.load(Ordering::SeqCst) {
        let msg = match inbox.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => {
                if done.load(Ordering::SeqCst) {
                    return;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let line = format!("{}\n", pyjson::unicode(&msg));
        if out
            .write_all(line.as_bytes())
            .and_then(|_| out.flush())
            .is_err()
        {
            stopped.store(true, Ordering::SeqCst);
            return;
        }
    }
}

// ---- a session ---------------------------------------------------------------------------------------------- //

/// What a prompt is at, and what the session's first message still has to carry.
#[derive(Default)]
struct TurnState {
    active: bool,
    cancelled: bool,
    /// The turn ended before its prompt was recorded (another process owns the session).
    not_sent: bool,
    status: String,
    tool: Option<String>,
    /// What the running command has printed so far, as the client is shown it.
    output: String,
    /// Set to stop the thread that follows a running command's output file.
    tail: Option<Arc<AtomicBool>>,
    /// What the model had written when the turn was cancelled.
    partial: String,
    /// How many items the transcript had when the turn started.
    said_at: usize,
    /// No message has been sent yet: the first one carries the context block.
    fresh: bool,
    /// Set on a load: what the next message says about the MCP servers, which have been refreshed.
    refresh: Option<String>,
    /// The MCP servers this session can reach, for the first message's context block.
    names: Vec<String>,
}

/// One ACP session: the broker that owns its client-supplied MCP servers, and the state its prompt is in. The
/// agent itself lives in the thread that runs a turn.
struct Conversation {
    dir: PathBuf,
    id: String,
    cwd: PathBuf,
    broker: Arc<Mutex<Broker>>,
    write: Sender,
    replies: Arc<Replies>,
    state: Arc<Mutex<TurnState>>,
    /// Set while a cancel interrupts the turn, so the turn's reply never precedes the interrupt.
    cancelling: Arc<AtomicBool>,
    finished: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Conversation {
    fn update(&self, update: Value) {
        self.write.send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": self.id, "update": update}}));
    }

    fn text(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
        }
    }

    fn start_tool(&self, name: &str, args: &Value, id: &str) {
        let title = match args.get("description") {
            Some(Value::String(d)) if !d.is_empty() => d.clone(),
            Some(other) if truthy(other) => export::pystr(other),
            _ => name.to_string(),
        };
        self.update(json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title,
                           "kind": if name == "bash" { "execute" } else { "other" }, "status": "in_progress", "rawInput": args}));
    }

    fn tool_update(&self, id: &str, text: &str, status: &str) {
        self.update(json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
                           "content": [{"type": "content", "content": {"type": "text", "text": text}}]}));
    }

    /// Runs one turn of the prompt's blocks and answers `rid` when it ends.
    fn prompt(&self, rid: &Value, blocks: &Value) -> Rpc<()> {
        let (text, images) = content(blocks)?;
        {
            let mut state = lock(&self.state);
            if state.active {
                return Err(RpcError::new(
                    -32000,
                    "A prompt is already running in this session.",
                ));
            }
            if settings::credentials_problem(&session_config(&self.dir)).is_some() {
                return Err(RpcError::new(
                    -32000,
                    "Authentication required. Run `handfree login` in a terminal first.",
                ));
            }
            cancel::clear();
            state.active = true;
            state.cancelled = false;
            state.status = "error".into();
            state.not_sent = false;
            state.tool = None;
            state.partial = String::new();
        }
        let handle = self.spawn_turn(rid.clone(), text, images);
        *lock(&self.finished) = handle;
        Ok(())
    }

    fn spawn_turn(
        &self,
        rid: Value,
        text: String,
        images: Vec<(String, Vec<u8>)>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let dir = self.dir.clone();
        let cwd = self.cwd.clone();
        let id = self.id.clone();
        let state = self.state.clone();
        let cancelling = self.cancelling.clone();
        let write = self.write.clone();
        let replies = self.replies.clone();
        std::thread::Builder::new()
            .name("handfree-acp-prompt".into())
            .spawn(move || {
                let (status, summary) = turn(&dir, &cwd, &id, &state, &write, text, images);
                let mut s = lock(&state);
                let cancelled = s.cancelled;
                let not_sent = s.not_sent;
                s.status = status.clone();
                s.active = false;
                let tool = s.tool.take();
                drop(s);
                if let Some(tool) = tool {
                    // A command that was still running when the turn ended (a cancel, or the turn gave up) failed.
                    write.send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": id,
                        "update": {"sessionUpdate": "tool_call_update", "toolCallId": tool, "status": "failed",
                                   "content": [{"type": "content", "content": {"type": "text", "text": ""}}]}}}));
                }
                if !matches!(status.as_str(), "replied" | "interrupted" | "error") && !summary.is_empty() {
                    // The turn ended for a reason the client has to be told, in the words the person would read.
                    write.send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": id,
                        "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": summary}}}}));
                }
                let deadline = Instant::now() + Duration::from_secs_f64(TURN_JOIN_S);
                while cancelling.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                replies.finish(&rid, stop_reply(cancelled, &status, not_sent));
            })
            .ok()
    }

    fn cancel(&self) {
        {
            let mut state = lock(&self.state);
            if !state.active {
                return;
            }
            state.cancelled = true;
        }
        self.cancelling.store(true, Ordering::SeqCst);
        // Every wait in the runtime checks this flag: a command it started is killed, a model call is given up.
        cancel::request();
        lock(&self.broker).cancel();
        self.cancelling.store(false, Ordering::SeqCst);
    }

    /// What the session holds, as the client sees it before it sends anything.
    fn replay(&self) {
        for event in history(&self.dir) {
            match event {
                HistoryEvent::Message {
                    kind,
                    text,
                    pictures,
                    ..
                } => {
                    let update = match kind {
                        "user" => "user_message_chunk",
                        "assistant" => "agent_message_chunk",
                        _ => "agent_thought_chunk",
                    };
                    self.text(update, &text);
                    for name in pictures {
                        let Some((data, mime)) = image_file(&self.dir.join("images").join(&name))
                        else {
                            continue;
                        };
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
                        self.update(json!({"sessionUpdate": "user_message_chunk", "content": {"type": "image", "mimeType": mime, "data": b64}}));
                    }
                }
                HistoryEvent::Tool {
                    name,
                    args,
                    output,
                    ok,
                } => {
                    let id = home::uuid4_hex();
                    self.start_tool(&name, &Value::Object(args), &id);
                    self.tool_update(&id, &output, if ok { "completed" } else { "failed" });
                }
            }
        }
    }

    fn close(&self) {
        self.cancel();
        if let Some(handle) = lock(&self.finished).take() {
            let deadline = Instant::now() + Duration::from_secs_f64(TURN_JOIN_S);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        lock(&self.broker).close();
    }
}

/// The session's config.json, for the checks a prompt makes before its turn starts.
fn session_config(dir: &Path) -> Config {
    let mut cfg = Config::defaults();
    if let Some(Value::Object(data)) = home::read_json(&dir.join("config.json")) {
        cfg.update(&data);
    }
    cfg
}

/// One turn: the agent is opened here, so nothing of it crosses threads, and what it reports is mirrored to the
/// client. Returns the status the turn ended with and what to say about it.
fn turn(
    dir: &Path,
    cwd: &Path,
    id: &str,
    state: &Arc<Mutex<TurnState>>,
    write: &Sender,
    text: String,
    images: Vec<(String, Vec<u8>)>,
) -> (String, String) {
    let failed = |summary: String| ("error".to_string(), summary);
    let mut agent = match Agent::open(dir) {
        Ok(agent) => agent,
        Err(e) => return failed(format!("cannot open the session ({e})")),
    };
    agent.log_to_stderr = false;
    if let Err(problem) = agent.start() {
        return failed(problem);
    }
    let mirror = Mirror {
        state: state.clone(),
        write: write.clone(),
        id: id.to_string(),
        dir: dir.to_path_buf(),
    };
    agent.set_observer(Box::new(move |kind, data| mirror.event(kind, data)));

    // The context block goes with the session's first message, and the MCP note with the first one after a load.
    let (fresh, refresh, names) = {
        let mut s = lock(state);
        let fresh = s.fresh;
        s.fresh = false;
        (fresh, s.refresh.take(), s.names.clone())
    };
    let mut text = text;
    if fresh {
        let trusted = agent.cfg.get("project_instructions") != &Value::Bool(false);
        text = format!("{}{text}", context_block(cwd, &agent, trusted, &names));
    } else if let Some(refresh) = refresh {
        text = format!("{refresh}\n\n{text}");
    }
    let caps = agent.capabilities();
    let mut parts = vec![json!({"type": "input_text", "text": text})];
    for (_, data) in &images {
        let stored = store_image(dir, data);
        if caps.accepts_images() {
            if let Some(part) = image_part(data) {
                parts.push(part);
            }
        } else {
            let path = stored
                .map(|name| dir.join("images").join(name).display().to_string())
                .unwrap_or_else(|| format!("{}/images", dir.display()));
            parts.push(json!({
                "type": "input_text",
                "text": caps.local_image_note(&path),
            }));
        }
    }

    // As `Agent::submit` does, with the prompt's images in the message it starts from.
    let session_lock = match FileLock::acquire(&dir.join(".state").join("session.lock"), false) {
        Ok(Some(session_lock)) => session_lock,
        Ok(None) => {
            lock(state).not_sent = true;
            return (
                "error".to_string(),
                "The model is working on this session in another Freehand process.".into(),
            );
        }
        Err(e) => return failed(format!("cannot lock the session ({e})")),
    };
    sync(&mut agent);
    agent.load_transcript_if_edited("between turns");
    agent.flush_notes();
    let item = agent.provider.user(parts);
    agent.items.push(item);
    agent.journal("user", json!({"text": text, "images": images.len()}));
    agent.meta.insert("status".into(), json!("running"));
    agent.save_transcript(true);
    lock(state).said_at = agent.items.len();
    lock(state).partial.clear();

    let outcome = agent.run_turn(true);
    drop(session_lock);
    // A command still being followed when the turn ended has nothing more to show.
    if let Some(stop) = lock(state).tail.take() {
        stop.store(true, Ordering::SeqCst);
    }
    let (status, summary) = match outcome {
        Ok(outcome) => (outcome.status, outcome.summary),
        Err(Stop::Cancelled) => {
            // The part of a reply on screen when it was stopped stays in the conversation, for the model too: what
            // the person read and answers is what the model goes on from.
            let (partial, said_at) = {
                let s = lock(state);
                (s.partial.trim().to_string(), s.said_at)
            };
            if !partial.is_empty()
                && agent.items.len() == said_at
                && let Some(kept) = said_item(&agent, &partial)
            {
                agent.items.push(kept);
                agent.journal("assistant", json!({"text": partial}));
            }
            agent.interrupted();
            ("interrupted".to_string(), String::new())
        }
        Err(Stop::Busy(message)) => {
            agent.journal("turn_end", json!({"status": "error", "summary": message}));
            agent.save_meta();
            ("error".to_string(), message)
        }
        Err(Stop::Model(err)) => {
            let summary = err.to_string();
            agent.journal("turn_end", json!({"status": "error", "summary": summary}));
            agent.save_meta();
            ("error".to_string(), summary)
        }
        Err(Stop::NeedLogin(message)) => {
            agent.journal("turn_end", json!({"status": "error", "summary": message}));
            agent.save_meta();
            ("error".to_string(), message)
        }
    };
    if !matches!(status.as_str(), "interrupted" | "error") {
        let done = matches!(status.as_str(), "replied" | "done");
        agent.meta.insert(
            "status".into(),
            json!(if done { "idle" } else { status.as_str() }),
        );
        agent.meta.insert(
            "finish_summary".into(),
            if done { Value::Null } else { json!(summary) },
        );
        if status == "error" {
            agent.journal("turn_end", json!({"status": status, "summary": summary}));
        }
        agent.save_meta();
    }
    (status, summary)
}

/// Takes up what another process did with this session since this one last saved it.
fn sync(agent: &mut Agent) {
    let Some(theirs) = home::read_json(&agent.h.join(".state").join("meta.json"))
        .and_then(|m| m["transcript_sha"].as_str().map(str::to_string))
    else {
        return;
    };
    if theirs.is_empty() {
        return;
    }
    let Ok(raw) = std::fs::read(agent.h.join("transcript.json")) else {
        return;
    };
    if home::sha256_hex(&raw) == theirs {
        agent.load_state();
    }
}

/// What the model had written of a reply when it was stopped, as an item of its transcript in the provider's format.
fn said_item(agent: &Agent, text: &str) -> Option<Value> {
    match agent.provider {
        crate::providers::ProviderKind::Responses => Some(
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
        ),
        crate::providers::ProviderKind::Chat => Some(json!({"role": "assistant", "content": text})),
        crate::providers::ProviderKind::Anthropic => {
            Some(json!({"role": "assistant", "content": [{"type": "text", "text": text}]}))
        }
    }
}

/// Passes on what a running command prints. The agent writes a command's output to a file of its own as it comes;
/// that file is read here, so the agent does not have to know anybody is watching. Its first line is the command
/// itself, which is skipped.
fn follow_output(
    dir: &Path,
    session: &str,
    state: &Arc<Mutex<TurnState>>,
    write: &Sender,
    stop: &Arc<AtomicBool>,
) {
    let out_dir = dir.join("log").join("outputs");
    let before: Vec<String> = match std::fs::read_dir(&out_dir) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => return,
    };
    let mut path: Option<PathBuf> = None;
    let mut pos = 0u64;
    let mut skipped = false;
    let mut pending: Vec<u8> = Vec::new();
    let mut sent = 0usize;
    while sent < OUTPUT_MAX {
        // Wait a fifth of a second, or until the command is over.
        let mut waited = 0;
        while waited < 10 && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
            waited += 1;
        }
        let done = stop.load(Ordering::SeqCst);
        if path.is_none() {
            let mut new: Vec<String> = std::fs::read_dir(&out_dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !before.contains(n))
                .collect();
            new.sort();
            path = new.last().map(|n| out_dir.join(n));
        }
        if let Some(file) = &path {
            let raw = (|| -> Option<Vec<u8>> {
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(file).ok()?;
                f.seek(SeekFrom::Start(pos)).ok()?;
                let mut raw = vec![0u8; OUTPUT_MAX * 4];
                let n = f.read(&mut raw).ok()?;
                raw.truncate(n);
                Some(raw)
            })();
            if let Some(raw) = raw {
                pos += raw.len() as u64;
                pending.extend_from_slice(&raw);
                // A character split across two reads is kept until the rest of it arrives.
                let text = match std::str::from_utf8(&pending) {
                    Ok(text) => {
                        let text = text.to_string();
                        pending.clear();
                        text
                    }
                    Err(e) => {
                        let at = e.valid_up_to();
                        let text = String::from_utf8_lossy(&pending[..at]).into_owned();
                        pending.drain(..at);
                        text
                    }
                };
                let text = if !skipped {
                    match text.split_once('\n') {
                        Some((_, rest)) => {
                            skipped = true;
                            rest.to_string()
                        }
                        None => String::new(),
                    }
                } else {
                    text
                };
                if !text.is_empty() && !done {
                    sent += text.chars().count();
                    let mut s = lock(state);
                    let Some(id) = s.tool.clone() else { return };
                    let mut output = std::mem::take(&mut s.output);
                    output.push_str(&text);
                    let kept: String = output.chars().take(OUTPUT_MAX).collect();
                    s.output = kept.clone();
                    drop(s);
                    write.send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session,
                        "update": {"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "in_progress",
                                   "content": [{"type": "content", "content": {"type": "text", "text": kept}}]}}}));
                }
            }
        }
        if done {
            return;
        }
    }
}

/// What a turn's observer mirrors to the client, in ACP's words.
struct Mirror {
    state: Arc<Mutex<TurnState>>,
    write: Sender,
    id: String,
    dir: PathBuf,
}

impl Mirror {
    fn send(&self, update: Value) {
        self.write.send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": self.id, "update": update}}));
    }

    fn text(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.send(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
        }
    }

    fn event(&self, kind: &str, data: &Value) {
        let mut state = lock(&self.state);
        if !state.active {
            return;
        }
        match kind {
            "stream" => {
                let name = data["event"].as_str().unwrap_or("");
                let delta = data["data"]["delta"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if name == "response.output_text.delta" {
                    state.partial.push_str(&delta);
                    drop(state);
                    self.text("agent_message_chunk", &delta);
                } else if name == "response.reasoning_summary_text.delta" {
                    drop(state);
                    self.text("agent_thought_chunk", &delta);
                }
            }
            "retry" | "transport_fallback" => {
                state.partial.clear();
                drop(state);
                // ACP chunks cannot be retracted; separate a restarted response from its partial predecessor.
                self.text(
                    "agent_message_chunk",
                    "\n\n[Retrying the model request; partial output may repeat.]\n\n",
                );
            }
            "tool_start" => {
                let name = data["name"].as_str().unwrap_or("tool").to_string();
                let args = data["args"].clone();
                let id = home::uuid4_hex();
                state.tool = Some(id.clone());
                state.output = String::new();
                if let Some(stop) = state.tail.take() {
                    stop.store(true, Ordering::SeqCst);
                }
                if name == "bash" {
                    let stop = Arc::new(AtomicBool::new(false));
                    state.tail = Some(stop.clone());
                    let (dir, state, write, session) = (
                        self.dir.clone(),
                        self.state.clone(),
                        self.write.clone(),
                        self.id.clone(),
                    );
                    let _ = std::thread::Builder::new()
                        .name("handfree-acp-tail".into())
                        .spawn(move || follow_output(&dir, &session, &state, &write, &stop));
                }
                drop(state);
                let title = match args.get("description") {
                    Some(Value::String(d)) if !d.is_empty() => d.clone(),
                    Some(other) if truthy(other) => export::pystr(other),
                    _ => name.clone(),
                };
                self.send(json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title,
                                 "kind": if name == "bash" { "execute" } else { "other" }, "status": "in_progress", "rawInput": args}));
            }
            "tool_end" => {
                let Some(id) = state.tool.clone() else { return };
                state.tool = None;
                state.output = String::new();
                if let Some(stop) = state.tail.take() {
                    stop.store(true, Ordering::SeqCst);
                }
                drop(state);
                let result = data["result"].as_str().unwrap_or_default();
                let (output, ok) = if data["name"] == "bash" {
                    bash_parts(result)
                } else {
                    (result.to_string(), true)
                };
                self.send(json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": if ok { "completed" } else { "failed" },
                                 "content": [{"type": "content", "content": {"type": "text", "text": clip(&output, OUTPUT_MAX)}}]}));
            }
            _ => {}
        }
    }
}

/// The context block a session's first message carries, naming the servers this session can reach (the client's
/// own, as well as the global ones) rather than only the global ones.
fn context_block(cwd: &Path, agent: &Agent, trusted: bool, names: &[String]) -> String {
    let mut parts = vec![format!(
        "<environment>\n{}\n</environment>",
        session::environment(cwd, agent.cfg.text("shell"))
    )];
    let mine = home::home().join("AGENTS.md");
    if mine.is_file() {
        parts.push(instruction_block(&mine, "user_instructions"));
    }
    if trusted {
        for f in session::project_files(cwd) {
            parts.push(instruction_block(&f, "project_instructions"));
        }
    }
    parts.extend(crate::skills::block(cwd, trusted));
    if !names.is_empty() {
        parts.push(mcp::note(names, &format!("{} mcp", mcp::own_command())));
    }
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

fn instruction_block(file: &Path, tag: &str) -> String {
    const MAX_CHARS: usize = 40000;
    let raw = std::fs::read(file).unwrap_or_default();
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    if text.chars().count() > MAX_CHARS {
        text = text.chars().take(MAX_CHARS).collect::<String>()
            + &format!("\n…[truncated; full file: {}]", file.display());
    }
    format!(
        "<{tag} path=\"{}\">\n{}\n</{tag}>",
        file.display(),
        text.trim()
    )
}

/// The MCP note a loaded session gets with its next message: the server list it was loaded with replaces the
/// earlier one.
fn refresh_note(names: &[String]) -> String {
    let list = if names.is_empty() {
        "No MCP servers.".to_string()
    } else {
        mcp::note(names, &format!("{} mcp", mcp::own_command()))
    };
    format!(
        "<context>\nMCP connections have been refreshed for this session. The current server list replaces the earlier list.\n{list}\n</context>"
    )
}

// ---- the connection ----------------------------------------------------------------------------------------- //

/// The answers a connection still owes, and the lock that keeps a reply and the next request from crossing.
pub struct Replies {
    pending: Mutex<Vec<Value>>,
    write: Sender,
}

impl Replies {
    fn finish(&self, rid: &Value, reply: Value) {
        let mut pending = lock(&self.pending);
        let mut answer = json!({"jsonrpc": "2.0", "id": rid});
        if let Value::Object(fields) = reply {
            answer.as_object_mut().unwrap().extend(fields);
        }
        self.write.send(answer);
        pending.retain(|id| id != rid);
    }
}

/// The ACP connection: one `initialize`, then sessions.
pub struct Server {
    replies: Arc<Replies>,
    overrides: Map<String, Value>,
    initialized: bool,
    sessions: HashMap<String, Arc<Conversation>>,
}

impl Server {
    pub fn new(write: Sender, overrides: Map<String, Value>) -> Server {
        Server {
            replies: Arc::new(Replies {
                pending: Mutex::new(Vec::new()),
                write,
            }),
            overrides,
            initialized: false,
            sessions: HashMap::new(),
        }
    }

    fn error(&self, code: i64, message: &str) {
        self.replies.write.send(
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": message}}),
        );
    }

    /// One newline-delimited request from the client.
    pub fn receive(&mut self, raw: &[u8]) {
        let msg: Value = match serde_json::from_slice(raw) {
            Ok(msg) => msg,
            Err(_) => return self.error(-32700, "Parse error"),
        };
        // `type(id)` is int, str or None: a float or a boolean is not a request id.
        let valid_id = match msg.get("id") {
            None => true,
            Some(Value::Number(n)) => n.is_i64() || n.is_u64(),
            Some(Value::String(_)) | Some(Value::Null) => true,
            Some(_) => false,
        };
        if !msg.is_object() || msg["jsonrpc"] != "2.0" || !msg["method"].is_string() || !valid_id {
            return self.error(-32600, "Invalid request");
        }
        let method = msg["method"].as_str().unwrap_or_default().to_string();
        let rid = msg.get("id").cloned().unwrap_or(Value::Null);
        let notification = !msg.as_object().is_some_and(|m| m.contains_key("id"));
        if notification && method != "session/cancel" {
            return;
        }
        if !notification {
            let mut pending = lock(&self.replies.pending);
            if pending.contains(&rid) {
                // Do not send a second response bearing the id of the still-running request.
                drop(pending);
                return self.error(-32600, "Duplicate outstanding request id");
            }
            pending.push(rid.clone());
        }
        let params = match msg.get("params") {
            None => Map::new(),
            Some(Value::Object(params)) => params.clone(),
            Some(_) => {
                if !notification {
                    self.replies.finish(
                        &rid,
                        json!({"error": {"code": -32602, "message": "params must be an object."}}),
                    );
                }
                return;
            }
        };
        let reply = match self.dispatch(&method, &params, &rid) {
            Ok(result) => {
                if method == "session/prompt" {
                    // The turn answers when it ends.
                    return;
                }
                json!({"result": result})
            }
            Err(e) => json!({"error": {"code": e.code, "message": e.message}}),
        };
        if !notification {
            self.replies.finish(&rid, reply);
        }
    }

    fn dispatch(&mut self, method: &str, params: &Map<String, Value>, rid: &Value) -> Rpc<Value> {
        if method == "initialize" {
            if self.initialized {
                return Err(RpcError::new(-32600, "Already initialized."));
            }
            // A float is not an int: `type(x) is int`.
            let version = params
                .get("protocolVersion")
                .filter(|v| v.is_i64() || v.is_u64())
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if version < 1.0 {
                return invalid_params("protocolVersion must be a positive integer.");
            }
            if !params
                .get("clientCapabilities")
                .is_none_or(Value::is_object)
            {
                return invalid_params("clientCapabilities must be an object.");
            }
            self.initialized = true;
            return Ok(json!({
                "protocolVersion": 1,
                "agentInfo": {"name": AGENT_NAME, "version": crate::cli::VERSION},
                "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true, "embeddedContext": true},
                                      "mcpCapabilities": {"http": true, "sse": false}},
                "authMethods": [],
            }));
        }
        if !self.initialized {
            return Err(RpcError::new(-32600, "Initialize the connection first."));
        }
        if method == "session/new" || method == "session/load" {
            return self.open(params, method == "session/load");
        }
        if method != "session/prompt" && method != "session/cancel" {
            return Err(RpcError::new(-32601, "Method not found"));
        }
        let sid = string(params, "sessionId")?;
        let Some(conv) = self.sessions.get(&sid).cloned() else {
            return invalid_params("Unknown sessionId; create or load the session first.");
        };
        if method == "session/cancel" {
            conv.cancel();
        } else {
            conv.prompt(rid, params.get("prompt").unwrap_or(&Value::Null))?;
        }
        Ok(json!({}))
    }

    fn open(&mut self, params: &Map<String, Value>, load: bool) -> Rpc<Value> {
        let known_sid = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self.sessions.len() >= 64 && (!load || !self.sessions.contains_key(known_sid)) {
            return Err(RpcError::new(
                -32001,
                "Too many open sessions; start another ACP connection.",
            ));
        }
        let cwd = PathBuf::from(string(params, "cwd")?);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return invalid_params("cwd must be an existing absolute directory.");
        }
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let specs = acp_mcp::validate(params.get("mcpServers").unwrap_or(&Value::Null), &cwd)
            .map_err(|_| RpcError::new(-32602, "Invalid session or MCP configuration."))?;
        let mut refresh = None;
        let directory = if load {
            let sid = string(params, "sessionId")?;
            if !session_id_is_valid(&sid) {
                return invalid_params("Invalid sessionId.");
            }
            let directory = home::sessions_dir().join(&sid);
            let symlink = std::fs::symlink_metadata(&directory)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if symlink || !directory.join("config.json").is_file() {
                return invalid_params("Session not found.");
            }
            let config = home::read_json(&directory.join("config.json")).unwrap_or(Value::Null);
            let saved = config["workdir"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or_default();
            let saved = saved.canonicalize().unwrap_or(saved);
            if saved != cwd {
                return invalid_params("cwd does not match the saved session directory.");
            }
            if let Some(old) = self.sessions.remove(&sid) {
                if lock(&old.state).active {
                    self.sessions.insert(sid, old);
                    return Err(RpcError::new(
                        -32000,
                        "Cannot load a session while a prompt is running.",
                    ));
                }
                old.close();
            }
            directory
        } else {
            session::create(&cwd, true, &self.overrides, true)
                .map_err(|_| RpcError::new(-32602, "Invalid session or MCP configuration."))?
        };
        let broker = Broker::new(&directory, &specs)
            .map_err(|_| RpcError::new(-32602, "Invalid session or MCP configuration."))?;
        // Another Freehand process may be running a turn of this session: it holds the session's lock.
        if matches!(
            FileLock::acquire(&directory.join(".state").join("session.lock"), false),
            Ok(None)
        ) {
            return Err(RpcError::new(
                -32000,
                "Session is running in another Freehand process.",
            ));
        }
        let id = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let names: Vec<String> = match acp_mcp::servers(&settings::load_settings(), &directory) {
            Ok(known) => known
                .into_iter()
                .filter(|(_, spec)| !truthy(&spec["_acp_removed"]))
                .map(|(n, _)| n)
                .collect(),
            Err(_) => {
                return Err(RpcError::new(
                    -32603,
                    "Freehand could not complete the request.",
                ));
            }
        };
        let mut agent = match Agent::open(&directory) {
            Ok(agent) => agent,
            Err(_) => {
                return Err(RpcError::new(
                    -32603,
                    "Freehand could not complete the request.",
                ));
            }
        };
        let resumed = agent
            .start()
            .map_err(|_| RpcError::new(-32603, "Freehand could not complete the request."))?;
        let fresh = !resumed || agent.items.is_empty();
        if load && !fresh {
            refresh = Some(refresh_note(&names));
        }
        let conv = Arc::new(Conversation {
            dir: directory.clone(),
            id: id.clone(),
            cwd,
            broker: Arc::new(Mutex::new(broker)),
            write: self.replies.write.clone(),
            replies: self.replies.clone(),
            state: Arc::new(Mutex::new(TurnState {
                fresh,
                refresh,
                names,
                ..TurnState::default()
            })),
            cancelling: Arc::new(AtomicBool::new(false)),
            finished: Mutex::new(None),
        });
        if load {
            conv.replay();
        }
        self.sessions.insert(id.clone(), conv);
        Ok(if load {
            json!({})
        } else {
            json!({"sessionId": id})
        })
    }

    pub fn close(&mut self) {
        let all: Vec<Arc<Conversation>> = self.sessions.values().cloned().collect();
        for conv in &all {
            conv.cancel();
        }
        for conv in &all {
            conv.close();
        }
        self.sessions.clear();
    }
}

/// `[A-Za-z0-9][A-Za-z0-9_.-]*`
fn session_id_is_valid(sid: &str) -> bool {
    let mut chars = sid.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The `acp` subcommand: serve ACP v1 on stdin and stdout. Returns the exit status.
pub fn run(args: &[String]) -> i32 {
    let overrides = match parse_overrides(args) {
        Ok(overrides) => overrides,
        Err(problem) => {
            eprintln!("{USAGE}\nhandfree acp: error: {problem}");
            return 2;
        }
    };
    // Ctrl-C and SIGTERM stop the running turn and end this connection, as FreeHand's SIGTERM handler does. A
    // handler cannot be taken off again, so it is not restored when the connection ends: this process serves one
    // connection and exits.
    cancel::install_termination();
    let wire = Wire::new();
    let mut server = Server::new(wire.sender(), overrides);
    // Reading is a thread of its own, so the connection notices a client that has stopped reading.
    let (chunks, inbox) = mpsc::channel::<std::io::Result<Vec<u8>>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut chunk = [0u8; 65536];
        loop {
            match stdin.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => {
                    if chunks.send(Ok(chunk[..n].to_vec())).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = chunks.send(Err(e));
                    return;
                }
            }
        }
    });
    let mut buffer: Vec<u8> = Vec::new();
    let mut problem: Option<RpcError> = None;
    while !wire.stopped() && problem.is_none() && !cancel::terminating() {
        let chunk = match inbox.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => continue,
        };
        buffer.extend_from_slice(&chunk);
        while let Some(at) = buffer.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = buffer.drain(..at).collect();
            if raw.len() > MAX_BYTES {
                problem = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                break;
            }
            server.receive(&raw);
            buffer.drain(..1);
        }
        if buffer.len() > MAX_BYTES {
            problem = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
        }
    }
    if let Some(e) = problem {
        wire.sender().send(
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": e.code, "message": e.message}}),
        );
    }
    server.close();
    wire.finish();
    0
}

/// The settings a session created by this connection starts with, as the flags before `acp` give them.
fn parse_overrides(args: &[String]) -> Result<Map<String, Value>, String> {
    let mut overrides = Map::new();
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = match args[i].split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (args[i].as_str(), None),
        };
        let key = match name {
            "--model" => "model",
            "--effort" => "reasoning_effort",
            "--provider" => "provider",
            "--api-base" => "api_base",
            "--api-key-env" => "api_key_env",
            other => return Err(format!("unrecognized arguments: {other}")),
        };
        let value = match inline.or_else(|| args.get(i + 1).cloned()) {
            Some(value) => value,
            None => return Err(format!("argument {name}: expected one argument")),
        };
        if key == "reasoning_effort"
            && !["low", "medium", "high", "xhigh", "max"].contains(&value.as_str())
        {
            return Err(format!(
                "argument --effort: invalid choice: '{value}' (choose from low, medium, high, xhigh, max)"
            ));
        }
        if key == "provider" && !crate::providers::NAMES.contains(&value.as_str()) {
            return Err(format!(
                "argument --provider: invalid choice: '{value}' (choose from {})",
                crate::providers::NAMES.join(", ")
            ));
        }
        if !value.is_empty() {
            overrides.insert(key.into(), json!(value));
        }
        i += 2;
    }
    Ok(overrides)
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn a_burst_waits_for_a_reader_instead_of_dropping_messages() {
        let (queue, inbox) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let sender = Sender {
            queue,
            stopped: Arc::clone(&stopped),
        };
        let reader = std::thread::spawn(move || {
            for _ in 0..4 {
                inbox.recv().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        for n in 0..4 {
            sender.send_within(json!(n), Duration::from_secs(2));
        }
        reader.join().unwrap();
        assert!(!stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn a_client_that_stops_reading_is_given_up_on() {
        let (queue, _inbox) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let sender = Sender {
            queue,
            stopped: Arc::clone(&stopped),
        };
        sender.send_within(json!(1), Duration::from_millis(10));
        sender.send_within(json!(2), Duration::from_millis(10));
        assert!(stopped.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    #[test]
    fn a_prompt_another_process_took_first_is_not_sent() {
        let reply = stop_reply(false, "error", true);
        assert_eq!(reply["error"]["code"], -32000);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not sent")
        );
    }

    #[test]
    fn an_ordinary_turn_keeps_its_stop_reason() {
        assert_eq!(
            stop_reply(false, "replied", false)["result"]["stopReason"],
            "end_turn"
        );
        assert_eq!(
            stop_reply(true, "interrupted", false)["result"]["stopReason"],
            "cancelled"
        );
    }
}
