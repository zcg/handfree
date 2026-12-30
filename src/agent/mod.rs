//! The runtime: one loop that sends the conversation to the model, runs the tools it calls, and appends the
//! results; the model decides everything else, including what stays in its context.
//!
//! A run lives in a session directory with FreeHand's layout:
//!   prompt.md         system prompt, loaded at start
//!   config.json       runtime settings, loaded at start
//!   task.md           the task statement (first user message of a headless run)
//!   transcript.json   the items sent to the model, rewritten after every turn; an edited file replaces the
//!                     in-memory transcript before the next call (reverted, with the error shown, if the API rejects it)
//!   log/              journal.jsonl, harness.log, outputs/ (full tool outputs), result.md
//!   .state/           meta.json (counters, hashes), transcript.last_good.json, session.lock, last_error.txt
//! The call trace (calltrace.rs) is kept outside this tree, where the model does not look for what it removed.

pub mod failures;
pub mod inbox;
pub mod transcript;

use crate::auth::{self, AuthError};
use crate::calltrace::{Trace, trace_dir};
use crate::cancel;
use crate::compaction;
use crate::config::{Config, number, truthy};
use crate::home::{
    self, FileLock, append_line, local_time, now, read_json, sha256_hex, write_json,
};
use crate::hooks::SessionHooks;
use crate::platform;
use crate::pricing;
use crate::progress;
use crate::providers::{self, Exchange, ProviderKind, Request, SendError, http::NetError};
use crate::pyjson;
use crate::shellenv;
use failures::{ModelError, USAGE_LIMIT_CODE, error_detail, failure_text, image_input_error};
pub use inbox::Inbox;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The one version of the program. It is Cargo's, so `--version`, `doctor`, the session metadata, the ACP
/// handshake and the `User-Agent` cannot drift apart: there used to be a second hand-written string here that
/// said 0.1.1 while the binary said 0.1.0.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What every outgoing request carries in `User-Agent`: `handfree/<version>`. The requests and the on-disk
/// layout are FreeHand's, but a server log can tell which of the two programs made them. Without it ureq
/// announces itself as `ureq/<version>` and a gateway sees a bare HTTP library instead of the program.
pub const USER_AGENT: &str = concat!("handfree/", env!("CARGO_PKG_VERSION"));
const RETRY_DELAY_S: f64 = 0.2;
const CONNECTION_RETRY_DELAY_S: f64 = 5.0;
const LOCAL_REFUSED_TRIES: u32 = 3;
const WHOLE_OUTPUT_BYTES: u64 = 4_000_000;
pub const NO_RESULT: &str =
    "[harness] this tool call has no result: the agent process stopped before it returned";

/// A gate set once the turn's file snapshot is taken: no bash command runs before the state it could be undone to
/// is recorded, while a text-only reply does not have to wait for the snapshot to finish.
pub type ToolsGate = Arc<(Mutex<bool>, std::sync::Condvar)>;

/// What ends a turn early.
#[derive(Debug)]
pub enum Stop {
    /// The person interrupted (Ctrl-C).
    Cancelled,
    /// Another process owns this session: nothing was loaded or recorded.
    Busy(String),
    /// A model call failed for good.
    Model(ModelError),
    /// The credentials cannot be used without signing in again.
    NeedLogin(String),
}

impl From<ModelError> for Stop {
    fn from(err: ModelError) -> Stop {
        Stop::Model(err)
    }
}

/// A turn's end: its status ("done", "replied", "error", "stopped_max_turns", ...) and summary or reply.
pub struct Outcome {
    pub status: String,
    pub summary: String,
}

impl Outcome {
    fn new(status: &str, summary: impl Into<String>) -> Outcome {
        Outcome {
            status: status.to_string(),
            summary: summary.into(),
        }
    }
}

/// A display of what the agent does: model calls, streamed text, tools, edits, retries, log lines.
pub type Observer = Box<dyn FnMut(&str, &Value)>;

/// The parts of the agent a request in flight writes to.
struct Wire {
    trace: Trace,
    req: Option<i64>,
    summary: String,
    pending_summaries: Vec<String>,
    compacting: bool,
    turn: i64,
    observer: Option<Observer>,
    /// Anthropic: the exact request whose prompt cache was filled, its size in tokens, and when it began. Set only
    /// while tools run; a long command refreshes it with zero output so the next call reads the cache instead of
    /// writing the whole context again.
    cache_wire: Option<Value>,
    cache_tokens: i64,
    cache_t0: Option<Instant>,
}

impl Wire {
    fn observe(&mut self, kind: &str, data: Value) {
        if let Some(observer) = self.observer.as_mut() {
            observer(kind, &data);
        }
    }
}

impl Exchange for Wire {
    fn sending(&mut self, body: &Value, key: &str, cache_points: Option<&[usize]>) {
        self.req = Some(self.trace.request(body, key, self.turn, cache_points));
    }

    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), SendError> {
        if cancel::requested() {
            return Err(SendError::Cancelled);
        }
        if self.compacting {
            return Ok(());
        }
        if kind == "response.reasoning_summary_text.delta" {
            self.summary
                .push_str(data["delta"].as_str().unwrap_or_default());
        } else if kind == "response.reasoning_summary_part.done" && !self.summary.is_empty() {
            let summary = std::mem::take(&mut self.summary);
            let mut fields = Map::new();
            fields.insert("text".into(), json!(summary));
            self.trace.note(self.req, "summary", fields);
            // A failed attempt's thoughts must not reappear after reloading the conversation.
            self.pending_summaries
                .push(summary.chars().take(20000).collect());
        }
        self.observe("stream", json!({"event": kind, "data": data}));
        Ok(())
    }

    fn cancelled(&self) -> bool {
        cancel::requested()
    }

    fn remember_cache(&mut self, wire: Option<Value>, tokens: i64, started: Option<Instant>) {
        self.cache_wire = wire;
        self.cache_tokens = tokens;
        self.cache_t0 = started;
    }
}

/// The request a compaction sends: its own items, prompt and settings, the agent's transport and accounting.
/// A failed attempt on its way to a retry: how long to wait, why it failed, which attempt it was, the status a
/// request got (none when it never got one), the detail to show, the layer it failed in, and that layer's budget.
struct Retry<'a> {
    wait: f64,
    reason: &'a str,
    attempt: u32,
    status: Option<u16>,
    detail: &'a str,
    layer: &'a str,
    max_retries: Option<u32>,
}

struct SummaryRequest {
    cfg: Config,
    items: Vec<Value>,
    request_ends: Vec<usize>,
    /// The instructions this request carries: compaction's, or a suggestion's own.
    prompt: String,
}

pub struct Agent {
    pub h: PathBuf,
    log_dir: PathBuf,
    state_dir: PathBuf,
    out_dir: PathBuf,
    pub cfg: Config,
    pub prompt: String,
    pub items: Vec<Value>,
    /// `start()` has read the session's transcript and metadata; a failure before that has nothing to save.
    state_loaded: bool,
    /// Resolved once at start and on every model switch; image decisions read this, not models.json.
    capabilities: Option<crate::capabilities::ModelCapabilities>,
    transcript_sha: String,
    saved_len: usize,
    saved_bytes: usize,
    /// `saved_len` when this model call began: a mid-turn edit's tail starts here.
    step_len: Option<usize>,
    /// An edited transcript the API has not yet accepted.
    edited_pending: bool,
    /// Current-turn items outside the provisional edit, restored if the API rejects the edit.
    edit_tail: Vec<Value>,
    /// The estimated context after an edit, until a request reports usage.
    context_est: Option<i64>,
    /// Harness notes queued for the next turn.
    notes: Vec<String>,
    /// Messages the person typed while the turn runs, shared with the interface, which writes them and can take one
    /// back until the model has. A text-only message may go into a running steerable response at once.
    inbox: Option<Arc<Mutex<Inbox>>>,
    /// Set for a turn whose initial file snapshot is still being taken in the background (see Controller::turn).
    pub tools_gate: Option<ToolsGate>,
    /// Installed by an interface that can ask the person questions (`request_user_input`).
    pub user_input: Option<std::sync::Arc<crate::questions::Questions>>,
    /// Where a steerable call leaves the function that pushes a message into the response it is streaming.
    steer_slot: providers::SteerSlot,
    /// Set by an interface someone types into: only then is the WebSocket mode worth its cost.
    pub steerable: bool,
    /// The service refused WebSocket mode: HTTP for the rest of the session.
    ws_off: bool,
    pub meta: Map<String, Value>,
    wire: Wire,
    /// The Anthropic service refused the zero-output cache refresh (400/404/422): do not ask again this session.
    keepalive_off: bool,
    summary_request: Option<SummaryRequest>,
    request_ends: Vec<usize>,
    no_stream_options: bool,
    retry_waited: f64,
    pub hooks: Option<SessionHooks>,
    pub log_to_stderr: bool,
    pub login_hint: String,
    user: String,
    pub provider: ProviderKind,
}

fn user_name() -> String {
    platform::user_name()
}

fn int(v: &Value) -> i64 {
    number(v).unwrap_or(0.0) as i64
}

fn add_int(meta: &mut Map<String, Value>, key: &str, n: i64) {
    let cur = meta.get(key).map_or(0, int);
    meta.insert(key.into(), json!(cur + n));
}

fn add_float(meta: &mut Map<String, Value>, key: &str, x: f64) {
    let cur = meta.get(key).and_then(number).unwrap_or(0.0);
    meta.insert(key.into(), json!(cur + x));
}

fn retry_delay(attempt: u32) -> f64 {
    let jitter = 0.9
        + 0.2
            * (u32::from_str_radix(&home::random_hex(4), 16).unwrap_or(0) as f64 / u32::MAX as f64);
    RETRY_DELAY_S * 2f64.powi(attempt.min(32) as i32) * jitter
}

fn interrupted_problem() -> String {
    "the connection was cut before the reply was finished".into()
}

/// Why `cmd` must not run: it would end the very process the turn is running in.
///
/// A model that cannot replace a locked binary reaches for `taskkill`, `Stop-Process` or `pkill`, and the program
/// holding that binary is this one. The session then disappears with no message at all — no panic, no exit code a
/// person can see — which reads as the tool crashing for no reason. The refusal names the trade and the way out.
fn would_end_this_process(cmd: &str) -> Option<String> {
    let pid = std::process::id().to_string();
    let mut names = vec![env!("CARGO_PKG_NAME").to_string()];
    if let Some(stem) = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_lowercase()))
    {
        names.push(stem);
    }
    let stem = names.first().cloned().unwrap_or_default();
    // What `pkill -f` is matched against: this process's own command line.
    let cmdline = std::env::args()
        .map(|a| a.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    let words = shell_words(cmd);
    let is_ours = |word: &str| {
        let name = word
            .trim_matches(['"', '\'', ')', '('])
            .trim_end_matches(".exe");
        names.iter().any(|ours| ours == name)
    };
    let mut i = 0;
    while i < words.len() {
        let verb = words[i].as_str();
        if !matches!(
            verb,
            "taskkill" | "stop-process" | "pkill" | "killall" | "kill"
        ) {
            i += 1;
            continue;
        }
        let (mut name, mut ends_us, mut full) = (None::<String>, false, false);
        // `kill $(pidof handfree)` and `kill $(pgrep -f handfree)` name us inside a substitution.
        if matches!(verb, "kill" | "pkill" | "killall")
            && words
                .iter()
                .any(|w| w.contains("pidof") || w.contains("pgrep"))
            && words.iter().any(|w| is_ours(w))
        {
            ends_us = true;
        }
        let mut j = i + 1;
        while j < words.len() && !is_break(&words[j]) {
            let flag = words[j].trim_start_matches(['/', '-']);
            let next = words.get(j + 1).cloned().unwrap_or_default();
            match (verb, flag) {
                ("taskkill", "im") | ("stop-process", "name") => name = Some(next),
                ("taskkill", "fi") => {
                    // taskkill /F /FI "IMAGENAME eq handfree.exe" (or "PID eq <pid>")
                    let rest: Vec<&str> = words[j + 1..]
                        .iter()
                        .take_while(|w| !is_break(w))
                        .map(String::as_str)
                        .collect();
                    let has = |what: &str| rest.contains(&what);
                    if has("imagename")
                        && has("eq")
                        && let Some(candidate) = rest.last()
                    {
                        name = Some((*candidate).to_string());
                    }
                    if has("pid") && has("eq") && rest.contains(&pid.as_str()) {
                        ends_us = true;
                    }
                }
                ("kill", _) if words[j] == "0" => ends_us = true,
                ("taskkill", "pid") | ("stop-process", "id") => {
                    if next == pid {
                        ends_us = true;
                    }
                    j += 1;
                }
                ("pkill" | "killall", "f") => full = true,
                ("kill", _) if words[j] == pid => ends_us = true,
                ("pkill" | "killall" | "kill", _) if !words[j].starts_with('-') => {
                    // `pkill -f 'handfree web'` is one pattern, however the shell split it on the way in.
                    let rest: Vec<&str> = words[j..]
                        .iter()
                        .take_while(|w| !is_break(w))
                        .map(String::as_str)
                        .collect();
                    name.get_or_insert_with(|| rest.join(" "));
                    if verb == "kill" && words[j] == pid {
                        ends_us = true;
                    }
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        if let Some(name) = name {
            let name = name.trim_matches(['"', '\'']).trim_end_matches(".exe");
            // A pattern that matches every command line (pkill -f . / .*) takes this process with it.
            let broad = matches!(name, "." | ".*" | "^.*" | "^.*$" | ".*$");
            let named = names.iter().any(|n| n == name);
            if broad || (full && cmdline.contains(name)) || (!full && named) {
                ends_us = true;
            }
        }
        if ends_us {
            let other = if cfg!(windows) {
                "taskkill /F /PID <pid>"
            } else {
                "kill <pid>"
            };
            return Some(format!(
                "it would stop this very process (pid {pid}, image \"{stem}\"), which is running this turn — the session would end silently, mid-turn. To rebuild a binary that is in use, build into another target directory (`cargo test --target-dir target/verify`); to stop a different process, name its own pid (`{other}`). This one must be left alone."
            ));
        }
        i += 1;
    }
    None
}

/// A command split into words: lowercased, with the punctuation a shell leaves around them taken off.
fn shell_words(cmd: &str) -> Vec<String> {
    cmd.split_whitespace()
        .map(|w| {
            w.trim_matches(['(', ')', '"', '\'', ';', '&', '|', ','])
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// A word that ends one command and starts the next.
fn is_break(word: &str) -> bool {
    matches!(word, "&&" | "||" | ";" | "|" | "then" | "do")
}

/// Whether the ChatGPT sign-in signs a config's calls: only OpenAI's own address, and not when the config names a
/// key of its own. A gateway or a local server must never be sent the person's ChatGPT token.
pub fn signs_with_chatgpt(cfg: &Config) -> bool {
    if ProviderKind::of(cfg).ok() != Some(ProviderKind::Responses) {
        return false;
    }
    let mode = cfg.text_or("auth", "auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    let default = ProviderKind::Responses;
    if cfg
        .text_or("api_base", default.api_base())
        .trim_end_matches('/')
        != default.api_base()
    {
        return false;
    }
    if let Some(env) = cfg.text("api_key_env")
        && env != default.api_key_env()
        && auth::api_key(env).is_some()
    {
        return false;
    }
    auth::Store::new().has_login()
}

/// Models that take the Responses API's native Persistent reasoning mode.
pub const PERSISTENT_MODELS: [&str; 1] = ["gpt-6.3-astra"];
pub const PERSISTENT_UNAVAILABLE: &str =
    "Persistent requires a supported model and an OpenAI Responses API key.";
pub const DEADLINE_EXPIRED: &str = "The Persistent reasoning deadline expired.";

/// Native Persistent reasoning is available for GPT-6.3 Astra on OpenAI's own Responses API with an API key,
/// never through a gateway or a ChatGPT plan sign-in.
pub fn supports_persistent(cfg: &Config) -> bool {
    let api = ProviderKind::Responses;
    ProviderKind::of(cfg).ok() == Some(api)
        && PERSISTENT_MODELS.contains(&cfg.model().as_str())
        && !truthy(cfg.get("gateway"))
        && cfg
            .text_or("api_base", api.api_base())
            .trim_end_matches('/')
            == api.api_base()
        && matches!(cfg.text_or("auth", "auto").as_str(), "auto" | "api_key")
        && !signs_with_chatgpt(cfg)
}

/// The newest deadline item in a transcript, if any.
pub fn latest_deadline(items: &[Value]) -> Option<Value> {
    items
        .iter()
        .rev()
        .find(|it| it["type"] == "reasoning_deadline" && truthy(&it["deadline"]))
        .cloned()
}

/// The token a model list asks with, without a refresh: the ChatGPT sign-in where the plan signs this config,
/// else its key. Mirrors `Agent::credentials`, which is what the next request uses.
pub fn list_token_for(cfg: &Config) -> Result<Option<String>, String> {
    if signs_with_chatgpt(cfg) {
        return auth::Store::new()
            .access_token(false)
            .map(Some)
            .map_err(|e| e.to_string());
    }
    let mode = cfg.text_or("auth", "auto");
    if mode == "auto" || mode == "api_key" {
        let kind = ProviderKind::of(cfg).unwrap_or(ProviderKind::Responses);
        let Some(env) = crate::providers::key_env(cfg, kind) else {
            return Ok(None);
        };
        return auth::request_key(&env).map_err(|e| e.to_string());
    }
    Ok(None)
}

impl Agent {
    pub fn open(root: &Path) -> std::io::Result<Agent> {
        let log_dir = root.join("log");
        let state_dir = root.join(".state");
        let out_dir = log_dir.join("outputs");
        for d in [&log_dir, &state_dir, &out_dir] {
            fs::create_dir_all(d)?;
        }
        let meta = json!({
            "turn": 0, "t0": now(), "status": "running", "finish_summary": null, "model_calls": 0,
            "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0,
            "cost_usd": 0.0, "last_context_tokens": 0, "model_latency_s": 0.0, "throttle_waits": 0, "throttle_wait_s": 0.0,
            "tool_calls": 0, "bash_calls": 0, "patches": 0, "images": 0, "restarts": 0, "crashes": 0, "transcript_edits": 0,
            "config_reloads": 0, "prompt_reloads": 0, "src_hash": "", "transcript_sha": "", "version": VERSION,
            "cost_known": true, "session_id": home::uuid4_hex(), "auth": null,
        });
        Ok(Agent {
            h: root.to_path_buf(),
            log_dir,
            state_dir,
            out_dir,
            cfg: Config::defaults(),
            prompt: String::new(),
            items: Vec::new(),
            state_loaded: false,
            capabilities: None,
            transcript_sha: String::new(),
            saved_len: 0,
            saved_bytes: 0,
            step_len: None,
            edited_pending: false,
            edit_tail: Vec::new(),
            context_est: None,
            notes: Vec::new(),
            inbox: None,
            tools_gate: None,
            user_input: None,
            steer_slot: providers::SteerSlot::default(),
            steerable: false,
            ws_off: false,
            meta: meta.as_object().cloned().unwrap_or_default(),
            wire: Wire {
                trace: Trace::open(&trace_dir(root)),
                req: None,
                summary: String::new(),
                pending_summaries: Vec::new(),
                compacting: false,
                turn: 0,
                observer: None,
                cache_wire: None,
                cache_tokens: 0,
                cache_t0: None,
            },
            keepalive_off: false,
            summary_request: None,
            request_ends: Vec::new(),
            no_stream_options: false,
            retry_waited: 0.0,
            hooks: None,
            log_to_stderr: true,
            login_hint: "`handfree login`".into(),
            user: user_name(),
            provider: ProviderKind::Responses,
        })
    }

    pub fn set_observer(&mut self, observer: Observer) {
        self.wire.observer = Some(observer);
    }

    fn user_input_enabled(&self) -> bool {
        self.user_input.is_some() && self.cfg.flag("request_user_input", true)
    }

    pub fn tools(&self) -> Value {
        let mut tools = transcript::tool_specs(&self.user, self.cfg.text("shell"));
        if self.user_input_enabled()
            && let Some(list) = tools.as_array_mut()
        {
            list.push(crate::questions::spec());
        }
        tools
    }

    fn turn(&self) -> i64 {
        self.meta.get("turn").map_or(0, int)
    }

    fn set_turn(&mut self, turn: i64) {
        self.meta.insert("turn".into(), json!(turn));
        self.wire.turn = turn;
    }

    // ---- files ---------------------------------------------------------------------------------------------- //
    pub fn log(&mut self, msg: &str) {
        let line = format!("{} {msg}", local_time(now()).clock());
        let _ = append_line(&self.log_dir.join("harness.log"), &line);
        if self.log_to_stderr {
            eprintln!("{line}");
        }
        self.observe("log", json!({"message": msg}));
    }

    pub fn observe(&mut self, kind: &str, data: Value) {
        self.wire.observe(kind, data);
    }

    pub fn journal(&mut self, kind: &str, fields: Value) {
        let mut rec = Map::new();
        rec.insert("ts".into(), json!(pyjson::round(now(), 3)));
        rec.insert("turn".into(), json!(self.turn()));
        rec.insert("kind".into(), json!(kind));
        if let Value::Object(fields) = fields {
            rec.extend(fields);
        }
        let _ = append_line(
            &self.log_dir.join("journal.jsonl"),
            &pyjson::unicode(&Value::Object(rec)),
        );
    }

    /// The interface's inbox, written while a turn runs and shared with the thread that owns this agent.
    /// Adopt the interface's queue, and its steer slot with it.
    ///
    /// Takes the inbox lock briefly to clone the slot. Every caller runs this at setup, before a turn exists
    /// (`control.rs` when the session opens, `host.rs` on the turn thread's first line), so nothing can hold
    /// that lock here; do not call it from inside the queue or from a turn's observer.
    pub fn set_inbox(&mut self, inbox: Arc<Mutex<Inbox>>) {
        // The queue steers a running response through this slot; the call installs its hook there, so both
        // sides must be the same cell.
        self.steer_slot = inbox.lock().unwrap_or_else(|e| e.into_inner()).steer_slot();
        self.inbox = Some(inbox);
    }

    /// What the person queued while this turn ran, in delivery order; taken once.
    fn take_pending(&mut self) -> Vec<(String, Vec<inbox::QueuedImage>)> {
        self.inbox.as_ref().map_or_else(Vec::new, |inbox| {
            inbox.lock().unwrap_or_else(|e| e.into_inner()).take()
        })
    }

    /// Interactive, between turns: something the person shares without asking for a turn (`!command`'s output).
    /// Returns `Stop::Busy` while another process runs a turn of this session: its transcript is not this one's to
    /// write now.
    /// Append a user message; if the transcript is under a provisional edit, also keep it in the tail that a
    /// rejected edit puts back.
    fn append_user(&mut self, message: Value) -> Value {
        self.items.push(message.clone());
        if self.edited_pending {
            self.edit_tail.push(message.clone());
        }
        message
    }

    /// Drop the items from `cut` on, also from what a rejected edit would put back.
    pub fn cut_items(&mut self, cut: usize) {
        for item in self.items[cut..].iter().rev() {
            if self.edit_tail.last() == Some(item) {
                self.edit_tail.pop();
            }
        }
        self.items.truncate(cut);
    }

    pub fn add_user_context(&mut self, text: &str) -> Result<(), Stop> {
        // Unlocked, this save could land inside another process's turn and replace what that turn had written.
        let _lock = self.session_lock().map_err(Stop::Busy)?;
        self.sync();
        self.load_transcript_if_edited("between turns");
        let message = self
            .provider
            .user(vec![json!({"type": "input_text", "text": text})]);
        self.append_user(message);
        self.journal("user", json!({"text": text, "context_only": true}));
        self.save_transcript(true);
        if self.edited_pending {
            self.save_meta();
        }
        Ok(())
    }

    /// Messages a running response took in mid-turn: out of the inbox, into the journal where they went in.
    fn steered(&mut self, texts: &[String]) {
        if let Some(inbox) = &self.inbox {
            let mut inbox = inbox.lock().unwrap_or_else(|e| e.into_inner());
            for text in texts {
                inbox.steered(text);
            }
        }
        for text in texts {
            self.journal(
                "user",
                json!({"text": text, "queued": true, "steered": true}),
            );
            self.observe("delivered", json!({"text": text, "steered": true}));
        }
    }

    /// Put what the person queued while this turn ran into the transcript before the next model step, as
    /// FreeHand's inbox does: a user message, journaled `queued: true` so the export says it came mid-turn, and
    /// announced with a `delivered` event the interface shows. The images are written to the session now, one
    /// file per image as `start_turn` writes a message's own: a queued message that is taken back or never
    /// sent leaves no file behind, and the folder stays in step with the journal's image count.
    fn deliver_pending(&mut self) -> Vec<Value> {
        let pending = self.take_pending();
        let mut delivered = Vec::new();
        if pending.is_empty() {
            return delivered;
        }
        let caps = self.capabilities();
        for (text, images) in pending {
            let mut parts = vec![json!({"type": "input_text", "text": text.clone()})];
            for (_, data) in &images {
                let path = crate::export::store_image(&self.h, data);
                parts.push(caps.image_part(data, path.as_deref()));
            }
            let message = self.provider.user(parts);
            self.append_user(message.clone());
            delivered.push(message);
            self.journal(
                "user",
                json!({"text": text.clone(), "queued": true, "images": images.len()}),
            );
            self.observe("delivered", json!({"text": text, "images": images.len()}));
        }
        self.save_transcript(true);
        if self.edited_pending {
            self.save_meta();
        }
        delivered
    }

    pub fn load_config(&mut self) -> Result<(), String> {
        let p = self.h.join("config.json");
        let raw = match fs::read(&p) {
            Ok(raw) => raw,
            Err(_) => {
                write_json(&p, &Value::Object(crate::config::default_config())).unwrap_or_default()
            }
        };
        let parsed: Result<Map<String, Value>, String> = String::from_utf8(raw)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()))
            .and_then(|data| match data {
                Value::Object(data) => Ok(data),
                _ => Err("config.json must be a JSON object".into()),
            })
            .and_then(|data| {
                compaction::validate(data.get("compaction").unwrap_or(&Value::Null))?;
                if data
                    .get("progress_updates")
                    .is_some_and(|v| !v.is_boolean())
                {
                    return Err("progress_updates must be true or false".into());
                }
                Ok(data)
            });
        match parsed {
            Ok(data) => {
                let mut cfg = Config::defaults();
                cfg.update(&data);
                if !data.get("api_key_env").is_some_and(crate::config::truthy) {
                    // Not DEFAULT_CONFIG's OPENAI_API_KEY for a config that names none: key_env() decides, by
                    // the address.
                    cfg.set("api_key_env", Value::Null);
                }
                self.cfg = cfg;
                Ok(())
            }
            Err(e) => Err(format!(
                "{} is not valid ({e}); fix it before opening this session",
                p.display()
            )),
        }
    }

    pub fn load_prompt(&mut self) {
        let p = self.h.join("prompt.md");
        let raw = fs::read(&p).unwrap_or_else(|_| {
            let raw = b"You are a coding agent.\n".to_vec();
            let _ = fs::write(&p, &raw);
            raw
        });
        // The prompt names the transcript by its real path, an image in the words of the transcript's API, and
        // the shell the commands really run in.
        let shell = platform::shell_name(self.cfg.text("shell"));
        self.prompt = String::from_utf8_lossy(&raw)
            .replace(
                "{transcript_path}",
                &self.h.join("transcript.json").display().to_string(),
            )
            .replace("{image_part}", self.provider.image_part())
            .replace("{shell}", &shell);
        if self.user_input_enabled() {
            self.prompt = self
                .prompt
                .replace("Tool: bash.", "Tools: bash, request_user_input.");
        }
        if self.cfg.get("progress_updates") == &Value::Bool(true) {
            self.prompt.push_str(progress::PROMPT);
        }
        // Appended rather than a prompt.md placeholder: sessions made by an older build keep their prompt.md, and
        // must still learn what the model they are on now accepts.
        self.prompt.push_str(
            "

",
        );
        self.prompt.push_str(&self.capabilities().prompt_block());
    }

    /// Resolve the model's capabilities now: at start and after a model switch, not on every attachment.
    pub fn refresh_capabilities(&mut self) {
        self.capabilities = Some(crate::capabilities::resolve(&self.cfg));
    }

    /// What this session's model accepts, and what it must be told about it.
    pub fn capabilities(&self) -> crate::capabilities::ModelCapabilities {
        self.capabilities
            .clone()
            .unwrap_or_else(|| crate::capabilities::resolve(&self.cfg))
    }

    /// After a model change made outside `switch_api` (the browser's model setting), tell the next turn.
    pub fn announce_model_change(&mut self, previous: &str) {
        self.refresh_capabilities();
        let model = self.cfg.model();
        if previous == model {
            return;
        }
        let caps = self.capabilities();
        self.notes.push(format!(
            "[harness] the model is now {model} ({}). {}. The system prompt's <capabilities> block is current; images may be sent natively or kept as local files for bash.",
            caps.provider.name(),
            caps.summary()
        ));
        self.journal(
            "model_switch",
            json!({"from": previous, "to": model, "images": caps.images.label(), "video": caps.video.label()}),
        );
    }

    /// A harness note to the model where the API takes one.
    pub fn append_note(&mut self, text: &str) {
        let model = self.cfg.model();
        self.provider.add_note(&mut self.items, &model, text);
    }

    pub(crate) fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let text = std::mem::take(&mut self.notes).join("\n");
            self.append_note(&text);
        }
    }

    /// Gives tool calls left without a result (a crash mid-turn) an error result, so the next request is valid.
    pub fn repair_tool_pairs(&mut self) -> usize {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they returned; each got an error result. Re-run them if still needed."
            ));
            self.journal("tool_result_repair", json!({"added": added}));
            self.save_transcript(true);
            self.save_meta();
        }
        added
    }

    /// A response a safety classifier stopped ends the turn: none of it is kept or run, and it is not retried.
    fn handle_refusal(&mut self, resp: &Value) -> Option<String> {
        let mut details = resp.get("refusal").filter(|v| !v.is_null()).cloned();
        if details.is_none() {
            let refused = resp["output"].as_array().is_some_and(|out| {
                out.iter().any(|item| {
                    item["type"] == "message"
                        && item["content"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(|p| p["type"] == "refusal"))
                })
            });
            if refused {
                details = Some(json!({"type": "refusal"}));
            }
        }
        let details = details?;
        let category = details.get("category").filter(|c| truthy(c)).cloned();
        let blocks = resp["output"].as_array().map_or(0, Vec::len);
        self.journal(
            "refusal",
            json!({"details": details, "discarded_blocks": blocks}),
        );
        let mut fields = Map::new();
        fields.insert("category".into(), category.clone().unwrap_or(Value::Null));
        fields.insert("discarded_blocks".into(), json!(blocks));
        let req = self.wire.req;
        self.wire.trace.note(req, "refusal", fields);
        let cat = category.as_ref().map(|c| {
            c.as_str()
                .map_or_else(|| pyjson::default(c), str::to_string)
        });
        let model = self.cfg.model();
        self.log(&format!(
            "classifier refusal [{}] on {model}: stopped",
            cat.as_deref().unwrap_or("unknown")
        ));
        Some(format!(
            "the model's safety classifier declined this turn{}; nothing from that response was kept or run",
            cat.map(|c| format!(" ({c})")).unwrap_or_default()
        ))
    }

    pub fn save_transcript(&mut self, good: bool) {
        self.meta
            .insert("transcript_edit_pending".into(), json!(self.edited_pending));
        if self.edited_pending && !self.edit_tail.is_empty() {
            self.meta
                .insert("transcript_edit_tail".into(), json!(self.edit_tail));
        } else {
            self.meta.remove("transcript_edit_tail");
        }
        let path = self.h.join("transcript.json");
        let raw = match write_json(&path, &json!({"items": self.items})) {
            Ok(raw) => raw,
            Err(e) => {
                // Do not record a hash for a file that was not written: the next sync would compare against a lie.
                self.log(&format!("transcript not saved: {e}"));
                return;
            }
        };
        self.saved_bytes = raw.len();
        self.transcript_sha = sha256_hex(&raw);
        self.saved_len = self.items.len();
        self.meta
            .insert("transcript_sha".into(), json!(self.transcript_sha));
        // An edited transcript becomes "last good" only once the API has accepted it; a crashed turn never does.
        if good && !self.edited_pending {
            let _ = fs::copy(&path, self.state_dir.join("transcript.last_good.json"));
        }
    }

    /// Write the calls and each tool result to transcript.json before the next step runs. A process killed
    /// mid-turn then resumes knowing which calls ran; calls still without a result get one from repair_tool_pairs.
    /// good=false keeps this unaccepted state out of transcript.last_good.json.
    fn save_mid_turn(&mut self) {
        self.load_transcript_if_edited("mid-turn");
        self.save_transcript(false);
        // A stale transcript hash makes our own checkpoint look like an offline edit on resume.
        self.save_meta();
    }

    /// Adopts an edited transcript.json. Items appended since the file was written (this turn's output, when the
    /// edit happened mid-turn through bash) are kept after the edited items.
    pub fn load_transcript_if_edited(&mut self, when: &str) {
        let Ok(raw) = fs::read(self.h.join("transcript.json")) else {
            return;
        };
        let sha = sha256_hex(&raw);
        if sha == self.transcript_sha {
            return;
        }
        let start = if when == "mid-turn" {
            self.step_len.unwrap_or(self.saved_len)
        } else {
            self.saved_len
        };
        let mut tail: Vec<Value> = self
            .items
            .get(start..)
            .map(<[Value]>::to_vec)
            .unwrap_or_default();
        let parsed = String::from_utf8(raw.clone())
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|_| pyjson::decode_error(&t)))
            .and_then(|data| {
                let items = if data.is_object() {
                    data.get("items").cloned().ok_or("'items'")?
                } else {
                    data
                };
                match items {
                    Value::Array(list) if list.iter().all(Value::is_object) => Ok(list),
                    _ => Err("expected {\"items\": [ {...}, ... ]}".to_string()),
                }
            });
        let items = match parsed {
            Ok(items) => items,
            Err(e) => {
                self.notes.push(format!("[harness] transcript.json was edited but could not be loaded ({e}); the previous transcript is used."));
                self.transcript_sha = sha;
                return;
            }
        };
        let before = self.saved_len.min(self.items.len());
        let bytes_before = self.saved_bytes;
        let old: Vec<Value> = self.items[..before].to_vec();
        let viewed = if when != "between turns" {
            transcript::viewed_images(&old, &items)
        } else {
            None
        };
        let extra: Vec<Value> = items
            .get(before..)
            .map(<[Value]>::to_vec)
            .unwrap_or_default();
        let append_view = when == "mid-turn"
            && !extra.is_empty()
            && items.get(..before) == Some(old.as_slice())
            && extra.iter().all(transcript::image_message);
        let turn = self.turn();
        self.wire.trace.edit(turn, when, &old, &items);
        if !self.edited_pending {
            // Rejection discards the entire edit, including calls the editor kept. Only deduplicate the live view.
            self.edit_tail = tail.clone();
        }
        tail.retain(|item| !items.contains(item));
        let after_len = items.len();
        self.items = if append_view {
            self.items.iter().chain(extra.iter()).cloned().collect()
        } else {
            items.iter().chain(tail.iter()).cloned().collect()
        };
        self.transcript_sha = sha;
        if !append_view {
            // What the file now holds, so a second edit before the next save takes only items added after it.
            self.saved_len = after_len;
            self.saved_bytes = raw.len();
        }
        self.edited_pending = true;
        add_int(&mut self.meta, "transcript_edits", 1);
        let kept = if tail.is_empty() || append_view {
            String::new()
        } else {
            format!(
                "; the {} items of the current turn were appended after them",
                tail.len()
            )
        };
        self.notes.push(format!(
            "[harness] loaded your edited transcript.json ({before} -> {after_len} items{kept})."
        ));
        let t0 = self
            .context_est
            .filter(|t| *t != 0)
            .unwrap_or_else(|| self.meta.get("last_context_tokens").map_or(0, int));
        let (t1, i0, i1) = transcript::estimate_tokens(t0, &old, &items);
        self.context_est = t1;
        let t0v = if t0 != 0 { json!(t0) } else { Value::Null };
        self.journal(
            "transcript_edit",
            json!({"when": when, "items_before": before, "items_after": after_len, "tail": tail.len(),
                   "bytes_before": bytes_before, "bytes_after": raw.len(), "tokens_before": t0v, "tokens_after_est": t1,
                   "images_before": i0, "images_after": i1, "viewed": viewed}),
        );
        self.observe(
            "transcript_edit",
            json!({"when": when, "before": before, "after": after_len, "bytes_before": bytes_before,
                   "bytes_after": raw.len(), "tokens_before": t0v, "tokens_after_est": t1, "images_before": i0,
                   "images_after": i1, "viewed": viewed}),
        );
    }

    /// Re-read the counters another `Agent` on this session wrote (the turn runs one of its own), leaving the
    /// transcript alone: the footer's context and cost come from here, so they must not freeze at session open.
    pub fn reload_meta(&mut self) -> bool {
        let Some(Value::Object(meta)) = read_json(&self.state_dir.join("meta.json")).filter(truthy)
        else {
            return false;
        };
        for (k, v) in meta {
            self.meta.insert(k, v);
        }
        true
    }

    pub fn save_meta(&mut self) {
        let t0 = self.meta.get("t0").and_then(number).unwrap_or_else(now);
        self.meta
            .insert("elapsed_s".into(), json!(pyjson::round(now() - t0, 1)));
        let _ = write_json(
            &self.state_dir.join("meta.json"),
            &Value::Object(self.meta.clone()),
        );
    }

    /// The highest turn reached before a crash that happened after an output or journal write but before the
    /// counter was flushed. Used only when meta.json has no usable turn of its own.
    fn recover_turn(&self) -> i64 {
        let mut last = 0i64;
        if let Ok(entries) = fs::read_dir(&self.out_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // Output files are named tNNN_cK.txt (FreeHand's full-match pattern).
                let Some(rest) = name.strip_prefix('t') else {
                    continue;
                };
                let Some((turn, suffix)) = rest.split_once("_c") else {
                    continue;
                };
                let Some(calls) = suffix.strip_suffix(".txt") else {
                    continue;
                };
                if !calls.is_empty()
                    && calls.bytes().all(|b| b.is_ascii_digit())
                    && !turn.is_empty()
                    && turn.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(n) = turn.parse::<i64>()
                {
                    last = last.max(n);
                }
            }
        }
        // Read bytes, not a String: a crash can leave one line cut inside a multi-byte character, and the other
        // complete records still count (FreeHand catches the decode error per line).
        if let Ok(raw) = fs::read(self.log_dir.join("journal.jsonl")) {
            for line in raw.split(|b| *b == b'\n') {
                if let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(line)
                    && let Some(n) = rec.get("turn").and_then(Value::as_i64)
                    && n >= 0
                {
                    last = last.max(n);
                }
            }
        }
        last
    }

    /// Resumes after a restart; returns whether a previous state existed. The transcript is authoritative:
    /// a missing or corrupt meta.json must not throw away a valid conversation.
    pub fn load_state(&mut self) -> bool {
        self.load_state_inner().unwrap_or(false)
    }

    fn load_state_inner(&mut self) -> Result<bool, String> {
        let raw_meta = read_json(&self.state_dir.join("meta.json")).filter(truthy);
        let had_meta = matches!(raw_meta, Some(Value::Object(_)));
        let file_meta = match &raw_meta {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        // Check the file's own counters before merging the defaults Agent::open seeded (FreeHand #676): a missing
        // key is not the default 0.0 / true.
        let file_turn = file_meta
            .get("turn")
            .and_then(Value::as_i64)
            .filter(|n| *n >= 0);
        let file_has_cost = file_meta.contains_key("cost_usd");
        if let Some(Value::Object(meta)) = raw_meta {
            for (k, v) in meta {
                self.meta.insert(k, v);
            }
        }
        // A crash can leave an output or journal record before the counter was flushed. If meta.json had no usable
        // turn, recover it from those witnesses rather than restarting at zero (FreeHand #676).
        if file_turn.is_none() {
            let recovered = self.recover_turn();
            self.set_turn(recovered);
        }
        self.wire.turn = self.turn();
        self.edited_pending = self.meta.get("transcript_edit_pending").is_some_and(truthy);
        self.edit_tail = if self.edited_pending {
            self.meta
                .get("transcript_edit_tail")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let p = self.h.join("transcript.json");
        let parse_items = |raw: &[u8]| -> Option<Vec<Value>> {
            let data: Value = serde_json::from_slice(raw).ok()?;
            let items = if data.is_object() {
                data.get("items")?.clone()
            } else {
                data
            };
            let list = items.as_array()?;
            list.iter().all(Value::is_object).then(|| list.clone())
        };
        let last_good_path = self.state_dir.join("transcript.last_good.json");
        let last_good = || -> Option<Vec<Value>> {
            let raw = fs::read(&last_good_path).ok()?;
            parse_items(&raw)
        };
        let mut loaded_items = 0usize;
        // An offline edit leaves the counters behind. Start from the last accepted context so the usual
        // between-turn edit path can validate the change and keep the new user message on rejection.
        let saved_sha = file_meta
            .get("transcript_sha")
            .and_then(Value::as_str)
            .filter(|sha| !sha.is_empty())
            .map(str::to_string);
        let mut chosen = fs::read(&p);
        let mut chosen_sha: Option<String> = None;
        if let (Ok(raw), Some(saved)) = (&chosen, saved_sha.as_deref()) {
            let raw_sha = sha256_hex(raw);
            if saved != raw_sha
                && let Ok(good_raw) = fs::read(&last_good_path)
            {
                chosen_sha = Some(sha256_hex(&good_raw));
                chosen = Ok(good_raw);
            }
        }
        let chosen_bytes = chosen.as_ref().map(Vec::len).unwrap_or(0);
        match chosen {
            Ok(raw) => match parse_items(&raw) {
                // Without metadata, a valid but empty transcript may be what an old bug left behind. The last
                // good copy is the only other witness; use it rather than treat the conversation as gone.
                Some(items) if !had_meta && items.is_empty() => {
                    self.items = last_good().unwrap_or_default();
                    loaded_items = self.items.len();
                    self.transcript_sha = String::new();
                }
                Some(items) => {
                    loaded_items = items.len();
                    self.items = items;
                    self.transcript_sha = chosen_sha.unwrap_or_else(|| sha256_hex(&raw));
                }
                None => match last_good() {
                    Some(items) => {
                        loaded_items = items.len();
                        self.items = items;
                        self.transcript_sha = String::new();
                    }
                    None => {
                        return Err(
                            "transcript.json is not valid and no valid transcript.last_good.json exists"
                                .to_string(),
                        );
                    }
                },
            },
            // A transcript that disappeared while its metadata did too: the backup is the remaining copy.
            Err(_) if !had_meta => {
                self.items = last_good().unwrap_or_default();
                loaded_items = self.items.len();
                self.transcript_sha = String::new();
            }
            Err(_) => {}
        }
        self.saved_len = self.items.len();
        self.saved_bytes = chosen_bytes;
        // A resumed history with no cost counter is not free history. Missing spend is unknown, so a budget
        // must not be enforced from zero (FreeHand #676/#675).
        if !self.items.is_empty() && !file_has_cost {
            self.meta.insert("cost_known".into(), json!(false));
        }
        if !had_meta && loaded_items > 0 {
            self.notes.push(format!(
                "[harness] .state/meta.json was missing or unreadable; recovered {loaded_items} transcript item(s)."
            ));
        }
        Ok(had_meta || loaded_items > 0)
    }

    // ---- model ---------------------------------------------------------------------------------------------- //
    /// Whether the ChatGPT sign-in signs this config's calls: only OpenAI's own address, and not when the config
    /// names a key of its own. A gateway or a local server must never be sent the person's ChatGPT token.
    fn plan_signs(&self) -> bool {
        signs_with_chatgpt(&self.cfg)
    }

    /// The token a model list asks with, without a refresh: the ChatGPT sign-in where the plan signs this config,
    /// else its key. Mirror `credentials`, which is what the next request uses.
    pub fn list_token(&self) -> Result<Option<String>, String> {
        list_token_for(&self.cfg)
    }

    /// The secret for the next call and which credential it is: "chatgpt", "api_key" or "none".
    fn credentials(
        &self,
        force_refresh: bool,
    ) -> Result<(Option<String>, &'static str), AuthError> {
        if self.plan_signs() {
            return auth::Store::new()
                .access_token(force_refresh)
                .map(|t| (Some(t), "chatgpt"));
        }
        let mode = self.cfg.text_or("auth", "auto");
        #[allow(clippy::collapsible_if)] // a `||` is not allowed in a let chain
        if mode == "auto" || mode == "api_key" {
            if let Some(env) = crate::providers::key_env(&self.cfg, self.provider)
                && let Some(key) = auth::request_key(&env)?
            {
                return Ok((Some(key), "api_key"));
            }
        }
        Ok((None, "none"))
    }

    fn retry_limit(&self, key: &str, default: u32) -> u32 {
        match self.cfg.get(key) {
            Value::Null => default,
            v => number(v)
                .map_or(default as f64, |n| n.trunc())
                .clamp(0.0, 100.0) as u32,
        }
    }

    fn backoff(&mut self, failure: &Retry) -> Result<bool, Stop> {
        let Retry {
            wait,
            reason,
            attempt,
            status,
            detail,
            layer,
            max_retries,
        } = *failure;
        // An explicitly configured budget caps the waits, not the request time.
        if let Some(budget) = number(self.cfg.get("retry_budget_s"))
            && !self.cfg.get("retry_budget_s").is_null()
            && self.retry_waited + wait > budget
        {
            return Ok(false);
        }
        self.log(&format!(
            "model call failed ({reason}); retrying in {}s ({layer} retry {})",
            pyjson::fmt_g(wait),
            attempt + 1
        ));
        let detail: String = detail.chars().take(2000).collect();
        self.observe(
            "retry",
            json!({"reason": reason, "status": status, "wait_s": wait, "attempt": attempt + 1, "detail": detail,
                   "layer": layer, "max_retries": max_retries, "retry_at": now() + wait, "waiting_for_network": layer == "connection"}),
        );
        if !cancel::sleep(wait) {
            return Err(Stop::Cancelled);
        }
        self.retry_waited += wait;
        if status.is_some_and(|s| s == 429 || s >= 500) {
            add_int(&mut self.meta, "throttle_waits", 1);
            add_float(&mut self.meta, "throttle_wait_s", wait);
        }
        Ok(true)
    }

    fn outcome(&mut self, ok: bool, fields: Map<String, Value>) {
        if let Some(n) = self.wire.req {
            self.wire.trace.response(n, ok, fields);
        }
    }

    fn send_once(&mut self, token: Option<&str>, chatgpt: bool) -> Result<Value, SendError> {
        let t1 = now();
        self.wire.req = None;
        self.wire.summary.clear();
        self.wire.pending_summaries.clear();
        let tools = self.tools();
        let session_id = self
            .meta
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let session_started = self.meta.get("t0").and_then(number).unwrap_or_else(now);
        let opencode_session = providers::opencode_session_id(&session_id, session_started);
        let result = match self.summary_request.as_mut() {
            Some(s) => {
                let keepalive = truthy(s.cfg.get("cache_keepalive_s")) && !self.keepalive_off;
                let req = Request {
                    cfg: &s.cfg,
                    prompt: &s.prompt,
                    items: &s.items,
                    tools: &json!([]),
                    session_id: &session_id,
                    opencode_session: &opencode_session,
                    request_ends: &mut s.request_ends,
                    no_stream_options: &mut self.no_stream_options,
                    token,
                    chatgpt,
                    keepalive,
                };
                providers::send(self.provider, req, &mut self.wire)
            }
            None => self.send_main(token, chatgpt, &tools, &session_id, &opencode_session),
        };
        let latency = pyjson::round(now() - t1, 3);
        match result {
            Err(err) => {
                let (kind, status, code, error) = match &err {
                    SendError::Status { status, body, .. } => {
                        ("HTTPStatusError", json!(status), Value::Null, body.clone())
                    }
                    SendError::StreamFailure { code, body, .. } => {
                        ("StreamFailure", Value::Null, json!(code), body.clone())
                    }
                    SendError::Interrupted(m) => {
                        ("StreamInterrupted", Value::Null, Value::Null, m.clone())
                    }
                    SendError::Network(net) => {
                        ("URLError", Value::Null, Value::Null, net.detail.clone())
                    }
                    SendError::Unparseable(m) => {
                        ("JSONDecodeError", Value::Null, Value::Null, m.clone())
                    }
                    SendError::Fatal(m) => ("URLError", Value::Null, Value::Null, m.clone()),
                    SendError::WsFallback(m) => ("URLError", Value::Null, Value::Null, m.clone()),
                    SendError::Cancelled => ("Cancelled", Value::Null, Value::Null, String::new()),
                };
                let mut fields = Map::new();
                fields.insert("latency_s".into(), json!(latency));
                fields.insert("error_type".into(), json!(kind));
                fields.insert("status".into(), status);
                fields.insert("code".into(), code);
                fields.insert("error".into(), json!(error));
                self.outcome(false, fields);
                Err(err)
            }
            Ok(mut out) => {
                let latency_s = now() - t1;
                out["_latency_s"] = json!(latency_s);
                let mut fields = Map::new();
                fields.insert("latency_s".into(), json!(pyjson::round(latency_s, 3)));
                fields.insert("status".into(), out["status"].clone());
                fields.insert("output".into(), out["output"].clone());
                fields.insert("usage".into(), out["usage"].clone());
                for key in ["incomplete_details", "refusal", "stop_reason"] {
                    if truthy(&out[key]) {
                        fields.insert(key.into(), out[key].clone());
                    }
                }
                self.outcome(true, fields);
                for summary in std::mem::take(&mut self.wire.pending_summaries) {
                    self.journal("reasoning", json!({"text": summary}));
                }
                Ok(out)
            }
        }
    }

    /// One call of the conversation: over the WebSocket mode when it is worth it, else (or after it is refused) over
    /// HTTP with server-sent events.
    fn send_main(
        &mut self,
        token: Option<&str>,
        chatgpt: bool,
        tools: &Value,
        session_id: &str,
        opencode_session: &str,
    ) -> Result<Value, SendError> {
        if self.can_steer() {
            let keepalive = truthy(self.cfg.get("cache_keepalive_s")) && !self.keepalive_off;
            let (url, headers, body) = {
                let req = Request {
                    cfg: &self.cfg,
                    prompt: &self.prompt,
                    items: &self.items,
                    tools,
                    session_id,
                    opencode_session,
                    request_ends: &mut self.request_ends,
                    no_stream_options: &mut self.no_stream_options,
                    token,
                    chatgpt,
                    keepalive,
                };
                providers::responses::request_parts(&req, chatgpt)
            };
            self.wire.sending(&body, "input", None);
            match providers::responses::send_ws(
                &self.cfg,
                &url,
                &headers,
                &body,
                &mut self.wire,
                &self.steer_slot,
            ) {
                Err(SendError::WsFallback(detail)) => self.fallback_http(&detail),
                other => return other,
            }
        }
        let keepalive = truthy(self.cfg.get("cache_keepalive_s")) && !self.keepalive_off;
        let req = Request {
            cfg: &self.cfg,
            prompt: &self.prompt,
            items: &self.items,
            tools,
            session_id,
            opencode_session,
            request_ends: &mut self.request_ends,
            no_stream_options: &mut self.no_stream_options,
            token,
            chatgpt,
            keepalive,
        };
        providers::send(self.provider, req, &mut self.wire)
    }

    /// Whether this call goes over the WebSocket mode, where a message typed while the model works steers the
    /// running response instead of waiting for the next call.
    ///
    /// Only for an interface someone types into, and by default only where it exists: the GPT-6 family at OpenAI
    /// itself. `mid_turn_steering`: "auto", "on" or "off".
    fn can_steer(&self) -> bool {
        // A compaction request never steers: it has its own prompt and no one is typing into it.
        self.summary_request.is_none() && self.cfg.steer_available(self.steerable, self.ws_off)
    }
    /// The service refused the WebSocket mode (a firewall, an upgrade it will not do): HTTP for the session.
    fn fallback_http(&mut self, detail: &str) {
        self.ws_off = true;
        let message = "Falling back from WebSockets to HTTPS transport.";
        self.log(&format!("{message} {detail}"));
        self.observe(
            "transport_fallback",
            json!({"message": message, "detail": detail.chars().take(2000).collect::<String>()}),
        );
    }

    fn api_base(&self) -> String {
        self.cfg.text_or("api_base", "")
    }

    /// One request, retried at the request layer: 5xx without advice and connections that fail before a reply.
    fn send_request(
        &mut self,
        token: Option<&str>,
        chatgpt: bool,
    ) -> Result<Result<Value, SendError>, Stop> {
        let limit = self.retry_limit("request_max_retries", 4);
        let mut attempt = 0;
        loop {
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            match self.send_once(token, chatgpt) {
                Err(SendError::Status {
                    status,
                    body,
                    retry_after,
                }) if status >= 500 => {
                    let err = ModelError::new(status, body.clone());
                    if failures::non_retryable(err.code.as_deref())
                        || compaction::overflow(status, err.code.as_deref(), &body)
                        || attempt == limit
                    {
                        return Ok(Err(SendError::Status {
                            status,
                            body,
                            retry_after,
                        }));
                    }
                    let wait = retry_after.unwrap_or_else(|| retry_delay(attempt));
                    if !self.backoff(&Retry {
                        wait,
                        reason: &format!("HTTP {status}"),
                        attempt,
                        status: Some(status),
                        detail: &error_detail(&body),
                        layer: "request",
                        max_retries: Some(limit),
                    })? {
                        return Err(self.gave_up(Failure::Model(err), false).into());
                    }
                }
                Err(SendError::Fatal(message)) => {
                    return Err(Stop::Model(ModelError::new(0, message)));
                }
                Err(SendError::Network(net)) => {
                    if cancel::requested() {
                        return Err(Stop::Cancelled);
                    }
                    let local = net.kind == providers::http::NetKind::Refused
                        && failures::local_address(&self.api_base());
                    if local && attempt >= LOCAL_REFUSED_TRIES - 1 {
                        return Err(self.gave_up(Failure::Net(net), true).into());
                    }
                    if attempt == limit {
                        return Ok(Err(SendError::Network(net)));
                    }
                    let max = if local { limit.min(2) } else { limit };
                    // No socket to give is a machine-level condition that clears in seconds; the stream schedule
                    // (0.2 s, 0.4 s, 0.9 s ...) retried inside the window where it is still true.
                    let no_sockets = net.kind == providers::http::NetKind::LocalSockets;
                    let wait = if no_sockets {
                        (CONNECTION_RETRY_DELAY_S * 2f64.powi(attempt.min(3) as i32)).min(60.0)
                    } else {
                        retry_delay(attempt)
                    };
                    if !self.backoff(&Retry {
                        wait,
                        reason: &net.problem(),
                        attempt,
                        status: None,
                        detail: "",
                        layer: "request",
                        max_retries: Some(max),
                    })? {
                        return Err(self.gave_up(Failure::Net(net), false).into());
                    }
                }
                Err(SendError::WsFallback(m)) => return Err(ModelError::new(0, m).into()),
                Err(SendError::Cancelled) => return Err(Stop::Cancelled),
                other => return Ok(other),
            }
            attempt += 1;
        }
    }

    fn gave_up(&mut self, last: Failure, local: bool) -> ModelError {
        let mut err = match last {
            Failure::Model(e) => ModelError::new(e.status, e.body),
            _ if local => {
                let base = self.api_base();
                let rest = base.split_once("://").map_or(base.as_str(), |(_, r)| r);
                let netloc = rest.split('/').next().unwrap_or("");
                ModelError::new(
                    0,
                    format!(
                        "nothing is listening at {netloc} (the connection was refused). That address is on this machine: start the server there (a gateway such as LiteLLM, or Ollama), or point api_base at the right port. Not retried for longer, because waiting does not start a server"
                    ),
                )
            }
            Failure::Net(net) => ModelError::new(0, net.problem()),
            Failure::Interrupted(problem) => ModelError::new(0, problem),
            Failure::SignIn(message) => ModelError::new(0, message),
        };
        err.retried_s = self.retry_waited;
        self.log(&format!(
            "model call failed after retrying for {:.0}s: {err}",
            self.retry_waited
        ));
        err
    }

    /// One model call with every retry the failure allows; the normalized response, or why there is none.
    pub fn call_model(&mut self) -> Result<Value, Stop> {
        let persistent = self.cfg.text("reasoning_effort") == Some("persistent");
        if persistent && !supports_persistent(&self.cfg) {
            return Err(Stop::Model(ModelError::new(0, PERSISTENT_UNAVAILABLE)));
        }
        let (mut refreshed, mut force_refresh) = (false, false);
        let (mut unreadable, mut retries, mut connection_retries) = (0, 0u32, 0u32);
        let limit = self.retry_limit("stream_max_retries", 5);
        self.retry_waited = 0.0;
        let mut last: Failure;
        loop {
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            let (token, kind) = match self.credentials(force_refresh) {
                Ok(credentials) => credentials,
                Err(AuthError::NeedLogin(message)) => return Err(Stop::NeedLogin(message)),
                Err(AuthError::Failed(message)) => {
                    let reason = format!("sign-in refresh: {message}");
                    if retries >= limit
                        || !self.backoff(&Retry {
                            wait: retry_delay(retries),
                            reason: &reason,
                            attempt: retries,
                            status: None,
                            detail: "",
                            layer: "stream",
                            max_retries: Some(limit),
                        })?
                    {
                        return Err(self.gave_up(Failure::SignIn(message), false).into());
                    }
                    retries += 1;
                    continue;
                }
            };
            if persistent && kind != "api_key" {
                return Err(Stop::Model(ModelError::new(0, PERSISTENT_UNAVAILABLE)));
            }
            force_refresh = false;
            self.meta.insert("auth".into(), json!(kind));
            let (mut retry_after, mut status, mut detail): (Option<f64>, Option<u16>, String) =
                (None, None, String::new());
            let reason: String;
            match self.send_request(token.as_deref(), kind == "chatgpt")? {
                Ok(resp) => return Ok(resp),
                Err(SendError::Unparseable(e)) => {
                    unreadable += 1;
                    let err = ModelError::new(
                        200,
                        format!("the API returned a response that could not be parsed ({e})"),
                    );
                    if unreadable > 1 {
                        return Err(err.into());
                    }
                    last = Failure::Model(err);
                    reason = "the response could not be read".into();
                    status = Some(200);
                }
                Err(SendError::Status {
                    status: code,
                    body,
                    retry_after: after,
                }) => {
                    let err = ModelError::new(code, body.clone());
                    if code == 401 && kind == "chatgpt" && !refreshed {
                        refreshed = true;
                        force_refresh = true;
                        continue;
                    }
                    if failures::non_retryable(err.code.as_deref())
                        || compaction::overflow(code, err.code.as_deref(), &body)
                    {
                        return Err(err.into());
                    }
                    // HTTP 5xx has already used its request retries; only server advice permits another batch.
                    let rate_limit = matches!(
                        err.code.as_deref(),
                        Some("rate_limit_exceeded" | "rate_limit_error")
                    );
                    let retryable = matches!(code, 408 | 409)
                        || (code == 429 && rate_limit)
                        || ((code == 429 || code >= 500) && after.is_some());
                    if !retryable {
                        return Err(self.gave_up(Failure::Model(err), false).into());
                    }
                    last = Failure::Model(err);
                    retry_after = after;
                    status = Some(code);
                    reason = format!("HTTP {code}");
                    detail = error_detail(&body);
                }
                Err(SendError::StreamFailure {
                    code,
                    body,
                    retry_after: after,
                }) => {
                    let err = ModelError::new(
                        if code.as_deref() == Some(USAGE_LIMIT_CODE) {
                            429
                        } else {
                            200
                        },
                        body.clone(),
                    );
                    if failures::non_retryable(code.as_deref())
                        || image_input_error(&body)
                        || compaction::overflow(err.status, code.as_deref(), &body)
                    {
                        return Err(err.into());
                    }
                    if matches!(
                        code.as_deref(),
                        Some("server_overloaded" | "policy_capacity_unavailable")
                    ) && after.is_none()
                    {
                        return Err(err.into());
                    }
                    retry_after = after;
                    status = Some(err.status);
                    reason = format!("the stream failed ({})", code.as_deref().unwrap_or("None"));
                    detail = error_detail(&body);
                    last = Failure::Model(err);
                }
                Err(SendError::Interrupted(message)) => {
                    // A stream that only carried keep-alives failed as a timeout, and says so; anything else was
                    // cut, and the specific detail stays in the retry line.
                    let stalled = message.starts_with("the service did not answer in time");
                    reason = if stalled {
                        message.clone()
                    } else {
                        interrupted_problem()
                    };
                    detail = message.clone();
                    last = Failure::Interrupted(if stalled {
                        message
                    } else {
                        interrupted_problem()
                    });
                }
                Err(SendError::Network(net)) => {
                    reason = net.problem();
                    if net.kind == providers::http::NetKind::Refused
                        && failures::local_address(&self.api_base())
                    {
                        return Err(self.gave_up(Failure::Net(net), true).into());
                    }
                    // A lost network can come back without a new turn; timeouts keep the bounded stream budget.
                    let unbounded = self.cfg.flag("unbounded_connection_retries", true);
                    if net.connection_failure() && unbounded {
                        let wait = (CONNECTION_RETRY_DELAY_S
                            * 2f64.powi(connection_retries.min(4) as i32))
                        .min(60.0);
                        let problem = reason.clone();
                        last = Failure::Net(net);
                        if !self.backoff(&Retry {
                            wait,
                            reason: &problem,
                            attempt: connection_retries,
                            status: None,
                            detail: &problem,
                            layer: "connection",
                            max_retries: None,
                        })? {
                            break;
                        }
                        connection_retries += 1;
                        continue;
                    }
                    if net.kind == providers::http::NetKind::LocalSockets {
                        // Nothing reached the service, and the reason is this machine: wait long enough for
                        // whatever is holding the sockets to let go, instead of burning the budget in two seconds.
                        // The reason was set at the top of this arm, and it is the same string.
                        last = Failure::Net(net);
                        if !self.backoff(&Retry {
                            wait: (CONNECTION_RETRY_DELAY_S * 2f64.powi(retries.min(3) as i32))
                                .min(60.0),
                            reason: &reason,
                            attempt: retries,
                            status: None,
                            detail: "",
                            layer: "sockets",
                            max_retries: Some(limit),
                        })? {
                            break;
                        }
                        retries += 1;
                        continue;
                    }
                    last = Failure::Net(net);
                }
                Err(SendError::Fatal(m)) => return Err(ModelError::new(0, m).into()),
                Err(SendError::WsFallback(m)) => return Err(ModelError::new(0, m).into()),
                Err(SendError::Cancelled) => return Err(Stop::Cancelled),
            }
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            if retries >= limit {
                break;
            }
            let wait = retry_after.unwrap_or_else(|| retry_delay(retries));
            if !self.backoff(&Retry {
                wait,
                reason: &reason,
                attempt: retries,
                status,
                detail: &detail,
                layer: "stream",
                max_retries: Some(limit),
            })? {
                break;
            }
            retries += 1;
        }
        Err(self.gave_up(last, false).into())
    }

    pub fn failure_text(&self, err: &ModelError) -> String {
        let env = crate::providers::key_env(&self.cfg, self.provider).unwrap_or_default();
        let chatgpt = self.meta.get("auth").and_then(Value::as_str) == Some("chatgpt");
        failure_text(
            err,
            &self.api_base(),
            &self.cfg.model(),
            chatgpt,
            &env,
            &self.login_hint,
        )
    }

    fn account(&mut self, resp: &Value) {
        self.account_with(resp, false);
    }

    /// Counts one response's usage. `keepalive` is a zero-output cache refresh made while a command runs: it is
    /// paid for and counted toward the session total, but it is not a model call (it does not move the model-call
    /// counter, the context size or the journal's `model_call`).
    fn account_with(&mut self, resp: &Value, keepalive: bool) {
        let u = &resp["usage"];
        let inp = int(&u["input_tokens"]);
        let cached = int(&u["input_tokens_details"]["cached_tokens"]);
        let written = int(&u["input_tokens_details"]["cache_write_tokens"]);
        let out = int(&u["output_tokens"]);
        let reasoning = int(&u["output_tokens_details"]["reasoning_tokens"]);
        let priced = self.cfg.model();
        // OpenRouter reports a bring-your-own-key total separately (`byok_cost_usd` = router fee + upstream cost);
        // it beats the price table unless the session configured its own price.
        let byok = u.get("byok_cost_usd").is_some();
        let reported_cost = if byok {
            u["byok_cost_usd"].as_f64()
        } else {
            u["cost_usd"].as_f64()
        };
        let table = !byok || reported_cost.is_none();
        let (cost, has_cost) = match pricing::rates_for_lookup(&self.cfg, table, byok) {
            Some(rates) => (pricing::cost(&rates, inp, cached, written, out), true),
            None => match reported_cost {
                Some(reported) => (reported, true),
                None => {
                    self.meta.insert("cost_known".into(), json!(false));
                    (0.0, false)
                }
            },
        };
        let cache_tokens = self.wire.cache_tokens;
        let hit = keepalive && cached >= cache_tokens && written == 0 && out == 0;
        if keepalive && !hit {
            // Even a partial rewrite can cost more than many reads. Don't pay for another one.
            self.wire.cache_wire = None;
        }
        {
            let m = &mut self.meta;
            if !keepalive {
                add_int(m, "model_calls", 1);
            }
            add_int(m, "input_tokens", inp);
            add_int(m, "cached_tokens", cached);
            add_int(m, "cache_write_tokens", written);
            add_int(m, "output_tokens", out);
            add_int(m, "reasoning_tokens", reasoning);
            let total = m.get("cost_usd").and_then(number).unwrap_or(0.0) + cost;
            m.insert("cost_usd".into(), json!(pyjson::round(total, 6)));
            if keepalive {
                add_int(m, "cache_keepalives", 1);
                let kcost = m
                    .get("cache_keepalive_cost_usd")
                    .and_then(number)
                    .unwrap_or(0.0)
                    + cost;
                m.insert(
                    "cache_keepalive_cost_usd".into(),
                    json!(pyjson::round(kcost, 6)),
                );
            }
        }
        if keepalive {
            self.journal(
                "cache_keepalive",
                json!({"ok": true, "hit": hit, "input_tokens": inp, "cached_tokens": cached,
                       "cache_write_tokens": written, "output_tokens": out,
                       "cost_usd": if has_cost { json!(pyjson::round(cost, 6)) } else { Value::Null }}),
            );
            return;
        }
        let latency = resp["_latency_s"].as_f64().unwrap_or(0.0);
        {
            let m = &mut self.meta;
            m.insert("last_context_tokens".into(), json!(inp));
            let total_latency = m.get("model_latency_s").and_then(number).unwrap_or(0.0) + latency;
            m.insert(
                "model_latency_s".into(),
                json!(pyjson::round(total_latency, 1)),
            );
        }
        self.context_est = None;
        let mut fields = Map::new();
        fields.insert("request".into(), json!(self.wire.req));
        fields.insert("model".into(), resp["model"].clone());
        fields.insert("request_model".into(), json!(priced));
        if self.wire.compacting {
            fields.insert("purpose".into(), json!("compaction"));
        }
        for (k, v) in [
            ("status", resp["status"].clone()),
            ("input_tokens", json!(inp)),
            ("cached_tokens", json!(cached)),
            ("cache_write_tokens", json!(written)),
            ("output_tokens", json!(out)),
            ("reasoning_tokens", json!(reasoning)),
            (
                "cost_usd",
                if has_cost {
                    json!(pyjson::round(cost, 6))
                } else {
                    Value::Null
                },
            ),
            ("latency_s", json!(pyjson::round(latency, 1))),
            ("incomplete", resp["incomplete_details"].clone()),
        ] {
            fields.insert(k.into(), v);
        }
        self.journal("model_call", Value::Object(fields));
    }

    fn compaction_event(&mut self, kind: &str, fields: Value) {
        self.journal(kind, fields.clone());
        self.observe(kind, fields);
    }

    fn request_fingerprint(&self) -> String {
        compaction::request_fingerprint(&self.cfg, self.provider, &self.prompt, &self.tools())
    }

    fn context_tokens(&self) -> i64 {
        let baseline = self
            .meta
            .get("compaction_usage")
            .cloned()
            .unwrap_or(Value::Null);
        compaction::context_tokens(
            &baseline,
            &self.items,
            &self.request_fingerprint(),
            &self.prompt,
            &self.tools(),
        )
    }

    /// Replaces older context with a summary when it passes the threshold (or, forced, after an overflow).
    fn compact_context(&mut self, force: bool) -> Result<bool, Stop> {
        let opts = compaction::settings(&self.cfg);
        let before = self.context_tokens();
        // Off, compaction is still a last resort at the window's edge: a turn that overflows is lost anyway, and a
        // model that keeps its own context short never gets there. The person's start point is for opting in.
        let limit = if opts.enabled {
            compaction::threshold(&self.cfg, &opts)
        } else {
            let mut fallback = opts.clone();
            fallback.threshold_tokens = None;
            compaction::threshold(&self.cfg, &fallback)
        };
        if !force && limit.is_none_or(|l| before <= l) {
            return Ok(false);
        }
        let Some(prepared) = compaction::prepare(&self.items, opts.keep_recent_tokens) else {
            return Ok(false);
        };
        if cancel::requested() {
            return Err(Stop::Cancelled);
        }
        let original = self.items.clone();
        let deadline = if self.cfg.text("reasoning_effort") == Some("persistent") {
            latest_deadline(&original)
        } else {
            None
        };
        let original_cfg = self.cfg.clone();
        let last_context = self
            .meta
            .get("last_context_tokens")
            .cloned()
            .unwrap_or(json!(0));
        let context_est = self.context_est;
        let original_sha = self.transcript_sha.clone();
        let reason = if force {
            "overflow"
        } else if opts.enabled {
            "threshold"
        } else {
            "fallback"
        };
        self.observe(
            "compaction_start",
            json!({"tokens_before": before, "reason": reason}),
        );
        self.wire.compacting = true;
        let result = self.summarize(&prepared, &original_cfg, &last_context, context_est);
        self.wire.compacting = false;
        self.summary_request = None;
        self.meta.insert("last_context_tokens".into(), last_context);
        self.context_est = context_est;
        self.save_meta();
        // The error stays out of the model's context; the original history remains authoritative.
        let summary = match result {
            Ok(summary) => summary,
            Err(SummaryFailure::Stop(Stop::Cancelled)) => return Err(Stop::Cancelled),
            Err(SummaryFailure::Stop(Stop::Model(err))) => {
                let error = self.failure_text(&err);
                self.compaction_event("compaction_failed", json!({"error": error}));
                return Ok(false);
            }
            Err(
                SummaryFailure::Stop(Stop::Busy(error))
                | SummaryFailure::Stop(Stop::NeedLogin(error))
                | SummaryFailure::Unusable(error),
            ) => {
                self.compaction_event("compaction_failed", json!({"error": error}));
                return Ok(false);
            }
        };
        if cancel::requested() {
            return Err(Stop::Cancelled);
        }
        let text = format!("{}{summary}{}", compaction::PREFIX, compaction::SUFFIX);
        let mut kept = prepared.kept.clone();
        if self.provider == ProviderKind::Anthropic {
            // Thinking is bound to the old prefix. Strip it only on copies: the archive and rollback need the
            // original transcript untouched.
            self.provider.strip_reasoning(&mut kept);
        }
        let mut replacement = vec![self.provider.user_text(&text)];
        if let Some(deadline) = deadline
            && !kept.contains(&deadline)
        {
            replacement.push(deadline);
        }
        replacement.extend(kept);
        if summary.is_empty()
            || compaction::estimate_items(&replacement) >= compaction::estimate_items(&original)
        {
            self.compaction_event(
                "compaction_failed",
                json!({"error": "the summary would not reduce the context"}),
            );
            return Ok(false);
        }
        // A concurrent transcript edit wins over the summary of the old version.
        self.load_transcript_if_edited("before the call");
        if self.transcript_sha != original_sha {
            self.compaction_event(
                "compaction_failed",
                json!({"error": "the transcript changed while summarizing; kept the edit"}),
            );
            return Ok(false);
        }
        let archive = self.out_dir.join(format!(
            "compaction-{:04}-{}.json",
            self.turn(),
            &home::uuid4_hex()[..8]
        ));
        let _ = write_json(&archive, &json!({"items": original}));
        let turn = self.turn();
        self.wire
            .trace
            .edit(turn, "compaction", &original, &replacement);
        let new_items = replacement.len();
        self.items = replacement;
        self.request_ends.clear();
        self.meta.shift_remove("compaction_usage");
        self.context_est = Some(self.context_tokens());
        self.edited_pending = true;
        self.save_transcript(true);
        self.save_meta();
        self.compaction_event(
            "compaction",
            json!({"tokens_before": before, "estimated_tokens_after": self.context_est, "old_items": original.len(),
                   "new_items": new_items, "archive": archive.display().to_string(), "reason": reason,
                   "fallback": !opts.enabled}),
        );
        Ok(true)
    }

    fn summarize(
        &mut self,
        prepared: &compaction::Prepared,
        original_cfg: &Config,
        last_context: &Value,
        context_est: Option<i64>,
    ) -> Result<String, SummaryFailure> {
        let mut tasks = vec![(prepared.history.clone(), prepared.previous.clone(), false)];
        if !prepared.prefix.is_empty() {
            tasks.push((prepared.prefix.clone(), String::new(), true));
        }
        let mut parts = Vec::new();
        for (messages, previous, split) in tasks {
            if messages.is_empty() && previous.is_empty() {
                continue;
            }
            // A split summary can have spent the budget on its first part (FreeHand #675).
            if let Some(stop) = self.max_cost_reached() {
                return Err(SummaryFailure::Unusable(stop.summary));
            }
            let content = compaction::prompt(&messages, self.provider, &previous, split);
            let items = vec![self.provider.user_text(&content)];
            let mut cap = original_cfg
                .number("max_output_tokens")
                .map_or(16384, |n| n as i64);
            if let Some(window) = original_cfg.number("context_window") {
                cap = cap.min(
                    window as i64
                        - compaction::estimate_items(&items)
                        - compaction::estimate(&json!(compaction::SYSTEM))
                        - 1024,
                );
            }
            if cap < 256 {
                return Err(SummaryFailure::Unusable(
                    "not enough context space to generate a summary".into(),
                ));
            }
            let mut extra = original_cfg
                .get("request_extra")
                .as_object()
                .cloned()
                .unwrap_or_default();
            for key in [
                "tools",
                "tool_choice",
                "parallel_tool_calls",
                "messages",
                "input",
                "system",
                "instructions",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "response_format",
                "text",
            ] {
                extra.shift_remove(key);
            }
            let mut cfg = original_cfg.clone();
            cfg.set("max_output_tokens", json!(cap));
            cfg.set("mid_turn_steering", json!("off"));
            cfg.set("parallel_tool_calls", json!(true));
            cfg.set("request_extra", Value::Object(extra));
            self.summary_request = Some(SummaryRequest {
                cfg,
                items,
                request_ends: Vec::new(),
                prompt: compaction::SYSTEM.into(),
            });
            let resp = self.call_model().map_err(SummaryFailure::Stop)?;
            self.account(&resp);
            self.meta
                .insert("last_context_tokens".into(), last_context.clone());
            self.context_est = context_est;
            let digest = self.provider.digest(&resp, false);
            let refused = truthy(&resp["refusal"])
                || resp["stop_reason"] == "refusal"
                || resp["output"].as_array().is_some_and(|out| {
                    out.iter().any(|item| {
                        item["content"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(|p| p["type"] == "refusal"))
                    })
                });
            if resp["status"] != "completed"
                || !digest.calls.is_empty()
                || digest.text.trim().is_empty()
                || refused
            {
                return Err(SummaryFailure::Unusable(
                    "the summary was empty, incomplete, refused, or contained tool calls".into(),
                ));
            }
            parts.push(format!(
                "{}{}",
                if split {
                    "## Current Task (Early Messages)\n"
                } else {
                    ""
                },
                digest.text.trim()
            ));
        }
        Ok(parts.join("\n\n"))
    }

    /// One call outside the turn: this prompt and one user message, no tools, nothing of the session's transcript
    /// touched. Used for the next-question suggestion, which must never be billed twice or leak into the history.
    pub fn one_shot(&mut self, prompt: &str, text: &str) -> Result<String, String> {
        let items = vec![self.provider.user_text(text)];
        let mut cfg = self.cfg.clone();
        cfg.set("max_output_tokens", json!(512));
        cfg.set("mid_turn_steering", json!("off"));
        cfg.set("parallel_tool_calls", json!(true));
        cfg.set("reasoning_effort", json!("low"));
        cfg.set("status_line", json!(false));
        cfg.set("progress_updates", json!(false));
        let mut extra = cfg
            .get("request_extra")
            .as_object()
            .cloned()
            .unwrap_or_default();
        for key in [
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "messages",
            "input",
            "system",
            "instructions",
            "max_tokens",
            "max_completion_tokens",
            "max_output_tokens",
            "response_format",
            "text",
        ] {
            extra.shift_remove(key);
        }
        cfg.set("request_extra", Value::Object(extra));
        self.summary_request = Some(SummaryRequest {
            cfg,
            items,
            request_ends: Vec::new(),
            prompt: prompt.to_string(),
        });
        let answer = self.call_model();
        self.summary_request = None;
        let resp = answer.map_err(|e| format!("{e:?}"))?;
        let digest = self.provider.digest(&resp, false);
        if resp["status"] != "completed" || !digest.calls.is_empty() {
            return Err("the model did not answer with text".into());
        }
        Ok(digest.text)
    }

    // ---- tools ---------------------------------------------------------------------------------------------- //
    fn out_path(&self, k: usize) -> PathBuf {
        self.out_dir.join(format!("t{:03}_c{k}.txt", self.turn()))
    }

    /// Most bash calls from one model response that run at the same time: `tool_concurrency` (default 1, serial),
    /// capped at 16 so a very large setting cannot start a process per core; 1 or less runs every call in order.
    fn tool_concurrency(&self) -> usize {
        let value = self.cfg.get("tool_concurrency");
        let n = if truthy(value) {
            number(value).unwrap_or(1.0).trunc()
        } else {
            1.0
        };
        if n <= 1.0 { 1 } else { (n as usize).min(16) }
    }

    /// Prepares one call of a parallel batch on the main thread: parses its arguments, runs the pre-command checks,
    /// and gathers a BashJob when it is a bash call that should run on a worker.
    fn prepare_parallel_call(&mut self, call: &providers::ToolCall, k: usize) -> ParallelCall {
        let name = call.name();
        let raw_args = if call.arguments.is_empty() {
            "{}"
        } else {
            call.arguments.as_str()
        };
        let (args, mut result) = match serde_json::from_str::<Value>(raw_args) {
            Ok(args) => {
                let invalid = call
                    .invalid
                    .clone()
                    .or_else(|| transcript::invalid_arguments(&name, &args));
                (args, invalid)
            }
            Err(_) => (
                json!({}),
                Some(format!(
                    "{name}: arguments are not valid JSON ({})",
                    pyjson::decode_error(raw_args)
                )),
            ),
        };
        add_int(&mut self.meta, "tool_calls", 1);
        let output_path =
            (name == "bash" && result.is_none()).then(|| self.out_path(k).display().to_string());
        let mut immediate = result.take();
        let mut refused = None;
        let mut job = None;
        if immediate.is_none() {
            if name == "bash" {
                match self.prepare_bash(&args, k) {
                    PrepareBash::Job(prepared) => job = Some(prepared),
                    PrepareBash::Immediate(text) => immediate = Some(text),
                    PrepareBash::Refused(why) => {
                        refused = Some(why.clone());
                        immediate = Some(format!("bash: not run — {why}"));
                    }
                }
            } else if name == "request_user_input" && self.user_input_enabled() {
                let Some(questions) = self.user_input.clone() else {
                    unreachable!("enabled implies installed");
                };
                let cancelled = || cancel::requested();
                match questions.ask(&args, &cancelled) {
                    Ok(text) => {
                        self.journal("tool_result", json!({"tool": name, "result": text}));
                        immediate = Some(text);
                    }
                    Err(e) if e == "cancelled" => {
                        immediate = Some("[cancelled]".into());
                    }
                    Err(e) => {
                        immediate = Some(format!("{name}: the tool call failed (ValueError: {e})"));
                    }
                }
            } else {
                immediate = Some(format!("unknown tool {name}"));
            }
        }
        ParallelCall {
            call_id: call.call_id.clone(),
            name: call.name.clone(),
            args,
            output_path,
            job,
            immediate,
            refused,
        }
    }

    /// The result a bash call reports when its process could not be started or failed to wait.
    fn bash_failure(&mut self, name: &str, raw_name: &Value, e: std::io::Error) -> String {
        let text = format!("{name}: the tool call failed (OSError: {e})");
        let clipped: String = text.chars().take(3000).collect();
        self.journal("tool_error", json!({"tool": raw_name, "error": clipped}));
        text
    }

    /// Runs several calls from one model response: bash calls run in parallel up to `limit`, other calls get their
    /// result at once. Results are journaled and appended to the transcript in the original call order, so the
    /// transcript stays valid for every provider and the journal pairs each call with its result.
    fn run_parallel_tool_calls(
        &mut self,
        calls: &[providers::ToolCall],
        limit: usize,
    ) -> Result<(), Stop> {
        let mut prepared: Vec<ParallelCall> = Vec::with_capacity(calls.len());
        for (i, call) in calls.iter().enumerate() {
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            prepared.push(self.prepare_parallel_call(call, i + 1));
        }
        let jobs = prepared.iter().filter(|p| p.job.is_some()).count();
        if jobs > 0 {
            self.observe("tools_batch", json!({"count": jobs}));
        }
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (tx, rx) = std::sync::mpsc::channel::<(usize, std::io::Result<(i32, bool, f64)>)>();
        let running = std::sync::Arc::new(AtomicUsize::new(0));
        let mut active = 0usize;
        let mut next_job = 0usize;
        let mut outcomes: Vec<Option<std::io::Result<(i32, bool, f64)>>> =
            (0..prepared.len()).map(|_| None).collect();
        let mut plan = self.keepalive_plan();
        let mut flight: Option<RefreshFlight> = None;
        loop {
            while active < limit {
                while next_job < prepared.len() && prepared[next_job].job.is_none() {
                    next_job += 1;
                }
                if next_job >= prepared.len() {
                    break;
                }
                let ci = next_job;
                next_job += 1;
                let Some(job) = prepared[ci].job.clone() else {
                    continue;
                };
                let tx = tx.clone();
                let running = running.clone();
                running.fetch_add(1, Ordering::SeqCst);
                active += 1;
                std::thread::spawn(move || {
                    // A panic in one worker must still release its slot and answer the scheduler.
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_bash_job(&job)
                    }))
                    .unwrap_or_else(|_| {
                        Err(std::io::Error::other(
                            "the command worker stopped unexpectedly",
                        ))
                    });
                    running.fetch_sub(1, Ordering::SeqCst);
                    let _ = tx.send((ci, res));
                });
            }
            while active > 0 {
                match rx.try_recv() {
                    Ok((ci, res)) => {
                        outcomes[ci] = Some(res);
                        active -= 1;
                    }
                    Err(_) => break,
                }
            }
            if let Some(f) = &flight {
                match f.rx.try_recv() {
                    Ok(result) => {
                        flight = None;
                        self.finish_refresh(result);
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        flight = None;
                        self.abort_refresh();
                        self.journal(
                            "cache_keepalive",
                            json!({"ok": false, "status": Value::Null}),
                        );
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
            if cancel::requested() {
                // Workers see the flag within 10ms and kill their trees; wait for them before returning.
                while active > 0 {
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(_) => active -= 1,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => active = 0,
                    }
                }
                self.abort_refresh();
                return Err(Stop::Cancelled);
            }
            if active == 0 {
                if next_job >= prepared.len() {
                    break;
                }
                continue;
            }
            if flight.is_some() {
                // A refresh is running in the background; keep handling command completions meanwhile.
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok((ci, res)) => {
                        outcomes[ci] = Some(res);
                        active -= 1;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        active = 0;
                        next_job = prepared.len();
                    }
                }
                continue;
            }
            // Start a refresh when its interval has passed and it still saves money.
            if let Some(pl) = plan.as_mut() {
                if self.wire.cache_wire.is_none() || pl.tries >= pl.cap {
                    plan = None;
                } else if let Some(t0) = self.wire.cache_t0 {
                    if t0.elapsed().as_secs_f64() >= pl.interval {
                        let after = self.meta.get("cost_usd").and_then(number).unwrap_or(0.0)
                            + pl.last_tokens as f64 * pl.read;
                        if after >= pl.stop_at
                            || pl.budget.is_some_and(|b| after > b)
                            || t0.elapsed().as_secs_f64() >= 300.0
                        {
                            plan = None;
                        } else {
                            flight = self.start_refresh();
                            pl.tries += 1;
                        }
                    }
                } else {
                    plan = None;
                }
            }
            // Wait for a completion, waking at the next refresh due.
            let mut wait = Duration::from_millis(20);
            if let Some(pl) = &plan
                && let Some(t0) = self.wire.cache_t0
            {
                let due = (pl.interval - t0.elapsed().as_secs_f64()).max(0.0);
                wait = wait.min(Duration::from_secs_f64(due));
            }
            match rx.recv_timeout(wait) {
                Ok((ci, res)) => {
                    outcomes[ci] = Some(res);
                    active -= 1;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    active = 0;
                    next_job = prepared.len();
                }
            }
        }
        // A refresh still in flight when the commands are done is abandoned unless it just finished.
        if let Some(f) = flight {
            match f.rx.try_recv() {
                Ok(result) => self.finish_refresh(result),
                _ => self.abort_refresh(),
            }
        }
        if cancel::requested() {
            return Err(Stop::Cancelled);
        }
        for (ci, call) in prepared.into_iter().enumerate() {
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            self.journal(
                "tool_call",
                json!({"tool": call.name, "args": pyjson::unicode(&call.args)}),
            );
            self.observe(
                "tool_start",
                json!({"name": call.name, "args": call.args, "output": call.output_path}),
            );
            if let Some(why) = &call.refused {
                self.journal("tool_refused", json!({"tool": "bash", "reason": why}));
            }
            let name_text = match &call.name {
                Value::String(s) => s.clone(),
                other => pyjson::default(other),
            };
            let result = if let Some(text) = call.immediate {
                text
            } else if let Some(job) = &call.job {
                match outcomes[ci].take() {
                    Some(Ok((rc, killed, dur))) => self.finish_bash(job, rc, killed, dur),
                    Some(Err(e)) => {
                        if cancel::requested() {
                            return Err(Stop::Cancelled);
                        }
                        self.bash_failure(&name_text, &call.name, e)
                    }
                    None => format!("{name_text}: the tool call failed (no result)"),
                }
            } else {
                String::new()
            };
            let item = self.provider.tool_result(&call.call_id, &result);
            self.items.push(item.clone());
            if self.edited_pending {
                self.edit_tail.push(item);
            }
            self.save_mid_turn();
            self.observe(
                "tool_end",
                json!({"name": call.name, "args": call.args, "result": result}),
            );
        }
        Ok(())
    }

    /// Checks a bash call and gathers everything it needs, before anything runs: the timeout, workdir, output file,
    /// environment, pre-command hook and commands that must never run (ones that would end this process).
    fn prepare_bash(&mut self, args: &Value, k: usize) -> PrepareBash {
        // No command before the snapshot it could be undone to is recorded; a text-only reply never reaches here.
        if let Some(gate) = self.tools_gate.clone() {
            let (lock, ready) = &*gate;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                if crate::cancel::requested() {
                    return PrepareBash::Immediate(
                        "bash: not run — the turn was stopped before the file snapshot was ready"
                            .into(),
                    );
                }
                let (guard, _) = ready
                    .wait_timeout(done, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner());
                done = guard;
            }
        }
        let cmd = match &args["command"] {
            Value::String(s) => s.clone(),
            v if !truthy(v) => String::new(),
            v => pyjson::default(v),
        };
        let raw_timeout = if args["timeout_s"].is_null() {
            let v = self.cfg.get("bash_timeout_s");
            if truthy(v) { v.clone() } else { json!(120) }
        } else {
            args["timeout_s"].clone()
        };
        let Some(timeout) = number(&raw_timeout)
            .filter(|t| t.is_finite())
            .map(|t| t.trunc() as i64)
        else {
            let shown: String = pyjson::default(&raw_timeout).chars().take(200).collect();
            return PrepareBash::Immediate(format!(
                "bash: timeout_s must be a number of seconds, got {shown}; the command was not run"
            ));
        };
        if !(1..=86400).contains(&timeout) {
            return PrepareBash::Immediate(format!(
                "bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"
            ));
        }
        // The workdir a session runs its commands in: config.json's `workdir`, else the directory the session
        // was started in (FreeHand's `/app` default is the container image's working directory, which is where a
        // headless run on a workstation is started too).
        let cwd = match self.cfg.get("workdir") {
            v if truthy(v) => PathBuf::from(self.cfg.text_or("workdir", "/app")),
            _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let _ = fs::create_dir_all(&cwd);
        let outfile = self.out_path(k);
        let mut env = shellenv::filter_env(
            std::env::vars().collect(),
            self.cfg.get("shell_environment_policy"),
        );
        env.insert("FREEHAND_SESSION".into(), self.h.display().to_string());
        if let Some(blocked) = self.hooks.as_ref().and_then(|h| h.pre_bash(&cmd)) {
            return PrepareBash::Immediate(format!("bash: blocked by hook: {blocked}"));
        }
        // A command that ends this process ends the session with it, and says nothing on the way out: the window
        // simply closes mid-turn. Refused by name, with what to do instead.
        if let Some(why) = would_end_this_process(&cmd) {
            return PrepareBash::Refused(why);
        }
        PrepareBash::Job(BashJob {
            prefix: format!("$ {cmd}\n"),
            shell: self.cfg.text("shell").map(str::to_string),
            cmd,
            timeout,
            cwd,
            outfile,
            env: env.into_iter().collect(),
        })
    }

    fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String, BashError> {
        let job = match self.prepare_bash(args, k) {
            PrepareBash::Job(job) => job,
            PrepareBash::Immediate(text) => return Ok(text),
            PrepareBash::Refused(why) => {
                self.journal("tool_refused", json!({"tool": "bash", "reason": why}));
                return Ok(format!("bash: not run — {why}"));
            }
        };
        let started = Instant::now();
        let t1 = now();
        let shell = platform::shell(job.shell.as_deref())
            .map_err(|e| BashError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, e)))?;
        let spawned = (|| -> std::io::Result<std::process::Child> {
            let out = fs::File::create(&job.outfile)?;
            use std::io::Write;
            (&out).write_all(job.prefix.as_bytes())?;
            let mut command = Command::new(&shell.program);
            command
                .args(&shell.args)
                .arg(&job.cmd)
                .current_dir(&job.cwd)
                .env_clear()
                .envs(job.env.clone())
                .stdin(Stdio::null())
                .stdout(out.try_clone()?)
                .stderr(out);
            platform::detach_process_group(&mut command);
            command.spawn()
        })();
        let mut child = spawned.map_err(BashError::Io)?;
        platform::contain(&child);
        let waited = self.wait_command(&mut child, started, job.timeout);
        if cancel::requested() {
            return Err(BashError::Cancelled);
        }
        let (rc, killed) = waited?;
        let dur = now() - t1;
        Ok(self.finish_bash(&job, rc, killed, dur))
    }

    /// After a bash command ended: the post-command hook, its output, the journal record and what the model sees.
    fn finish_bash(&mut self, job: &BashJob, rc: i32, killed: bool, dur: f64) -> String {
        if let Some(hooks) = self.hooks.as_ref() {
            hooks.post_bash(&job.cmd, rc, dur);
        }
        let raw = read_output(&job.outfile).unwrap_or_default();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let text = text
            .strip_prefix(job.prefix.as_str())
            .map(str::to_string)
            .unwrap_or(text);
        add_int(&mut self.meta, "bash_calls", 1);
        self.journal(
            "tool_result",
            json!({"tool": "bash", "exit_code": rc, "killed": killed, "duration_s": pyjson::round(dur, 1),
                   "chars": text.chars().count(), "output": job.outfile.display().to_string()}),
        );
        let max = self
            .cfg
            .number("tool_output_max_chars")
            .map_or(40000, |n| n as i64)
            .max(0) as usize;
        let shown =
            transcript::truncate_middle(&text, max, Some(&job.outfile.display().to_string()));
        let tail = if killed {
            format!("[killed after {}s timeout]", job.timeout)
        } else {
            format!("[exit {rc}, {dur:.1}s]")
        };
        if shown.trim().is_empty() {
            tail
        } else {
            format!("{}\n{tail}", shown.trim_end_matches('\n'))
        }
    }

    /// Waits for a command while keeping an Anthropic prompt cache warm (`cache_keepalive_s`): at each interval after
    /// the last request began, a zero-output request refreshes it if that still costs less than writing the context
    /// again. Cancellation and the command's deadline are never delayed by a refresh in flight.
    fn wait_command(
        &mut self,
        child: &mut std::process::Child,
        started: Instant,
        timeout: i64,
    ) -> Result<(i32, bool), BashError> {
        let deadline = started + Duration::from_secs(timeout as u64);
        let interval = number(self.cfg.get("cache_keepalive_s"));
        let armed =
            self.wire.cache_wire.is_some() && interval.is_some_and(|v| v > 0.0 && v < 300.0);
        if armed {
            let interval = interval.unwrap_or(240.0);
            let last = self
                .meta
                .get("last_context_tokens")
                .and_then(number)
                .unwrap_or(0.0) as i64;
            let (read, write) = pricing::rates_at(&self.cfg, last).map_or((0.0, 0.0), |rates| {
                let read = number(&rates["cached_input"]).unwrap_or(0.0);
                let write = number(&rates["cache_write"])
                    .or_else(|| number(&rates["input"]))
                    .unwrap_or(0.0);
                (read, write)
            });
            if read > 0.0 && read < write {
                let cap = self
                    .cfg
                    .get("cache_keepalive_max")
                    .as_i64()
                    .map_or(200, |n| n.max(0) as usize);
                let last_tokens = self.wire.cache_tokens;
                let stop_at = self.meta.get("cost_usd").and_then(number).unwrap_or(0.0)
                    + last_tokens as f64 * (write - read);
                let budget = number(self.cfg.get("max_cost_usd")).filter(|b| *b != 0.0);
                for _ in 0..cap {
                    if self.wire.cache_wire.is_none() {
                        break;
                    }
                    let Some(t0) = self.wire.cache_t0 else { break };
                    let due = (interval - t0.elapsed().as_secs_f64()).max(0.0);
                    let now = Instant::now();
                    if now + Duration::from_secs_f64(due) >= deadline {
                        break;
                    }
                    if let Some(done) = Self::poll_child(child, now + Duration::from_secs_f64(due))?
                    {
                        return Ok(done);
                    }
                    let after = self.meta.get("cost_usd").and_then(number).unwrap_or(0.0)
                        + last_tokens as f64 * read;
                    if after >= stop_at || budget.is_some_and(|b| after > b) {
                        break;
                    }
                    if t0.elapsed().as_secs_f64() >= 300.0 {
                        break; // already expired: refreshing would buy another write
                    }
                    if cancel::requested() || Instant::now() >= deadline {
                        break;
                    }
                    let mut still = || child.try_wait().map(|o| o.is_none()).unwrap_or(false);
                    self.refresh_cache(&mut still, deadline)?;
                }
            }
        }
        // The command runs to its end or its deadline; a cancel or timeout kills the whole tree.
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    platform::release_tree(child);
                    return Ok((platform::exit_code(status), false));
                }
                Ok(None) => {}
                Err(e) => {
                    platform::kill_tree(child);
                    let _ = child.wait();
                    return Err(BashError::Io(e));
                }
            }
            if cancel::requested() {
                platform::kill_tree(child);
                let _ = child.wait();
                return Err(BashError::Io(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled",
                )));
            }
            if Instant::now() >= deadline {
                // The child leads its own process group (Unix) or tree (Windows), so this reaches everything it
                // started.
                platform::kill_tree(child);
                let status = child.wait().map_err(BashError::Io)?;
                return Ok((platform::exit_code(status), true));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits for `child` until `until`; `Some((rc, killed))` when it ended, `None` when the time ran out. Cancellation
    /// kills the tree and returns an interrupted error at once.
    fn poll_child(
        child: &mut std::process::Child,
        until: Instant,
    ) -> Result<Option<(i32, bool)>, BashError> {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    platform::release_tree(child);
                    return Ok(Some((platform::exit_code(status), false)));
                }
                Ok(None) => {}
                Err(e) => {
                    platform::kill_tree(child);
                    let _ = child.wait();
                    return Err(BashError::Io(e));
                }
            }
            if cancel::requested() {
                platform::kill_tree(child);
                let _ = child.wait();
                return Err(BashError::Io(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled",
                )));
            }
            let now = Instant::now();
            if now >= until {
                return Ok(None);
            }
            std::thread::sleep((until - now).min(Duration::from_millis(10)));
        }
    }

    /// The state that lets a parallel batch keep the prompt cache warm, or `None` when keep-alive is off, the
    /// cache has nothing to refresh, prices are unknown, or reading the cache would not save over writing it.
    fn keepalive_plan(&self) -> Option<KeepalivePlan> {
        self.wire.cache_wire.as_ref()?;
        let interval =
            number(self.cfg.get("cache_keepalive_s")).filter(|v| *v > 0.0 && *v < 300.0)?;
        let last = self
            .meta
            .get("last_context_tokens")
            .and_then(number)
            .unwrap_or(0.0) as i64;
        let (read, write) = pricing::rates_at(&self.cfg, last).map_or((0.0, 0.0), |rates| {
            let read = number(&rates["cached_input"]).unwrap_or(0.0);
            let write = number(&rates["cache_write"])
                .or_else(|| number(&rates["input"]))
                .unwrap_or(0.0);
            (read, write)
        });
        if !(read > 0.0 && read < write) {
            return None;
        }
        let cap = self
            .cfg
            .get("cache_keepalive_max")
            .as_i64()
            .map_or(200, |n| n.max(0) as usize);
        let last_tokens = self.wire.cache_tokens;
        let stop_at = self.meta.get("cost_usd").and_then(number).unwrap_or(0.0)
            + last_tokens as f64 * (write - read);
        let budget = number(self.cfg.get("max_cost_usd")).filter(|b| *b != 0.0);
        Some(KeepalivePlan {
            interval,
            read,
            cap,
            last_tokens,
            stop_at,
            budget,
            tries: 0,
        })
    }

    /// Starts the zero-output refresh of the last Anthropic request's prompt cache on a worker thread. The worker
    /// sends its result back on the returned channel; `None` when there is nothing to refresh or no credentials.
    fn start_refresh(&mut self) -> Option<RefreshFlight> {
        let wire = self.wire.cache_wire.clone()?;
        let token = match self.credentials(false) {
            Ok((Some(token), _)) => token,
            _ => {
                self.wire.cache_wire = None;
                self.journal(
                    "cache_keepalive",
                    json!({"ok": false, "status": Value::Null}),
                );
                return None;
            }
        };
        let cfg = self.cfg.clone();
        let session_id = self
            .meta
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let session_started = self.meta.get("t0").and_then(number).unwrap_or_else(now);
        let opencode_session = providers::opencode_session_id(&session_id, session_started);
        let (tx, rx) = std::sync::mpsc::channel();
        self.wire.cache_t0 = Some(Instant::now());
        std::thread::spawn(move || {
            let _ = tx.send(providers::anthropic::keepalive(
                &cfg,
                &token,
                &wire,
                &opencode_session,
            ));
        });
        Some(RefreshFlight { rx })
    }

    /// Counts a completed refresh, or records the refusal and turns keep-alive off for the session.
    fn finish_refresh(&mut self, outcome: Result<Value, SendError>) {
        match outcome {
            Ok(usage) => {
                self.account_with(&json!({"usage": usage}), true);
            }
            Err(err) => {
                let status = match &err {
                    SendError::Status { status, .. } => Some(*status),
                    _ => None,
                };
                self.wire.cache_wire = None;
                self.keepalive_off = matches!(status, Some(400 | 404 | 422));
                self.journal("cache_keepalive", json!({"ok": false, "status": status}));
            }
        }
    }

    fn abort_refresh(&mut self) {
        self.wire.cache_wire = None;
    }

    /// Refreshes the last Anthropic request's prompt cache with zero output while its command runs. The request runs
    /// on a worker thread so a stalled call never delays killing the command or a cancel; a refused refresh (400,
    /// 404, 422) turns keep-alive off for the rest of the session. Usage is counted and journaled.
    fn refresh_cache(
        &mut self,
        still_running: &mut dyn FnMut() -> bool,
        deadline: Instant,
    ) -> Result<(), BashError> {
        let Some(flight) = self.start_refresh() else {
            return Ok(());
        };
        let mut outcome: Option<Result<Value, SendError>> = None;
        loop {
            match flight.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => {
                    outcome = Some(result);
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline || cancel::requested() || !still_running() {
                        self.abort_refresh();
                        return Ok(());
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        match outcome {
            Some(result) => self.finish_refresh(result),
            None => {
                self.abort_refresh();
                self.journal(
                    "cache_keepalive",
                    json!({"ok": false, "status": Value::Null}),
                );
            }
        }
        Ok(())
    }

    /// Holds the session's advisory lock, so two processes cannot run turns in one session at once.
    fn session_lock(&self) -> Result<FileLock, String> {
        let name = self
            .h
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match FileLock::acquire(&self.state_dir.join("session.lock"), false) {
            Ok(Some(lock)) => {
                // A session being moved to trash may have released its lock for the rename on Windows. The marker
                // is written before that window opens, so a turn that starts in the gap still refuses to run here
                // instead of writing into a directory that is being moved away.
                if self.h.join(crate::session::TRASHING).exists() {
                    return Err(format!("session {name} is being deleted"));
                }
                Ok(lock)
            }
            Ok(None) => Err(format!(
                "session {name} is already running in another Freehand process"
            )),
            Err(e) => Err(format!("cannot lock session {name}: {e}")),
        }
    }

    // ---- loop ----------------------------------------------------------------------------------------------- //
    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let cost = if m.get("cost_known").is_none_or(truthy) {
            format!(
                " | ${:.2}",
                m.get("cost_usd").and_then(number).unwrap_or(0.0)
            )
        } else {
            String::new()
        };
        let window = self
            .cfg
            .number("context_window")
            .map(|w| format!(" / {}", pyjson::commas(w as i64)))
            .unwrap_or_default();
        let get = |k: &str| pyjson::commas(m.get(k).map_or(0, int));
        let elapsed = (now() - m.get("t0").and_then(number).unwrap_or_else(now)) / 60.0;
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost} | {elapsed:.1} min elapsed",
            m.get("turn").map_or(0, int),
            get("last_context_tokens"),
            get("input_tokens"),
            get("cached_tokens"),
            get("output_tokens"),
        )
    }

    pub fn finish(&mut self, status: &str, summary: &str) {
        self.meta.insert("status".into(), json!(status));
        self.meta.insert("finish_summary".into(), json!(summary));
        let _ = fs::write(
            self.log_dir.join("result.md"),
            format!("# {status}\n\n{summary}\n"),
        );
        let short: String = summary.chars().take(2000).collect();
        self.journal("finish", json!({"status": status, "summary": short}));
        self.save_transcript(true);
        self.save_meta();
        let cost = if self.meta.get("cost_known").is_none_or(truthy) {
            format!(
                "${:.2}",
                self.meta.get("cost_usd").and_then(number).unwrap_or(0.0)
            )
        } else {
            "cost unknown".into()
        };
        let turns = self.turn();
        self.log(&format!("finished: {status} after {turns} turns, {cost}"));
    }

    /// Loads state, config and prompt; returns whether an earlier run of this session was resumed.
    pub fn start(&mut self) -> Result<bool, String> {
        let resumed = self.load_state_inner()?;
        self.state_loaded = true;
        self.load_config()?;
        self.provider = ProviderKind::of(&self.cfg)?;
        self.refresh_capabilities();
        self.load_prompt();
        self.meta.insert(
            "src_hash".into(),
            json!(format!("handfree-{}", env!("CARGO_PKG_VERSION"))),
        );
        if resumed {
            self.repair_tool_pairs();
        }
        Ok(resumed)
    }

    /// Headless: works on task.md until the model replies without a tool call or a stop condition is reached.
    pub fn run(&mut self) -> Result<i32, Stop> {
        let _lock = self.session_lock().map_err(Stop::Busy)?;
        let resumed = self
            .start()
            .map_err(|e| Stop::Model(ModelError::new(0, e)))?;
        if !resumed {
            let task = fs::read_to_string(self.h.join("task.md"))
                .unwrap_or_else(|_| "No task given.".into());
            self.items = vec![self.provider.user_text(&task)];
            self.journal("user", json!({"text": task}));
            self.save_transcript(true);
            let line = format!(
                "start: model={} effort={} api={}",
                self.cfg.model(),
                self.cfg.text_or("reasoning_effort", "None"),
                self.cfg.text_or("api_base", "None")
            );
            self.log(&line);
        } else {
            let line = format!(
                "resumed at turn {} ({} items)",
                self.turn(),
                self.items.len()
            );
            self.log(&line);
        }
        let outcome = self.run_turn(false)?;
        self.finish(&outcome.status, &outcome.summary);
        Ok(
            if matches!(outcome.status.as_str(), "error" | "stopped_usage_limit") {
                1
            } else {
                0
            },
        )
    }

    /// Adds the person's message and runs one turn (the next message of a resumed session).
    #[allow(dead_code)] // the interfaces pass their own stop handler; kept as FreeHand's `submit`
    pub fn submit(&mut self, text: &str) -> Result<Outcome, Stop> {
        self.submit_with_images(text, &[])
    }

    /// `submit` with the person's images, each already in the transcript's own part format (an `input_image`): the
    /// text comes first and the images after it, as the APIs take a message.
    #[allow(dead_code)]
    pub fn submit_with_images(&mut self, text: &str, images: &[Value]) -> Result<Outcome, Stop> {
        self.submit_with_images_after_stop(text, images, None)
    }

    /// `submit_with_images`, but a turn the person stops is tidied by *on_cancel* (by default `interrupted()`)
    /// before `Cancelled` goes on to the caller: while the session lock is still held. Saved after it was let go,
    /// the transcript could replace the turn another process started meanwhile.
    pub fn submit_with_images_after_stop(
        &mut self,
        text: &str,
        images: &[Value],
        on_cancel: Option<&mut dyn FnMut(&mut Agent)>,
    ) -> Result<Outcome, Stop> {
        let _lock = self.session_lock().map_err(Stop::Busy)?;
        // First, so that a stop before the turn began tidies the session as it is.
        self.sync();
        if cancel::requested() {
            self.stop_turn(on_cancel);
            return Err(Stop::Cancelled);
        }
        self.load_transcript_if_edited("between turns");
        self.flush_notes();
        let mut parts = vec![json!({"type": "input_text", "text": text})];
        parts.extend_from_slice(images);
        let message = self.provider.user(parts);
        self.append_user(message);
        self.journal("user", json!({"text": text, "images": images.len()}));
        self.meta.insert("status".into(), json!("running"));
        self.save_transcript(true);
        if self.edited_pending {
            self.save_meta();
        }
        let outcome = match self.run_turn(true) {
            Ok(outcome) => outcome,
            Err(Stop::Cancelled) => {
                self.stop_turn(on_cancel);
                return Err(Stop::Cancelled);
            }
            Err(other) => return Err(other),
        };
        let done = matches!(outcome.status.as_str(), "replied" | "done");
        self.meta.insert(
            "status".into(),
            json!(if done {
                "idle"
            } else {
                outcome.status.as_str()
            }),
        );
        self.meta.insert(
            "finish_summary".into(),
            if done {
                Value::Null
            } else {
                json!(outcome.summary)
            },
        );
        if outcome.status == "error" {
            self.journal(
                "turn_end",
                json!({"status": outcome.status, "summary": outcome.summary}),
            );
        }
        self.save_meta();
        Ok(outcome)
    }

    /// Move the session to another model, and to the API that serves it when `provider` names a different format:
    /// the transcript is converted first, earlier reasoning is left out (it only verifies for the model that wrote
    /// it), and the model is told. The callers persist the flat settings; this keeps the agent's config and the
    /// transcript in step, as FreeHand's `switch_api` does.
    pub fn switch_api(
        &mut self,
        model: &str,
        provider: &str,
        settings: &Map<String, Value>,
    ) -> Result<(), String> {
        let dst = ProviderKind::parse(Some(provider))?;
        self.load_transcript_if_edited("between turns");
        let src = self.provider;
        let before = self.items.len();
        let previous = self.cfg.model();
        self.items = providers::convert::convert(&self.items, src, dst);
        self.cfg.set("model", json!(model));
        self.cfg.set("provider", json!(provider));
        for (key, value) in settings {
            self.cfg.set(key, value.clone());
        }
        self.provider = dst;
        self.refresh_capabilities();
        self.load_prompt();
        self.request_ends.clear();
        self.wire.cache_wire = None;
        self.wire.cache_tokens = 0;
        self.wire.cache_t0 = None;
        self.keepalive_off = false;
        self.edited_pending = false;
        if previous != model || src != dst {
            let caps = self.capabilities();
            let mut note = format!(
                "[harness] the model is now {model} ({}). {}. The system prompt's <capabilities> block is current; images may be sent natively or kept as local files for bash.",
                dst.name(),
                caps.summary()
            );
            if src != dst && before > 0 {
                note.push_str(&format!(
                    " {} was converted to the {provider} API format; earlier reasoning could not be carried over.",
                    self.h.join("transcript.json").display()
                ));
            }
            self.notes.push(note);
            self.journal("api_switch", json!({"model": model, "before": src.name(), "after": provider, "items_before": before, "items_after": self.items.len(), "images": caps.images.label(), "video": caps.video.label()}));
        }
        self.save_transcript(true);
        self.save_meta();
        Ok(())
    }

    /// Takes up what another process did with this session since this one last saved it.
    pub(crate) fn sync(&mut self) -> bool {
        let theirs = read_json(&self.state_dir.join("meta.json"))
            .and_then(|m| m["transcript_sha"].as_str().map(str::to_string));
        let Some(theirs) = theirs.filter(|t| !t.is_empty() && *t != self.transcript_sha) else {
            return false;
        };
        match fs::read(self.h.join("transcript.json")) {
            Ok(raw) if sha256_hex(&raw) == theirs => {}
            _ => return false,
        }
        self.load_state();
        self.context_est = None;
        true
    }

    /// Tidies a stopped turn: the caller's own work (the part of the reply on screen) or `interrupted()`.
    fn stop_turn(&mut self, on_cancel: Option<&mut dyn FnMut(&mut Agent)>) {
        match on_cancel {
            Some(tidy) => tidy(self),
            None => self.interrupted(),
        }
    }

    /// The person stopped the turn: close tool calls left without a result so the transcript stays valid.
    /// `submit` calls this itself, under the session lock; call it only for a turn that did not go through it.
    pub fn interrupted(&mut self) {
        for call_id in self.provider.open_calls(&self.items) {
            let result = self
                .provider
                .tool_result(&call_id, "[interrupted by the user before this finished]");
            self.items.push(result.clone());
            if self.edited_pending {
                self.edit_tail.push(result);
            }
        }
        self.notes
            .push("[harness] the user interrupted your previous turn.".into());
        self.journal("interrupt", json!({}));
        self.meta.insert("status".into(), json!("idle"));
        cancel::clear();
        self.save_transcript(true);
        self.save_meta();
    }

    fn context_full(&self) -> Outcome {
        let window = self
            .cfg
            .number("context_window")
            .map(|w| format!(" of {}", pyjson::commas(w as i64)))
            .unwrap_or_default();
        let last = pyjson::commas(self.meta.get("last_context_tokens").map_or(0, int));
        Outcome::new(
            "context_full",
            format!(
                "the context no longer fits the model's window{window} tokens (last request: {last} tokens before this turn)"
            ),
        )
    }

    fn max_cost_reached(&self) -> Option<Outcome> {
        // A zero budget is a real budget (FreeHand #675): Config::number treats 0 as absent, so read the raw value.
        let raw = self.cfg.get("max_cost_usd");
        if raw.is_null() {
            return None;
        }
        let max = number(raw)?;
        let shown = match raw {
            Value::Number(n) if n.is_f64() => pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
            other => pyjson::default(other).trim_matches('"').to_string(),
        };
        // Missing spend is not zero spend. If a resumed history has no cost counter, enforcing the budget from
        // zero would let it run far past its limit; stop with an explanation instead (FreeHand #675).
        if !self.meta.get("cost_known").is_none_or(truthy) {
            return Some(Outcome::new(
                "stopped_max_cost",
                format!(
                    "cannot enforce max_cost_usd={shown}: past spending is unknown; start a new session with known pricing (pricing_per_token) and a remaining budget. Setting prices now cannot recover past costs."
                ),
            ));
        }
        let cost = self.meta.get("cost_usd").and_then(number).unwrap_or(0.0);
        (cost >= max)
            .then(|| Outcome::new("stopped_max_cost", format!("max_cost_usd={shown} reached")))
    }

    /// Restore the pre-compaction transcript after the service rejected the rewritten one, and return the stop
    /// outcome. Used instead of retrying so the same summary is not paid for twice (FreeHand #774).
    fn revert_compaction(
        &mut self,
        items: Vec<Value>,
        edited: bool,
        journal_error: String,
        detail: String,
    ) -> Outcome {
        self.items = items;
        self.edited_pending = edited;
        if !self.edited_pending {
            self.edit_tail.clear();
        }
        self.context_est = Some(self.context_tokens());
        self.journal(
            "transcript_revert",
            json!({"error": journal_error, "reason": "compaction"}),
        );
        self.save_transcript(true);
        self.save_meta();
        Outcome::new(
            "error",
            format!(
                "The service rejected the compacted conversation. Restored the original and stopped to avoid repeated summary charges. {detail}"
            ),
        )
    }

    /// What to do about a failed call: repair the transcript and go on, or end the turn.
    fn recover(
        &mut self,
        err: ModelError,
        rollback: &mut Option<(Vec<Value>, bool)>,
    ) -> Result<Option<Outcome>, Stop> {
        let body = err.body.clone();
        let clipped = |n: usize| body.chars().take(n).collect::<String>();
        if self.cfg.text("reasoning_effort") == Some("persistent") {
            if err.code.as_deref() == Some("reasoning_deadline_exceeded") {
                return Ok(Some(Outcome::new("error", DEADLINE_EXPIRED)));
            }
            if matches!(err.status, 200 | 400 | 422) {
                let low = body.to_lowercase();
                if low.contains("persistent")
                    || low.contains("clock")
                    || low.contains("reasoning_deadline")
                {
                    return Ok(Some(Outcome::new(
                        "error",
                        format!(
                            "Persistent reasoning was rejected: {}",
                            self.failure_text(&err)
                        ),
                    )));
                }
            }
        }
        // An effort validation error cannot be repaired by rewriting the conversation or dropping thinking.
        if err.status == 400 && failures::effort_rejected(&body) {
            return Ok(Some(Outcome::new("error", self.failure_text(&err))));
        }
        // A report of an overflow is compacted even when compaction is off: the fallback at the window's edge is the
        // last thing that can save the turn, and a model that keeps its context short never gets here.
        if compaction::overflow(err.status, err.code.as_deref(), &body) {
            // A rollback point means a summary was already paid for this turn. Do not pay for another one.
            if rollback.is_none() {
                let before_items = self.items.clone();
                let before_edited = self.edited_pending;
                if self.compact_context(true)? {
                    *rollback = Some((before_items, before_edited));
                    return Ok(None);
                }
            }
            return Ok(Some(self.context_full()));
        }
        if err.status == 413 {
            return Ok(Some(Outcome::new("error", self.failure_text(&err))));
        }
        if failures::rejects_transcript_edit(&err)
            && let Some((items, edited)) = rollback.take()
        {
            // The service rejected the compacted conversation. Retrying the restored, over-threshold history
            // would pay for the same summary again. Restore the pre-compaction transcript and stop instead
            // (FreeHand #774).
            return Ok(Some(self.revert_compaction(
                items,
                edited,
                clipped(1500),
                self.failure_text(&err),
            )));
        }
        let last_good = self.state_dir.join("transcript.last_good.json");
        if self.edited_pending && failures::rejects_transcript_edit(&err) && last_good.exists() {
            let good = read_json(&last_good)
                .and_then(|g| g["items"].as_array().cloned())
                .unwrap_or_default();
            self.items = good;
            self.items.append(&mut self.edit_tail);
            let reason = if matches!(err.status, 400 | 422) {
                format!("HTTP {}", err.status)
            } else {
                "stream validation".to_string()
            };
            let note = format!(
                "[harness] the API rejected your edited transcript ({reason}); the last accepted transcript was restored. Error: {}",
                clipped(1500)
            );
            self.append_note(&note);
            self.journal("transcript_revert", json!({"error": clipped(1500)}));
            self.edited_pending = false;
            self.save_transcript(true);
            self.save_meta();
            return Ok(None);
        }
        if err.status == 400 && failures::unpaired(&body) && self.repair_tool_pairs() > 0 {
            return Ok(None);
        }
        let image_rejected = (matches!(err.status, 400 | 422)
            && (failures::mentions_images(&body) || image_input_error(&body)))
            || (err.status == 200 && image_input_error(&body));
        if image_rejected && self.provider.strip_images(&mut self.items) > 0 {
            // A rejected image poisons every later request, crash resumes included: drop the attachments and go on.
            // strip_images already leaves the existing rejection marker in place of each image.
            if matches!(err.status, 400 | 422) {
                let note = format!(
                    "[harness] the API rejected an attached image (HTTP {}), so every image attached so far was removed from your transcript. Inspect such files with bash before viewing them. Error: {}",
                    err.status,
                    clipped(1000)
                );
                self.append_note(&note);
            }
            self.journal("image_strip", json!({"error": clipped(1000)}));
            self.save_transcript(true);
            self.save_meta();
            return Ok(None);
        }
        if err.status == 400
            && failures::mentions_reasoning(&body)
            && self.provider.strip_reasoning(&mut self.items) > 0
        {
            // Encrypted reasoning only verifies for the model that produced it.
            let note = format!(
                "[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your transcript. Error: {}",
                clipped(1000)
            );
            self.append_note(&note);
            self.journal("reasoning_strip", json!({"error": clipped(1000)}));
            self.save_transcript(true);
            self.save_meta();
            return Ok(None);
        }
        if err.code.as_deref() == Some(USAGE_LIMIT_CODE) {
            return Ok(Some(Outcome::new(
                "stopped_usage_limit",
                format!(
                    "Usage limit reached on your ChatGPT plan (or on Freehand's share of it). Manage usage: {}",
                    failures::USAGE_URL
                ),
            )));
        }
        if err.code.as_deref() == Some("context_length_exceeded") || failures::context_full(&body) {
            return Ok(Some(self.context_full()));
        }
        Ok(Some(Outcome::new("error", self.failure_text(&err))))
    }

    /// Calls the model and runs its tools until the turn ends: a reply without a tool call (status "done" headless,
    /// "replied" interactive) or a stop condition.
    pub fn run_turn(&mut self, interactive: bool) -> Result<Outcome, Stop> {
        let persistent = self.cfg.text("reasoning_effort") == Some("persistent");
        if persistent && !supports_persistent(&self.cfg) {
            return Ok(Outcome::new("error", PERSISTENT_UNAVAILABLE));
        }
        let mut deadline = if persistent && !interactive {
            latest_deadline(&self.items)
        } else {
            None
        };
        let mut empty_replies = 0;
        let mut progress =
            (self.cfg.get("progress_updates") == &Value::Bool(true)).then(progress::Reminder::new);
        // Set after a successful compaction so a service that rejects the rewritten history can be rolled back
        // to the pre-compaction transcript without paying for the summary again. It also gates further compaction
        // in the same turn until a response succeeds (FreeHand #774).
        let mut rollback: Option<(Vec<Value>, bool)> = None;
        loop {
            let max_turns = self
                .cfg
                .number("max_turns")
                .map_or(1_000_000_000, |n| n as i64);
            if self.turn() >= max_turns {
                let shown = match self.cfg.get("max_turns") {
                    Value::String(s) => s.clone(),
                    other => pyjson::default(other),
                };
                return Ok(Outcome::new(
                    "stopped_max_turns",
                    format!("max_turns={shown} reached"),
                ));
            }
            if let Some(stop) = self.max_cost_reached() {
                return Ok(stop);
            }
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            self.load_transcript_if_edited("before the call");
            if deadline.is_some() && latest_deadline(&self.items) != deadline {
                return Ok(Outcome::new(
                    "error",
                    "The edited transcript changed the Persistent deadline. Restore it to continue.",
                ));
            }
            self.flush_notes();
            // What the person typed while the turn ran goes in before this step, as FreeHand's inbox does: the
            // message is part of this turn, journaled as queued so the export can say so.
            let delivered = self.deliver_pending();
            if let Some((items, _)) = rollback.as_mut() {
                // A message arrived while the forced summary was running: the rollback must not lose it.
                items.extend(delivered);
            }
            let turn = self.turn() + 1;
            self.set_turn(turn);
            if rollback.is_none() {
                // The last accepted file can predate queued input or an unverified edit. Compaction replaces the list.
                let before_items = self.items.clone();
                let before_edited = self.edited_pending;
                if self.compact_context(false)? {
                    rollback = Some((before_items, before_edited));
                }
            }
            if let Some(stop) = self.max_cost_reached() {
                return Ok(stop);
            }
            if let Some(note) = progress.as_mut().and_then(progress::Reminder::note) {
                self.append_note(note);
                let sent = progress.as_ref().map_or(0, |p| p.sent);
                self.journal("progress_reminder", json!({"count": sent}));
                self.save_transcript(true);
            }
            self.observe(
                "model_call",
                json!({"turn": turn, "items": self.items.len()}),
            );
            self.step_len = Some(self.saved_len); // a mid-turn edit keeps the items added from here on
            let checkpoint = compaction::settings(&self.cfg)
                .enabled
                .then(|| compaction::usage_checkpoint(&self.items, self.request_fingerprint()));
            let resp = match self.call_model() {
                Ok(resp) => resp,
                Err(Stop::Model(err)) => match self.recover(err, &mut rollback)? {
                    Some(outcome) => return Ok(outcome),
                    None => continue,
                },
                Err(Stop::Busy(message)) => return Err(Stop::Busy(message)),
                Err(Stop::NeedLogin(message)) => return Ok(Outcome::new("error", message)),
                Err(Stop::Cancelled) => return Err(Stop::Cancelled),
            };
            self.edited_pending = false;
            self.edit_tail.clear();
            self.account(&resp);
            // A chain of steered responses counts each earlier response's use too.
            for earlier in resp["_earlier"].as_array().cloned().unwrap_or_default() {
                self.account(&earlier);
            }
            if let Some(steered) = resp["_steered"].as_array() {
                let texts: Vec<String> = steered
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                self.steered(&texts);
            }
            if let Some(mut checkpoint) = checkpoint {
                checkpoint["tokens"] = self
                    .meta
                    .get("last_context_tokens")
                    .cloned()
                    .unwrap_or(json!(0));
                self.meta.insert("compaction_usage".into(), checkpoint);
            }
            if let Some(refused) = self.handle_refusal(&resp) {
                self.save_transcript(true);
                self.save_meta();
                return Ok(Outcome::new("stopped_refusal", refused));
            }
            if providers::context_exhausted(&resp) {
                // A paid, accepted input, but no usable assistant output. Never replay or run a partial call.
                let keep = persistent || self.cfg.flag("keep_reasoning_items", true);
                let digest = self.provider.digest(&resp, keep);
                self.items.extend(digest.items.into_iter().filter(|it| {
                    it["role"] == "user" || (persistent && it["type"] == "reasoning_deadline")
                }));
                self.save_transcript(true);
                self.save_meta();
                if rollback.is_none() {
                    // Roll back a rejected summary to the accepted input, including mid-turn messages.
                    let before_items = self.items.clone();
                    let before_edited = self.edited_pending;
                    if self.compact_context(true)? {
                        rollback = Some((before_items, before_edited));
                        continue;
                    }
                }
                return Ok(self.context_full());
            }
            if persistent && resp["incomplete_details"]["reason"] == "reasoning_deadline_exceeded" {
                return Ok(Outcome::new("error", DEADLINE_EXPIRED));
            }
            rollback = None;
            let keep = persistent || self.cfg.flag("keep_reasoning_items", true);
            let digest = self.provider.digest(&resp, keep);
            if persistent {
                if let Some(found) = latest_deadline(&digest.items) {
                    deadline = Some(found);
                }
                if deadline.is_none() {
                    return Ok(Outcome::new(
                        "error",
                        "No Persistent deadline returned. Check whether this connection supports it.",
                    ));
                }
            }
            let transformations = resp["input_transformations"].clone();
            if truthy(&transformations) {
                self.journal("input_transformations", json!({"entries": transformations}));
            }
            let entries = transformations.as_array().cloned().unwrap_or_default();
            let incomplete = resp["status"] == "incomplete";
            if digest.calls.is_empty() && digest.text.trim().is_empty() && !incomplete {
                // A completed request can still hold no answer. Retry without adding empty assistant turns or notes.
                empty_replies += 1;
                let kept_new: Vec<Value> = digest
                    .items
                    .into_iter()
                    .filter(|it| persistent || it["role"] == "user")
                    .collect();
                let keep_ids: HashSet<String> = kept_new
                    .iter()
                    .filter(|it| it["type"] == "reasoning")
                    .filter_map(|it| it["id"].as_str().map(str::to_string))
                    .collect();
                self.items.extend(kept_new);
                if !entries.is_empty() {
                    // The retry must honor input removals, but not drop what this response added.
                    self.provider
                        .prune_transformations(&mut self.items, &entries, Some(&keep_ids));
                }
                self.save_transcript(true);
                self.save_meta();
                if empty_replies >= 3 {
                    return Ok(Outcome::new(
                        "error",
                        "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received",
                    ));
                }
                self.log(&format!(
                    "model returned no assistant text or tool calls; retrying in {}s ({empty_replies}/2)",
                    pyjson::fmt_g(RETRY_DELAY_S)
                ));
                self.observe(
                    "retry",
                    json!({"reason": "the model sent an empty reply", "status": null, "wait_s": RETRY_DELAY_S,
                           "attempt": empty_replies, "max_retries": 2, "layer": "empty"}),
                );
                if !cancel::sleep(RETRY_DELAY_S) {
                    return Err(Stop::Cancelled);
                }
                continue;
            }
            empty_replies = 0;
            if let Some(p) = progress.as_mut() {
                p.observe(&digest.text);
            }
            let new_reasoning_ids: HashSet<String> = digest
                .items
                .iter()
                .filter(|it| it["type"] == "reasoning")
                .filter_map(|it| it["id"].as_str().map(str::to_string))
                .collect();
            self.items.extend(digest.items);
            if incomplete {
                self.notes.push(format!(
                    "[harness] the model response was cut off: {}",
                    pyjson::default(&resp["incomplete_details"])
                ));
            }
            if !digest.text.is_empty() {
                self.journal("assistant", json!({"text": digest.text}));
            }
            if !digest.calls.is_empty() {
                self.save_mid_turn(); // the calls are on disk before any of them runs
            }
            let calls = digest.calls.len();
            let concurrency = if self.cfg.flag("parallel_tool_calls", true) {
                self.tool_concurrency()
            } else {
                1
            };
            let parallel_candidates = if concurrency > 1 {
                digest
                    .calls
                    .iter()
                    .filter(|call| {
                        if call.name() != "bash" || call.invalid.is_some() {
                            return false;
                        }
                        let raw = if call.arguments.is_empty() {
                            "{}"
                        } else {
                            call.arguments.as_str()
                        };
                        serde_json::from_str::<Value>(raw).ok().is_some_and(|args| {
                            transcript::invalid_arguments("bash", &args).is_none()
                        })
                    })
                    .count()
            } else {
                0
            };
            if concurrency > 1 && parallel_candidates >= 2 {
                self.run_parallel_tool_calls(&digest.calls, concurrency)?;
            } else {
                for (k, call) in digest.calls.iter().enumerate() {
                    if cancel::requested() {
                        return Err(Stop::Cancelled);
                    }
                    let k = k + 1;
                    let name = call.name();
                    let raw_args = if call.arguments.is_empty() {
                        "{}"
                    } else {
                        &call.arguments
                    };
                    let (args, mut result) = match serde_json::from_str::<Value>(raw_args) {
                        Ok(args) => {
                            let invalid = call
                                .invalid
                                .clone()
                                .or_else(|| transcript::invalid_arguments(&name, &args));
                            (args, invalid)
                        }
                        Err(_) => (
                            json!({}),
                            Some(format!(
                                "{name}: arguments are not valid JSON ({})",
                                pyjson::decode_error(raw_args)
                            )),
                        ),
                    };
                    add_int(&mut self.meta, "tool_calls", 1);
                    self.journal(
                        "tool_call",
                        json!({"tool": call.name, "args": pyjson::unicode(&args)}),
                    );
                    let output = (name == "bash" && result.is_none())
                        .then(|| self.out_path(k).display().to_string());
                    self.observe(
                        "tool_start",
                        json!({"name": call.name, "args": args, "output": output}),
                    );
                    if result.is_none() {
                        result = Some(if name == "bash" {
                            match self.tool_bash(&args, k) {
                                Ok(text) => text,
                                Err(BashError::Cancelled) => return Err(Stop::Cancelled),
                                Err(BashError::Io(e)) => {
                                    let text =
                                        format!("{name}: the tool call failed (OSError: {e})");
                                    let clipped: String = text.chars().take(3000).collect();
                                    self.journal(
                                        "tool_error",
                                        json!({"tool": call.name, "error": clipped}),
                                    );
                                    text
                                }
                            }
                        } else if name == "request_user_input" && self.user_input_enabled() {
                            let Some(questions) = self.user_input.clone() else {
                                unreachable!("enabled implies installed");
                            };
                            let cancelled = || cancel::requested();
                            match questions.ask(&args, &cancelled) {
                                Ok(text) => {
                                    self.journal(
                                        "tool_result",
                                        json!({"tool": name, "result": text}),
                                    );
                                    text
                                }
                                Err(e) if e == "cancelled" => return Err(Stop::Cancelled),
                                Err(e) => {
                                    let text =
                                        format!("{name}: the tool call failed (ValueError: {e})");
                                    let clipped: String = text.chars().take(3000).collect();
                                    self.journal(
                                        "tool_error",
                                        json!({"tool": call.name, "error": clipped}),
                                    );
                                    text
                                }
                            }
                        } else {
                            format!("unknown tool {name}")
                        });
                    }
                    let result = result.unwrap_or_default();
                    let item = self.provider.tool_result(&call.call_id, &result);
                    self.items.push(item.clone());
                    if self.edited_pending {
                        self.edit_tail.push(item);
                    }
                    self.save_mid_turn(); // and the result, before the next step or a crash
                    self.observe(
                        "tool_end",
                        json!({"name": call.name, "args": args, "result": result}),
                    );
                }
            }
            self.load_transcript_if_edited("mid-turn");
            if !entries.is_empty() {
                self.provider.prune_transformations(
                    &mut self.items,
                    &entries,
                    Some(&new_reasoning_ids),
                );
            }
            self.flush_notes();
            if self.cfg.flag("status_line", true) {
                let line = self.status_line();
                self.append_note(&line);
            }
            self.save_transcript(true);
            self.save_meta();
            let line = format!(
                "{} | {calls} tool calls | {} items",
                &self.status_line()[10..],
                self.items.len()
            );
            self.log(&line);
            // A reply cut off by the output limit is not the model's decision to stop: it gets another call.
            if calls == 0 && !incomplete {
                return Ok(Outcome::new(
                    if interactive { "replied" } else { "done" },
                    digest.text,
                ));
            }
        }
    }

    /// After a crash: the state as it was, marked so, and the reason kept beside it.
    pub fn crashed(&mut self, reason: &str) {
        // A failure before `start()` read the session has no state of ours to save: another process owns the
        // files, and writing here would replace its transcript with an empty one.
        if !self.state_loaded {
            self.log(&format!("not started: {reason}"));
            return;
        }
        self.log(&format!("crash:\n{reason}"));
        self.meta.insert("status".into(), json!("error"));
        add_int(&mut self.meta, "crashes", 1);
        self.meta.insert(
            "finish_summary".into(),
            json!("harness process crashed; see .state/last_error.txt"),
        );
        self.save_transcript(false);
        self.save_meta();
        let _ = fs::write(self.state_dir.join("last_error.txt"), reason);
    }
}

enum Failure {
    Model(ModelError),
    Net(NetError),
    Interrupted(String),
    /// The ChatGPT sign-in could not be refreshed (the service did not answer; a revoked sign-in is NeedLogin).
    SignIn(String),
}

enum SummaryFailure {
    Stop(Stop),
    /// No summary to use; said to the person, never to the model.
    Unusable(String),
}

enum BashError {
    Cancelled,
    Io(std::io::Error),
}

/// One bash call gathered on the main thread; a worker thread runs it without touching Agent state.
#[derive(Clone)]
struct BashJob {
    cmd: String,
    timeout: i64,
    cwd: PathBuf,
    outfile: PathBuf,
    prefix: String,
    env: Vec<(String, String)>,
    shell: Option<String>,
}

/// What preparing one bash call produced: a job to run, a result already known (bad timeout, blocked hook), or a
/// command refused because it would end this process.
enum PrepareBash {
    Job(BashJob),
    Immediate(String),
    Refused(String),
}

/// One call in a parallel batch: either a job that runs on a worker, or a result already known (invalid or unknown
/// tool, blocked hook, refused command).
struct ParallelCall {
    call_id: Value,
    name: Value,
    args: Value,
    /// The output file the page may follow, when this is bash with parsed arguments.
    output_path: Option<String>,
    job: Option<BashJob>,
    immediate: Option<String>,
    refused: Option<String>,
}

/// A keep-alive refresh running on its own thread.
struct RefreshFlight {
    rx: std::sync::mpsc::Receiver<Result<Value, SendError>>,
}

/// What a parallel batch needs to know before refreshing the prompt cache, gathered once from the session's
/// prices and cost before any command in the batch runs.
struct KeepalivePlan {
    interval: f64,
    read: f64,
    cap: usize,
    last_tokens: i64,
    stop_at: f64,
    budget: Option<f64>,
    tries: usize,
}

/// Runs one prepared bash command on a worker thread. Returns (exit code, killed by timeout, duration seconds).
fn run_bash_job(job: &BashJob) -> std::io::Result<(i32, bool, f64)> {
    let t1 = now();
    let shell = platform::shell(job.shell.as_deref())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e))?;
    let out = fs::File::create(&job.outfile)?;
    use std::io::Write;
    (&out).write_all(job.prefix.as_bytes())?;
    let mut command = Command::new(&shell.program);
    command
        .args(&shell.args)
        .arg(&job.cmd)
        .current_dir(&job.cwd)
        .env_clear()
        .envs(job.env.clone())
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    platform::detach_process_group(&mut command);
    let mut child = command.spawn()?;
    platform::contain(&child);
    let deadline = Instant::now() + Duration::from_secs(job.timeout as u64);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                platform::release_tree(&child);
                return Ok((platform::exit_code(status), false, now() - t1));
            }
            Ok(None) => {}
            Err(e) => {
                platform::kill_tree(&child);
                let _ = child.wait();
                return Err(e);
            }
        }
        if cancel::requested() {
            platform::kill_tree(&child);
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        if Instant::now() >= deadline {
            platform::kill_tree(&child);
            let status = child.wait()?;
            return Ok((platform::exit_code(status), true, now() - t1));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The output file whole, or its two ends with a marker between them when it is too large to read.
fn read_output(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut raw = Vec::new();
    if size <= WHOLE_OUTPUT_BYTES {
        file.read_to_end(&mut raw)?;
        return Ok(raw);
    }
    let half = WHOLE_OUTPUT_BYTES / 2;
    Read::by_ref(&mut file).take(half).read_to_end(&mut raw)?;
    raw.extend_from_slice(
        format!(
            "\n…[{} bytes omitted here; full output: {}]…\n",
            size - WHOLE_OUTPUT_BYTES,
            path.display()
        )
        .as_bytes(),
    );
    file.seek(SeekFrom::Start(size - half))?;
    file.read_to_end(&mut raw)?;
    Ok(raw)
}

#[cfg(test)]
mod self_kill_tests {
    use super::*;

    /// The command that ended a real session, and the shapes around it.
    #[test]
    fn a_command_that_would_kill_this_process_is_recognised() {
        let pid = std::process::id();
        let kills = [
            "cd /d/Projects/FreeHand/TokenCode && ls -la target/debug/handfree.exe && (taskkill //F //IM handfree.exe 2>&1 || true) && cargo test".to_string(),
            "taskkill /F /IM handfree.exe".to_string(),
            "taskkill -IM handfree".to_string(),
            "Stop-Process -Name handfree -Force".to_string(),
            "pkill -f handfree".to_string(),
            "pkill handfree".to_string(),
            "killall handfree".to_string(),
            format!("taskkill /F /PID {pid}"),
            format!("taskkill /F /FI \"PID eq {pid}\""),
            "taskkill /F /FI \"IMAGENAME eq handfree.exe\"".to_string(),
            "kill -9 0".to_string(),
            "kill $(pidof handfree)".to_string(),
            "pkill -f .".to_string(),
            format!("kill -9 {pid}"),
        ];
        for cmd in kills {
            assert!(would_end_this_process(&cmd).is_some(), "not seen: {cmd}");
        }
    }

    /// What must keep working: building, reading the binary, and stopping a *different* process.
    #[test]
    fn ordinary_commands_are_left_alone() {
        let free = [
            "cargo test --quiet providers::anthropic::tests",
            "cargo build --target-dir target/verify",
            "ls -la target/debug/handfree.exe",
            "taskkill /F /IM mspaint.exe",
            "kill -9 12345",
            "pkill -f 'handfree web'",
            "git status --short",
        ];
        for cmd in free {
            assert!(would_end_this_process(cmd).is_none(), "refused: {cmd}");
        }
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    fn session_dir() -> PathBuf {
        let root = std::env::temp_dir().join(format!("handfree-busy-{}", home::random_hex(6)));
        fs::create_dir_all(root.join(".state")).unwrap();
        root
    }

    const SENTINEL: &[u8] =
        br#"{"items":[{"role":"user","content":[{"type":"input_text","text":"keep"}]}]}"#;

    #[test]
    fn a_failure_before_start_does_not_write_state() {
        let root = session_dir();
        let transcript = root.join("transcript.json");
        fs::write(&transcript, SENTINEL).unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;

        agent.crashed("session is already running in another process");

        assert_eq!(fs::read(&transcript).unwrap(), SENTINEL);
        assert!(!root.join(".state").join("last_error.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_transcript_that_cannot_be_written_is_not_recorded_as_saved() {
        let root = session_dir();
        fs::create_dir_all(root.join("transcript.json")).unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        let before = agent.meta.get("transcript_sha").cloned();

        agent.save_transcript(true);

        assert_eq!(agent.meta.get("transcript_sha").cloned(), before);
        assert!(
            !root
                .join(".state")
                .join("transcript.last_good.json")
                .exists()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_transcript_without_meta_falls_back_to_last_good() {
        let root = session_dir();
        fs::write(root.join("transcript.json"), r#"{"items":[]}"#).unwrap();
        fs::write(
            root.join(".state").join("transcript.last_good.json"),
            json!({"items": [{"role": "user", "content": [{"type": "input_text", "text": "keep me"}]}]})
                .to_string(),
        )
        .unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(agent.items.len(), 1);
        assert!(
            fs::read_to_string(root.join("transcript.json"))
                .unwrap()
                .contains("[]")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_session_config_stops_start_instead_of_using_defaults() {
        let root = session_dir();
        fs::write(root.join("config.json"), "{not json").unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        let err = agent.start().unwrap_err();
        assert!(
            err.contains("config.json") && err.contains("not valid"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_meta_keeps_the_valid_transcript() {
        let root = session_dir();
        let transcript = root.join("transcript.json");
        let data = json!({"items": [{"role": "user", "content": [{"type": "input_text", "text": "valuable history"}]}]});
        fs::write(&transcript, data.to_string()).unwrap();
        fs::write(root.join(".state").join("meta.json"), "{broken").unwrap();

        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(agent.items.len(), 1);

        agent.save_transcript(true);
        let saved: Value = serde_json::from_str(&fs::read_to_string(&transcript).unwrap()).unwrap();
        assert_eq!(saved["items"].as_array().unwrap().len(), 1);
        assert!(
            fs::read_to_string(&transcript)
                .unwrap()
                .contains("valuable history")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_rejected_compaction_rolls_back_without_retrying() {
        let root = session_dir();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        let original: Vec<Value> = serde_json::from_slice::<Value>(SENTINEL).unwrap()["items"]
            .as_array()
            .unwrap()
            .clone();
        let mut rollback = Some((original.clone(), false));
        // A plain 400 rejects the transcript; with a rollback set, recover must restore it and stop.
        let err = failures::ModelError::new(400, "invalid messages");
        let outcome = agent.recover(err, &mut rollback).unwrap();
        assert!(rollback.is_none(), "the rollback point must be consumed");
        assert_eq!(agent.items, original);
        let outcome = outcome.expect("must stop rather than retry the paid summary");
        assert_eq!(outcome.status, "error");
        assert!(outcome.summary.contains("avoid repeated summary charges"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_turn_counter_recovers_from_outputs_and_journal() {
        let root = session_dir();
        // No meta.json at all; an output and a journal record witness turn 7.
        fs::create_dir_all(root.join("log").join("outputs")).unwrap();
        fs::write(root.join("log").join("outputs").join("t007_c1.txt"), b"out").unwrap();
        fs::write(
            root.join("log").join("journal.jsonl"),
            "{\"turn\":7,\"kind\":\"user\"}\n",
        )
        .unwrap();
        // A transcript with content but no cost counter.
        fs::write(root.join("transcript.json"), SENTINEL).unwrap();

        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(
            agent.turn(),
            7,
            "turn must be recovered from disk witnesses"
        );
        assert_eq!(agent.meta.get("cost_known"), Some(&json!(false)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_meta_file_without_cost_marks_spending_unknown() {
        let root = session_dir();
        fs::write(root.join("transcript.json"), SENTINEL).unwrap();
        // The meta file carries a turn but no cost counter; the default 0.0 seeded by Agent::open must not hide
        // the missing counter.
        fs::write(root.join(".state").join("meta.json"), r#"{"turn": 2}"#).unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(agent.turn(), 2);
        assert_eq!(agent.meta.get("cost_known"), Some(&json!(false)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_meta_file_without_turn_recovers_the_turn_from_witnesses() {
        let root = session_dir();
        fs::create_dir_all(root.join("log").join("outputs")).unwrap();
        fs::write(root.join("log").join("outputs").join("t009_c1.txt"), b"out").unwrap();
        fs::write(root.join("transcript.json"), SENTINEL).unwrap();
        // A cost counter exists (spending is known), but the turn counter does not; the seeded default 0 must not
        // stop recovery.
        fs::write(
            root.join(".state").join("meta.json"),
            r#"{"cost_usd": 0.5}"#,
        )
        .unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(
            agent.turn(),
            9,
            "turn must be recovered from the output witness"
        );
        assert_ne!(agent.meta.get("cost_known"), Some(&json!(false)));

        // A non-integer turn in the file is not usable either (FreeHand checks `type(turn) is int`).
        fs::write(
            root.join(".state").join("meta.json"),
            r#"{"cost_usd": 0.5, "turn": "7"}"#,
        )
        .unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(agent.turn(), 9);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_zero_budget_stops_before_the_first_request() {
        let root = session_dir();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        agent.cfg.set("max_cost_usd", json!(0.0));
        let outcome = agent
            .run_turn(false)
            .expect("a stop outcome, not a transport error");
        assert_eq!(outcome.status, "stopped_max_cost");
        assert!(outcome.summary.contains("max_cost_usd=0"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_split_summary_checks_the_budget_before_its_next_part() {
        let root = session_dir();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        agent.cfg.set("max_cost_usd", json!(0.0));
        let prepared = compaction::Prepared {
            previous: String::new(),
            history: vec![
                json!({"role": "user", "content": [{"type": "input_text", "text": "old"}]}),
            ],
            prefix: vec![
                json!({"role": "user", "content": [{"type": "input_text", "text": "early"}]}),
            ],
            kept: Vec::new(),
        };
        let cfg = agent.cfg.clone();
        let err = agent
            .summarize(&prepared, &cfg, &json!(0), None)
            .expect_err("the budget must stop the summary before any request");
        assert!(
            matches!(err, SummaryFailure::Unusable(message) if message.contains("max_cost_usd=0"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_invalid_transcript_is_never_overwritten() {
        let root = session_dir();
        let transcript = root.join("transcript.json");
        let invalid = "{\"items\":[1]}";
        fs::write(&transcript, invalid).unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(
            agent.start().is_err(),
            "invalid transcript with no backup must refuse to start"
        );
        assert_eq!(fs::read_to_string(&transcript).unwrap(), invalid);

        // With a valid last-good copy the invalid file is ignored and the backup is loaded.
        let good = json!({"items": [{"role": "user", "content": [{"type": "input_text", "text": "kept"}]}]});
        fs::write(
            root.join(".state").join("transcript.last_good.json"),
            good.to_string(),
        )
        .unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(agent.items.len(), 1);
        assert_eq!(
            fs::read_to_string(&transcript).unwrap(),
            invalid,
            "the file is not rewritten by load_state"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_top_level_transcript_list_is_accepted() {
        let root = session_dir();
        let items = json!([{"role": "user", "content": [{"type": "input_text", "text": "kept"}]}]);
        fs::write(root.join("transcript.json"), items.to_string()).unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        assert!(agent.load_state());
        assert_eq!(agent.items.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_past_spending_stops_instead_of_using_zero() {
        let root = session_dir();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        agent.cfg.set("max_cost_usd", json!(1.0));
        // A resumed history with items but no cost counter: cost is unknown, not zero.
        agent.meta.insert("cost_known".into(), json!(false));
        agent.meta.insert("cost_usd".into(), json!(0.0));
        let stop = agent
            .max_cost_reached()
            .expect("must stop when spending is unknown");
        assert_eq!(stop.status, "stopped_max_cost");
        assert!(stop.summary.contains("unknown"), "{:?}", stop.summary);

        // With known zero spend under the limit, no stop.
        agent.meta.insert("cost_known".into(), json!(true));
        assert!(agent.max_cost_reached().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_being_trashed_refuses_to_run() {
        let root = session_dir();
        let transcript = root.join("transcript.json");
        fs::write(&transcript, SENTINEL).unwrap();
        // The trash marker is written before the lock is released for the Windows rename. A turn starting in
        // that gap must refuse to run rather than write into a directory being moved away.
        fs::write(root.join(crate::session::TRASHING), b"").unwrap();

        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        let stopped = agent.run().unwrap_err();
        assert!(
            matches!(stopped, Stop::Busy(_)),
            "a session being trashed must be refused as busy: {stopped:?}"
        );
        assert_eq!(fs::read(&transcript).unwrap(), SENTINEL);
        assert!(!root.join(".state").join("last_error.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_locked_session_is_not_a_crash() {
        let root = session_dir();
        let transcript = root.join("transcript.json");
        fs::write(&transcript, SENTINEL).unwrap();
        let held = home::FileLock::acquire(&root.join(".state").join("session.lock"), false)
            .unwrap()
            .expect("the test holds the session");

        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        let stopped = agent.run().unwrap_err();
        assert!(
            matches!(stopped, Stop::Busy(_)),
            "a busy session must not look like a crash: {stopped:?}"
        );
        assert_eq!(fs::read(&transcript).unwrap(), SENTINEL);
        assert!(!root.join(".state").join("last_error.txt").exists());

        drop(held);
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    fn agent() -> (Agent, PathBuf) {
        let root = std::env::temp_dir().join(format!("handfree-caps-{}", home::random_hex(6)));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("prompt.md"), "You are a coding agent.\n").unwrap();
        (Agent::open(&root).unwrap(), root)
    }

    #[test]
    fn an_old_prompt_still_gets_the_current_capability_block() {
        let (mut agent, root) = agent();
        agent.cfg.set("model", json!("gpt-4o"));
        agent.cfg.set("model_capabilities", json!({"images": true}));
        agent.refresh_capabilities();
        agent.load_prompt();
        assert!(agent.prompt.contains("<capabilities>"), "{}", agent.prompt);
        assert!(agent.prompt.contains("model: gpt-4o (openai-responses)"));
        assert!(agent.prompt.contains("images: supported"));
        assert!(agent.prompt.contains("video: not supported"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_model_switch_leaves_a_note_with_the_new_capabilities() {
        let (mut agent, root) = agent();
        agent.cfg.set("model", json!("gpt-4o"));
        agent.cfg.set(
            "model_capabilities",
            json!({"images": true, "video": false}),
        );
        agent.announce_model_change("deepseek-v4.1-flash");
        let note = agent.notes.last().expect("a note");
        assert!(note.contains("gpt-4o"), "{note}");
        assert!(note.contains("images: yes"), "{note}");
        assert!(note.contains("video: no"), "{note}");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;

    /// A PNG's magic bytes are all the image part and the stored file's extension look at.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

    fn agent_with_inbox() -> (Agent, Arc<Mutex<Inbox>>, PathBuf) {
        let root = std::env::temp_dir().join(format!("handfree-pending-{}", home::random_hex(6)));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("prompt.md"), "You are a coding agent.\n").unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        agent.cfg.set("model", json!("gpt-4o"));
        agent.cfg.set("model_capabilities", json!({"images": true}));
        agent.refresh_capabilities();
        let inbox = Arc::new(Mutex::new(Inbox::new()));
        agent.set_inbox(inbox.clone());
        (agent, inbox, root)
    }

    /// A message queued with an image while a turn runs is delivered at the next model step: the image is
    /// stored once in the session, the journal's image count matches that folder, and the `delivered`
    /// observation carries the count. Nothing is stored before the message is delivered.
    #[test]
    fn a_queued_message_with_an_image_is_stored_and_journaled_when_it_is_delivered() {
        let (mut agent, inbox, root) = agent_with_inbox();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        agent.set_observer(Box::new(move |kind, data| {
            log.lock().unwrap().push((kind.to_string(), data.clone()));
        }));

        inbox.lock().unwrap().push(
            "look at this".into(),
            vec![("clipboard".into(), PNG.to_vec())],
        );
        assert!(
            crate::export::stored_images(&root).is_empty(),
            "a queued image is not written until its message is delivered"
        );

        agent.deliver_pending();

        let item = agent
            .items
            .last()
            .expect("the message is in the transcript");
        assert_eq!(item["role"], "user");
        assert_eq!(item["content"][0]["type"], "input_text");
        assert_eq!(item["content"][0]["text"], "look at this");
        assert_eq!(item["content"][1]["type"], "input_image");
        let stored = crate::export::stored_images(&root);
        assert_eq!(stored.len(), 1, "one file for the one image: {stored:?}");
        assert_eq!(fs::read(&stored[0]).unwrap(), PNG);
        let name = stored[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.ends_with(".png"), "{name}");

        let journal = fs::read_to_string(root.join("log").join("journal.jsonl")).unwrap();
        let rec: Value =
            serde_json::from_str(journal.lines().last().expect("a journal line")).unwrap();
        assert_eq!(rec["kind"], "user");
        assert_eq!(rec["queued"], json!(true));
        assert_eq!(rec["images"], json!(1));

        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|(kind, data)| kind == "delivered"
                && data["text"] == "look at this"
                && data["images"] == json!(1)),
            "{seen:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A message with images that is taken back before the model's next step is never delivered: no image
    /// file is written, so the session's images folder keeps matching the journal.
    #[test]
    fn a_queued_image_taken_back_writes_no_file() {
        let (mut agent, inbox, root) = agent_with_inbox();
        inbox.lock().unwrap().push(
            "look at this".into(),
            vec![("clipboard".into(), PNG.to_vec())],
        );
        assert!(inbox.lock().unwrap().take_back("look at this"));
        agent.deliver_pending();
        assert!(agent.items.is_empty(), "the message was taken back");
        assert!(crate::export::stored_images(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod parallel_tests {
    use super::*;

    fn wait_command(dir: &Path, mine: &str, other: &str, word: &str) -> String {
        let me = dir.join(mine);
        let you = dir.join(other);
        if cfg!(windows) {
            format!(
                "Set-Content -Path '{}' -Value 'x'; $ok=$false; for($i=0;$i -lt 150;$i++){{ if(Test-Path '{}'){{ $ok=$true; break }}; Start-Sleep -Milliseconds 50 }}; if($ok){{ Write-Output '{}'; exit 0 }} else {{ exit 1 }}",
                me.display(),
                you.display(),
                word
            )
        } else {
            format!(
                "touch '{}'; i=0; while [ $i -lt 150 ]; do if [ -f '{}' ]; then echo '{}'; exit 0; fi; i=$((i+1)); sleep 0.05; done; exit 1",
                me.display(),
                you.display(),
                word
            )
        }
    }

    fn bash_call(id: &str, command: String) -> providers::ToolCall {
        providers::ToolCall {
            call_id: json!(id),
            name: json!("bash"),
            arguments: json!({"command": command, "description": id}).to_string(),
            invalid: None,
        }
    }

    #[test]
    fn independent_bash_calls_run_together_and_results_keep_call_order() {
        let root = std::env::temp_dir().join(format!(
            "handfree-parallel-{}-{}",
            std::process::id(),
            home::random_hex(4)
        ));
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        let mut agent = Agent::open(&root).unwrap();
        agent.log_to_stderr = false;
        agent.cfg.set("workdir", json!(work.display().to_string()));
        agent.cfg.set("bash_timeout_s", json!(10));
        // Parallel execution is opt-in: the default config keeps bash calls sequential.
        assert_eq!(agent.tool_concurrency(), 1);
        agent.cfg.set("tool_concurrency", json!(2));
        assert_eq!(agent.tool_concurrency(), 2);
        agent.cfg.set("tool_concurrency", json!(0));
        assert_eq!(agent.tool_concurrency(), 1);
        agent.cfg.set("tool_concurrency", json!("not a number"));
        assert_eq!(agent.tool_concurrency(), 1);
        agent.cfg.set("tool_concurrency", json!(99));
        assert_eq!(agent.tool_concurrency(), 16);
        agent.cfg.set("tool_concurrency", json!(2));

        // Each command waits for the other's marker: only commands running at the same time can both succeed.
        let calls = vec![
            bash_call("call_a", wait_command(&work, "a.mark", "b.mark", "A-DONE")),
            bash_call("call_b", wait_command(&work, "b.mark", "a.mark", "B-DONE")),
        ];
        agent.run_parallel_tool_calls(&calls, 2).unwrap();

        assert_eq!(agent.items.len(), 2);
        assert_eq!(agent.items[0]["call_id"], json!("call_a"));
        assert_eq!(agent.items[1]["call_id"], json!("call_b"));
        let first = agent.items[0]["output"].as_str().unwrap_or_default();
        let second = agent.items[1]["output"].as_str().unwrap_or_default();
        assert!(
            first.contains("A-DONE") && first.contains("[exit 0"),
            "{first}"
        );
        assert!(
            second.contains("B-DONE") && second.contains("[exit 0"),
            "{second}"
        );
        assert_eq!(agent.meta["bash_calls"], json!(2));
        let journal = fs::read_to_string(root.join("log").join("journal.jsonl")).unwrap();
        let kinds: Vec<String> = journal
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|v| v["kind"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            kinds,
            ["tool_call", "tool_result", "tool_call", "tool_result"]
        );
        let _ = fs::remove_dir_all(&root);
    }
}
