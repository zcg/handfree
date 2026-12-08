//! The interactive session: the input stays at the bottom while the model works in a background thread. Enter while
//! it works queues a message for its next step; Esc or Ctrl-C stops the turn; Ctrl-D quits when idle.
//!
//! This is FreeHand's `Interactive` (ui.py), the host `tui.py` draws for: it owns the agent, turns what the agent
//! reports into the thread in the log, and answers the input area's questions (what the model is doing, what the
//! footer shows, what a paste stands for).

use super::{duration, style, InputArea, Line, Pick, Read, ScreenLog, Style};
use crossterm::{cursor, queue, terminal};
use std::io::Write;
use crate::agent::{Agent, Stop};
use crate::inputs;
use crate::meter;
use crate::session;
use crate::settings;
use crate::{cancel, home, platform, pyjson, usercommands};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The dot, the pipe, the branch and the close the thread is drawn with.
const DOT: &str = "●";
const PIPE: &str = " │";
const BRANCH: &str = " ├─ ";
const CLOSE: &str = " ╰─ ";
/// What a reply's rows carry under the thread, after its first row's branch.
const REST: &str = " │  ";
const SCROLLBACK_LINES: usize = 5000;

/// What the input area asks the session.
pub trait Host {
    fn busy(&self) -> bool;
    fn palette(&self) -> &'static style::Palette;
    /// Print what the turn's thread has queued into `log`, the log the input area draws. This is the only path
    /// from the model to the screen, so the input loop calls it on every pass while a turn runs.
    fn drain(&mut self, log: &mut ScreenLog);
    /// The activity line while the model works, laid out for `log`'s width.
    fn activity(&mut self, log: &ScreenLog) -> Vec<Line>;
    /// How many rows the activity line takes.
    fn activity_rows(&self) -> usize;
    /// (model and effort, share of the context window, what follows the bar).
    fn footer_parts(&self) -> (String, Option<f64>, String);
    fn interrupt(&mut self);
    fn on_paste(&mut self, log: &mut ScreenLog, data: &str) -> String;
    /// Ctrl-V: the token to insert for the image on the clipboard. `None` when the clipboard holds no image (the
    /// input area says so); an empty token when the image was refused, which the session has already said why.
    fn paste_image(&mut self, log: &mut ScreenLog) -> Option<String>;
    fn expand_last(&mut self);
    fn take_back(&mut self) -> Option<String>;
    fn queued(&self) -> usize;
    fn mouse_capture(&self) -> bool;
    /// What the text stands for, as it goes to the model.
    fn expand_pastes(&self, text: &str) -> String;
    /// What ↑ brings back of a sent message.
    fn for_history(&self, text: &str) -> String;
    /// Draw the log again at a new width.
    fn reflow(&mut self, width: usize);
}

/// What the agent's observer tells the session while a turn runs.
#[derive(Default)]
struct Live {
    /// What the model is doing, for the activity line.
    doing: String,
    /// What a running command is, and when it started.
    tool: Option<(String, String)>,
    /// The characters streamed so far this turn.
    stream_chars: usize,
    /// Whether the reply has started (so the next text goes on a new line).
    writing: bool,
    /// Whether a tool call is on screen with its result still to come.
    open_tool: bool,
    /// The log line the turn's last block started on, to draw it again when it grows.
    block: Option<(usize, String)>,
}

/// The session.
pub struct Interactive {
    dir: PathBuf,
    cwd: PathBuf,
    agent: Agent,
    /// The screen's log lives in the input area, which is what draws it; the session prints into it by being
    /// handed it (`print`, `drain`, and every method that takes `log`). One log, as FreeHand has one: what the
    /// model prints and what the person sees cannot then be two different things.
    live: Arc<Mutex<Live>>,
    /// Printed by the working thread, read by the one that draws.
    events: Arc<Mutex<Vec<(String, Value)>>>,
    /// Set by the working thread once the turn is over, cleared by `drain` when it has shown the closing line.
    turn_finished: Arc<AtomicBool>,
    /// The reply as it streams: a block is held until it is whole, then drawn as Markdown.
    reply: super::markdown::Stream,
    /// Whether a block of the reply has been drawn: the next one is separated by a single thread row.
    in_reply: bool,
    busy: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    turn_t0: f64,
    queued: Vec<String>,
    sent_as: Vec<(String, String)>,
    images: Vec<(String, Vec<u8>)>,
    image_paths: Vec<(usize, String)>,
    pastes: Vec<(usize, String)>,
    /// Until the next request reports real usage, the estimate after a context edit.
    context_estimate: Option<(f64, i64)>,
    theme: &'static str,
    theme_setting: String,
    mouse: bool,
    bar_kind: meter::Kind,
    vim: bool,
    /// What a stopped turn left for the next read.
    prefill: String,
    /// The first message, sent at once.
    first: Option<String>,
    /// Whether the session's own instructions have gone in (the first message carries them).
    fresh: bool,
    /// Whether a title has been asked for: one try per session opened, a failed one is not repeated.
    titling: bool,
}

impl Interactive {
    pub fn open(dir: &Path, cwd: &Path, overrides: &Map<String, Value>, first: Option<String>) -> Result<Interactive, String> {
        let mut agent = Agent::open(dir).map_err(|e| format!("cannot open the session {}: {e}", dir.display()))?;
        agent.log_to_stderr = false;
        agent.login_hint = "/login".into(); // a failed sign-in is fixed from here, without leaving
        let resumed = agent.start()?;
        agent.cfg.update(overrides);
        let settings = settings::load_settings();
        let theme_setting = settings.get("theme").and_then(Value::as_str).unwrap_or("auto").to_string();
        let theme = style::detect(Some(&theme_setting), None);
        let bar_kind = settings.get("context_bar").and_then(Value::as_str).and_then(meter::Kind::parse).unwrap_or(meter::Kind::Wide);
        let fresh = !resumed || agent.items.is_empty();
        let mut interactive = Interactive {
            dir: dir.to_path_buf(),
            cwd: cwd.to_path_buf(),
            agent,
            live: Arc::new(Mutex::new(Live::default())),
            events: Arc::new(Mutex::new(Vec::new())),
            turn_finished: Arc::new(AtomicBool::new(false)),
            reply: super::markdown::Stream::new(),
            in_reply: false,
            busy: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            turn_t0: 0.0,
            queued: Vec::new(),
            sent_as: Vec::new(),
            images: Vec::new(),
            image_paths: Vec::new(),
            pastes: Vec::new(),
            context_estimate: None,
            theme,
            theme_setting,
            mouse: settings.get("mouse").and_then(Value::as_bool).unwrap_or(true),
            bar_kind,
            vim: settings.get("editor_mode").and_then(Value::as_str) == Some("vim"),
            prefill: String::new(),
            first: first.clone(),
            fresh,
            titling: false,
        };
        if first.is_some() && settings::credentials_problem(&interactive.agent.cfg).is_some() {
            // the message waits in the input while the person signs in first
            interactive.prefill = first.unwrap_or_default();
            interactive.first = None;
        }
        Ok(interactive)
    }

    /// The commands the `/` menu lists: the session's own, then the ones that are messages (yours, the project's
    /// when it is trusted, the skills by name).
    pub fn menu_commands(&self) -> Vec<(String, String)> {
        let mut commands = COMMANDS.iter().map(|(name, about)| (name.to_string(), about.to_string())).collect::<Vec<_>>();
        let taken: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
        for command in usercommands::available(&self.cwd, self.trusted(), &taken) {
            let about = if command.kind == usercommands::Kind::Skill { format!("{} (skill)", command.description) } else { command.description };
            commands.push((format!("/{}", command.name), about));
        }
        commands
    }

    pub fn trusted(&self) -> bool {
        self.agent.cfg.get("project_instructions") != &Value::Bool(false)
    }

    fn print(log: &mut ScreenLog, line: &Line) {
        let mut text = String::new();
        for (st, part) in &line.parts {
            text.push_str(&st.ansi());
            text.push_str(part.replace("\r\n", "\n").trim_end_matches('\r'));
            text.push_str("\x1b[0m");
        }
        text.push('\n');
        log.write(&text);
    }

    fn say(log: &mut ScreenLog, p: &style::Palette, text: &str, role: &str) {
        let colour = match role {
            "err" => p.err,
            "warn" => p.warn,
            "ok" => p.ok,
            "dim" => p.dim,
            _ => p.text,
        };
        let mut line = Line::new();
        line.add(" ", Style::default());
        line.add(text, Style::fg(colour));
        Self::print(log, &line);
    }

    fn user(log: &mut ScreenLog, p: &style::Palette, text: &str, labels: &[String]) {
        let mut line = Line::new();
        line.add(&format!("{DOT} "), Style { fg: Some(p.accent.to_string()), bold: true, ..Style::default() });
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                line.add(&format!("\n{PIPE} "), Style::fg(p.rule));
            }
            line.add(part, Style::default());
        }
        for label in labels {
            line.add(&format!("\n{PIPE} "), Style::fg(p.rule));
            line.add(&format!("[{label}]"), Style::fg(p.dim));
        }
        Self::print(log, &line);
        log.marks.push(log.mark() - 1);
    }

    fn close_turn(log: &mut ScreenLog, p: &style::Palette, text: &str, ok: bool) {
        let mut line = Line::new();
        line.add(CLOSE, Style::fg(p.rule));
        line.add(if ok { "✓ " } else { "✗ " }, Style::fg(if ok { p.ok } else { p.err }));
        line.add(text, Style::fg(p.dim));
        Self::print(log, &line);
    }

    /// What the agent reports, turned into the thread in the log. Runs on the working thread, so it only queues
    /// what to print; `drain` prints it on the thread that draws.
    fn observe(kind: &str, data: &Value, live: &Arc<Mutex<Live>>, events: &Arc<Mutex<Vec<(String, Value)>>>) {
        {
            let mut live = live.lock().unwrap();
            match kind {
                "model_call" => {
                    live.doing = "Thinking".into();
                    live.writing = false;
                }
                "stream" => {
                    let event = data["event"].as_str().unwrap_or_default();
                    if event == "response.output_text.delta" {
                        let delta = data["data"]["delta"].as_str().unwrap_or_default();
                        live.stream_chars += delta.chars().count();
                        if !live.writing {
                            live.writing = true;
                            live.doing = "Writing".into();
                            live.block = None;
                        }
                        events.lock().unwrap().push(("text".into(), json!(delta)));
                    } else if event == "response.reasoning_summary_text.delta" {
                        live.doing = "Thinking".into();
                    }
                }
                "tool_start" => {
                    let name = data["name"].as_str().unwrap_or_default().to_string();
                    let args = &data["args"];
                    let shown = args["description"].as_str().or_else(|| args["command"].as_str()).unwrap_or(name.as_str()).to_string();
                    live.doing = if name == "bash" { "Running a command".into() } else { format!("Calling {name}") };
                    live.tool = Some((name.clone(), shown.clone()));
                    live.writing = false;
                    live.block = None;
                    events.lock().unwrap().push(("tool".into(), json!({"name": name, "shown": shown})));
                }
                "tool_end" => {
                    live.tool = None;
                    live.doing = "Thinking".into();
                    let result = data["result"].as_str().unwrap_or_default().to_string();
                    events.lock().unwrap().push(("result".into(), json!(result)));
                }
                "retry" => {
                    live.doing = format!("Retrying: {}", data["reason"].as_str().unwrap_or_default());
                    events.lock().unwrap().push(("retry".into(), data.clone()));
                }
                "transport_fallback" => {
                    live.doing = "Reconnecting".into();
                    events.lock().unwrap().push(("note".into(), json!("The connection dropped; trying again.")));
                }
                "compaction_start" => live.doing = "Compacting the context".into(),
                "compaction" => events.lock().unwrap().push(("compaction".into(), data.clone())),
                "compaction_failed" => events.lock().unwrap().push(("note".into(), json!(format!("Compaction failed: {}", data["error"].as_str().unwrap_or_default())))),
                "transcript_edit" => events.lock().unwrap().push(("transcript_edit".into(), data.clone())),
                "log" => {}
                _ => {}
            }
        }
    }

    /// Print what the working thread queued, in order, into `log` — the one the input area draws, which is not
    /// the session's own. Everything the model does reaches the screen only here.
    fn drain(&mut self, log: &mut ScreenLog) {
        let queued = std::mem::take(&mut *self.events.lock().unwrap());
        // The turn's last word is `turn`: if the thread has finished and its closing line is not in this batch, the
        // loop is not draining while the turn runs, and the reply was never shown. That is invisible to a build and
        // to any test that does not run a turn, so make it loud in a debug build.
        debug_assert!(
            queued.iter().any(|(kind, _)| kind == "turn") || !self.turn_finished.load(Ordering::SeqCst),
            "the turn ended but its output was never drained: `read` must call `drain` on every pass"
        );
        if queued.iter().any(|(kind, _)| kind == "turn") {
            self.turn_finished.store(false, Ordering::SeqCst);
        }
        let p = self.palette();
        for (kind, data) in queued {
            match kind.as_str() {
                "text" => {
                    let delta = data.as_str().unwrap_or_default();
                    for rows in self.reply.push(delta, log.width, BRANCH, REST, &p) {
                        self.reply_block(log, &p, rows);
                    }
                }
                "tool" => {
                    self.flush_reply(log, &p);
                    let name = data["name"].as_str().unwrap_or_default();
                    let mut line = Line::new();
                    line.add(BRANCH, Style::fg(p.rule));
                    line.add(&data["shown"].as_str().unwrap_or_default().to_string(), Style::default());
                    Self::print(log, &line);
                    let _ = name;
                }
                "result" => {
                    self.flush_reply(log, &p);
                    let result = data.as_str().unwrap_or_default();
                    let mut lines = result.trim_end().split('\n');
                    let first = lines.next().unwrap_or_default();
                    let mut line = Line::new();
                    line.add(CLOSE, Style::fg(p.rule));
                    line.add(&style::fit(first, log.width.saturating_sub(6).max(10)), Style::fg(p.dim));
                    Self::print(log, &line);
                    for extra in lines.take(3) {
                        let mut line = Line::new();
                        line.add(&format!("{PIPE}    "), Style::fg(p.rule));
                        line.add(&style::fit(extra, log.width.saturating_sub(8).max(10)), Style::fg(p.dim));
                        Self::print(log, &line);
                    }
                }
                "retry" => {
                    self.flush_reply(log, &p);
                    let mut line = Line::new();
                    line.add(BRANCH, Style::fg(p.rule));
                    line.add(&format!("retrying: {} (in {}s)", data["reason"].as_str().unwrap_or_default(), pyjson::fmt_g(data["wait_s"].as_f64().unwrap_or(0.0))), Style::fg(p.warn));
                    Self::print(log, &line);
                }
                "note" => {
                    self.flush_reply(log, &p);
                    Self::say(log, p, data.as_str().unwrap_or_default(), "dim");
                }
                "compaction" => {
                    self.flush_reply(log, &p);
                    let mut line = Line::new();
                    line.add(BRANCH, Style::fg(p.rule));
                    line.add(&format!("context compacted ({} → {} items)", data["old_items"], data["new_items"]), Style::fg(p.dim));
                    Self::print(log, &line);
                }
                "turn" => {
                    self.flush_reply(log, &p);
                    let ok = data["ok"].as_bool().unwrap_or(false);
                    let text = data["text"].as_str().unwrap_or_default().to_string();
                    Self::close_turn(log, p, &text, ok);
                    if ok && !self.titling && session::auto_titles() {
                        // one small call of its own, in a thread: the session goes on meanwhile
                        self.titling = true;
                        let dir = self.dir.clone();
                        std::thread::spawn(move || {
                            session::auto_title(&dir);
                        });
                    }
                }
                "transcript_edit" => {
                    self.flush_reply(log, &p);
                    self.context_edited(log, &data);
                }
                _ => {}
            }
        }
    }

    /// The share of the context window the last request used, or `None` before the first one.
    fn context_level(&self) -> Option<f64> {
        let window = self.agent.cfg.number("context_window")?;
        let used = self.agent.meta.get("last_context_tokens").and_then(Value::as_f64).unwrap_or(0.0);
        if used <= 0.0 {
            return None;
        }
        if let Some((share, at)) = self.context_estimate {
            if Some(at) == self.agent.meta.get("last_context_tokens").and_then(Value::as_i64) {
                return Some(share);
            }
        }
        Some((used / window).min(1.0))
    }

    /// A context edit: the bar shows the runtime's token estimate until the next request reports real usage, and
    /// the stage plays when the move is big enough to see it.
    fn context_edited(&mut self, log: &mut ScreenLog, data: &Value) {
        let before = self.context_level();
        let window = self.agent.cfg.number("context_window");
        let after_tokens = data["tokens_after_est"].as_f64();
        if let (Some(_), Some(window), Some(tokens)) = (before, window, after_tokens) {
            let after = (tokens / window).min(1.0);
            self.context_estimate = Some((after, self.agent.meta.get("last_context_tokens").and_then(Value::as_i64).unwrap_or(0)));
            let note = crate::export::edit_note(data);
            let p = self.palette();
            let mut line = Line::new();
            line.add(" ◆ ", Style::fg(p.text));
            line.add("The model edited its own context", Style { fg: Some(p.text.to_string()), bold: true, ..Style::default() });
            line.add(&format!(" · {note}"), Style::fg(p.dim));
            Self::print(log, &line);
        }
    }

    /// Draw one whole block of the reply. The first block of a reply takes the branch; every later one is separated
    /// from the last by a single thread row, as FreeHand's `reply` does (ui.py:713-725): one row between blocks, and
    /// nothing blank inside or around them.
    fn reply_block(&mut self, log: &mut ScreenLog, p: &style::Palette, rows: Vec<Line>) {
        if rows.is_empty() {
            return;
        }
        if self.in_reply {
            let mut gap = Line::new();
            gap.add(PIPE, Style::fg(p.rule));
            Self::print(log, &gap);
        }
        self.in_reply = true;
        for row in rows {
            Self::print(log, &row);
        }
    }

    /// Draw the block still held when something else is printed, or the turn ends.
    fn flush_reply(&mut self, log: &mut ScreenLog, p: &style::Palette) {
        let rows = self.reply.finish(log.width, BRANCH, REST, p);
        for block in rows {
            self.reply_block(log, p, block);
        }
    }

    /// Start a turn in a thread of its own; the input keeps drawing and taking keys meanwhile.
    fn start_turn(&mut self, text: String, images: Vec<(String, Vec<u8>)>) {
        cancel::clear();
        self.in_reply = false;
        self.busy.store(true, Ordering::SeqCst);
        self.stopping.store(false, Ordering::SeqCst);
        self.turn_t0 = home::now();
        *self.live.lock().unwrap() = Live { doing: "Thinking".into(), ..Live::default() };
        let (live, events, busy, stopping) = (self.live.clone(), self.events.clone(), self.busy.clone(), self.stopping.clone());
        self.turn_finished.store(false, Ordering::SeqCst);
        let finished = self.turn_finished.clone();
        let dir = self.dir.clone();
        let t0 = self.turn_t0;
        let mut text = text;
        if self.fresh {
            text = session::context_block(&self.cwd, self.trusted(), self.agent.cfg.text("shell")) + &text;
            self.fresh = false;
        }
        std::thread::spawn(move || {
            let mut agent = match Agent::open(&dir) {
                Ok(agent) => agent,
                Err(e) => {
                    events.lock().unwrap().push(("note".into(), json!(format!("cannot open the session: {e}"))));
                    finished.store(true, Ordering::SeqCst);
                    busy.store(false, Ordering::SeqCst);
                    return;
                }
            };
            agent.log_to_stderr = false;
            agent.login_hint = "/login".into();
            if agent.start().is_err() {
                events.lock().unwrap().push(("note".into(), json!("the session could not be loaded")));
                finished.store(true, Ordering::SeqCst);
                busy.store(false, Ordering::SeqCst);
                return;
            }
            {
                let (live, events) = (live.clone(), events.clone());
                agent.set_observer(Box::new(move |kind, data| Interactive::observe(kind, data, &live, &events)));
            }
            // The turn goes through `submit` either way, so it takes the session lock, syncs, flushes the harness
            // notes, journals the message and saves the transcript; with images, the message is the text and then
            // the pictures, as `agent.py` builds it.
            let mut parts: Vec<Value> = Vec::new();
            for (_, data) in &images {
                if let Some(part) = inputs::image_part(data) {
                    // kept with the session, as the export and the page read them back: one file per part, so the
                    // folder and the journal's image count stay in step
                    crate::export::store_image(&dir, data);
                    parts.push(part);
                }
            }
            let outcome = if parts.is_empty() { agent.submit(&text) } else { agent.submit_with_images(&text, &parts) };
            report(outcome, &events, &stopping, t0);
            finished.store(true, Ordering::SeqCst);
            busy.store(false, Ordering::SeqCst);
        });
    }

    fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// What the input area is built from: the file index, the history file and the log.
    /// The pieces the input area is built from. Its log is the one log: the session prints into it, the area
    /// draws it.
    pub fn parts(&self) -> (inputs::FileIndex, inputs::ProjectHistory, ScreenLog) {
        (
            inputs::FileIndex::new(&self.cwd),
            inputs::ProjectHistory::new(&crate::home::home().join("history"), &self.cwd),
            ScreenLog::new(),
        )
    }

    /// What is waiting for the model's next step.
    fn queue(&mut self, text: String) {
        self.sent_as.push((text.clone(), text.clone()));
        self.queued.push(text);
    }

    fn size_text(n: usize) -> String {
        if n >= 1_000_000 {
            format!("{:.1} MB", n as f64 / 1e6)
        } else if n >= 1000 {
            format!("{:.0} KB", n as f64 / 1e3)
        } else {
            format!("{n} B")
        }
    }

    fn add_image(&mut self, log: &mut ScreenLog, data: Vec<u8>, label: &str) -> String {
        let limit = self.agent.cfg.number("image_max_bytes").unwrap_or(4_000_000.0) as usize;
        if crate::export::image_mime(&data).is_empty() {
            Self::flash(log, self.palette(), &format!("{label} is not a png, jpeg, gif or webp image"));
            return String::new();
        }
        if data.len() > limit {
            Self::flash(log, self.palette(), &format!("{label} is {}, above the {} limit", Self::size_text(data.len()), Self::size_text(limit)));
            return String::new();
        }
        self.images.push((label.to_string(), data));
        format!("[Image #{}]", self.images.len())
    }

    fn flash(log: &mut ScreenLog, p: &style::Palette, text: &str) {
        Self::say(log, p, text, "warn");
    }

    /// What the model receives: pasted text expanded, `[Image #n]` and named image files attached. Returns
    /// (text, images as (label, bytes), attachment labels to show, problems).
    fn compose(&mut self, text: &str) -> (String, Vec<(String, Vec<u8>)>, Vec<String>, Vec<String>) {
        let text = self.expand_pastes(text);
        let mut images = Vec::new();
        let mut labels = Vec::new();
        let mut seen: Vec<usize> = Vec::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find("[Image #") {
            let tail = &rest[at + 8..];
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            let Some(n) = digits.parse::<usize>().ok().filter(|_| tail[digits.len()..].starts_with(']')) else {
                rest = &rest[at + 8..];
                continue;
            };
            if !seen.contains(&n) && n >= 1 && n <= self.images.len() {
                seen.push(n);
                let (label, data) = self.images[n - 1].clone();
                labels.push(format!("[Image #{n}] {label} · {}", Self::size_text(data.len())));
                images.push((label, data));
            }
            rest = &rest[at + 8 + digits.len() + 1..];
        }
        let max = self.agent.cfg.number("image_max_bytes").unwrap_or(4_000_000.0) as usize;
        let (found, problems) = inputs::find_images(&text, &self.cwd, max);
        for (path, _) in found {
            if let Ok(data) = std::fs::read(&path) {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                labels.push(format!("{name} · {}", Self::size_text(data.len())));
                images.push((name, data));
            }
        }
        (text, images, labels, problems)
    }

    /// What is typed: a `!command`, a `/command`, a command of your own that is a message, or a message.
    fn handle(&mut self, area: &mut InputArea, text: &str) -> Option<Read> {
        let stripped = text.trim();
        let literal = text.chars().next().is_some_and(char::is_whitespace);
        if !literal && stripped.starts_with('!') {
            self.shell(area, stripped);
            return None;
        }
        let cmd = if literal || stripped.is_empty() { String::new() } else { stripped.split_whitespace().next().unwrap_or_default().to_string() };
        let mut stripped = stripped.to_string();
        if let Some((alias, to)) = ALIASES.iter().find(|(a, _)| *a == cmd) {
            stripped = format!("{to}{}", &stripped[alias.len()..]);
        }
        let cmd = ALIASES.iter().find(|(a, _)| *a == cmd).map_or(cmd, |(_, to)| to.to_string());
        if stripped.starts_with('/') && COMMANDS.iter().any(|(name, _)| *name == cmd) {
            if self.busy() && !BUSY_OK.contains(&cmd.as_str()) {
                // it cannot run mid-turn; back in the input, Enter runs it once the model is done
                self.prefill = stripped.clone();
                Self::say(&mut area.log, self.palette(), &format!("{cmd} runs once the model is done; it is back in the input (esc stops the model)"), "dim");
                return None;
            }
            return self.command(area, &stripped, &cmd);
        }
        let mut model_text = None;
        if is_command_name(&cmd) {
            // a command of your own, a skill by name, /init or /review: its text is the message
            let taken: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
            model_text = usercommands::expand(&self.cwd, &stripped, self.trusted(), &taken);
        }
        if model_text.is_none() && is_command_name(&cmd) {
            let near = self.menu_commands().into_iter().find(|(name, _)| name.starts_with(&cmd) || name.contains(cmd.trim_start_matches('/')));
            Self::say(&mut area.log, self.palette(), &format!("No command {cmd}.{} /help lists them; a space first sends it to the model.", near.map_or(String::new(), |(n, _)| format!(" Did you mean {n}?"))), "warn");
            self.prefill = stripped;
            return None;
        }
        if !self.busy() {
            if let Some(problem) = settings::credentials_problem(&self.agent.cfg) {
                // the message waits in the input while the person signs in
                self.prefill = text.to_string();
                Self::say(&mut area.log, self.palette(), &problem, "warn");
                Self::say(&mut area.log, self.palette(), "Run `tokencode login` in another terminal, then press Enter to send your message.", "dim");
                return None;
            }
        }
        let (model_text, images, labels, problems) = self.compose(model_text.as_deref().unwrap_or(text));
        if self.busy() {
            if !images.is_empty() {
                Self::say(&mut area.log, self.palette(), "Images go with a new message once the model is done (esc stops it); your message is back in the input.", "warn");
                self.prefill = text.to_string();
                return None;
            }
            self.queue(model_text);
            return None;
        }
        Self::user(&mut area.log, self.palette(), &stripped, &labels);
        for note in problems {
            Self::say(&mut area.log, self.palette(), &note, "warn");
        }
        self.start_turn(model_text, images);
        None
    }

    /// `!command` runs in your shell and the model gets the output with your next message; `!!command` only runs.
    fn shell(&mut self, area: &mut InputArea, text: &str) {
        let share = !text.starts_with("!!");
        let command = if share { text[1..].trim() } else { text[2..].trim() }.to_string();
        if command.is_empty() {
            return;
        }
        let limit = self.agent.cfg.number("tool_output_max_chars").unwrap_or(40000.0) as usize;
        let first = command.lines().next().unwrap_or_default();
        let label = format!("Running {}", first.chars().take(48).collect::<String>());
        let chunks: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let tail_chunks = chunks.clone();
        let tail = Box::new(move || inputs::shown_so_far(&tail_chunks.lock().unwrap(), 200_000));
        let (program, args) = crate::platform::shell(self.agent.cfg.text("shell")).map_or(("sh".to_string(), vec!["-c".to_string()]), |s| (s.program.display().to_string(), s.args.clone()));
        let work = Box::new({
            let (command, cwd, chunks) = (command.clone(), self.cwd.clone(), chunks.clone());
            move || inputs::run_shell(&command, &cwd, None, limit, None, Some(&mut chunks.lock().unwrap()))
        });
        let (done, got) = super::wait(&mut area.log, self.palette(), &label, work, Some(tail));
        let _ = (program, args);
        if !done {
            Self::say(&mut area.log, self.palette(), &format!("stopped: {}", first.chars().take(60).collect::<String>()), "warn");
            return;
        }
        let Some(Ok((rc, output))) = got else {
            Self::say(&mut area.log, self.palette(), "The command could not be run.", "err");
            return;
        };
        let p = self.palette();
        let mut line = Line::new();
        line.add(BRANCH, Style::fg(p.rule));
        line.add("$ ", Style::fg(p.shell));
        line.add(&command, Style::default());
        line.add(&format!("  [exit {rc}]"), Style::fg(if rc == 0 { p.dim } else { p.err }));
        Self::print(&mut area.log, &line);
        for out in output.trim_end().split('\n').take(8) {
            let mut line = Line::new();
            line.add(&format!("{PIPE}    "), Style::fg(p.rule));
            line.add(&style::fit(out, area.log.width.saturating_sub(8).max(10)), Style::fg(p.dim));
            Self::print(&mut area.log, &line);
        }
        if !share {
            return;
        }
        let shared = format!("I ran this command myself:\n$ {command}\n{}\n[exit {rc}]", output.trim_end());
        if self.busy() {
            self.queue(shared);
        } else {
            self.agent.append_note(&shared);
        }
        let later = if self.busy() { "at its next step" } else { "with your next message" };
        Self::say(&mut area.log, self.palette(), &format!("The model will see this output {later} (!! runs without sharing)."), "dim");
    }

    /// One of the session's own `/commands`. `Some(Read::Quit)` ends the session.
    fn command(&mut self, area: &mut InputArea, text: &str, cmd: &str) -> Option<Read> {
        let rest = text[cmd.len()..].trim();
        let p = self.palette();
        let mut echo = Line::new();
        echo.add(" ", Style::default());
        echo.add(text, Style::fg(p.dim));
        Self::print(&mut area.log, &echo);
        match cmd {
            "/quit" => return Some(Read::Quit),
            "/help" => {
                for (group, items) in COMMAND_GROUPS.iter() {
                    let mut line = Line::new();
                    line.add(&format!(" {group}"), Style::bold());
                    Self::print(&mut area.log, &line);
                    for (name, about) in items.iter() {
                        let mut line = Line::new();
                        line.add(&format!("   {name}  "), Style::fg(p.accent));
                        line.add(about, Style::fg(p.dim));
                        Self::print(&mut area.log, &line);
                    }
                }
                Self::say(&mut area.log, self.palette(), "? on an empty input lists the keys.", "dim");
            }
            "/status" => {
                let m = self.agent.meta.clone();
                let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
                let share = self.context_level().map(|s| format!("{:.0}% of the window", s * 100.0)).unwrap_or_else(|| "not reported yet".into());
                Self::say(&mut area.log, self.palette(), &format!("{} · {} · context {} ({share})", self.agent.cfg.model(), self.agent.cfg.text_or("reasoning_effort", "none"), crate::export::kfmt(get("last_context_tokens") as f64)), "dim");
                Self::say(&mut area.log, self.palette(), &format!("session in {} out {} · {} model calls · {} tool calls", crate::export::kfmt(get("input_tokens") as f64), crate::export::kfmt(get("output_tokens") as f64), get("turn"), get("tool_calls")), "dim");
                if let Some(problem) = settings::credentials_problem(&self.agent.cfg) {
                    Self::say(&mut area.log, self.palette(), &problem, "warn");
                }
            }
            "/usage" => {
                let m = &self.agent.meta;
                let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
                let cost = if m.get("cost_known").map_or(true, crate::config::truthy) { format!(" · ${:.2}", m.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)) } else { String::new() };
                Self::say(&mut area.log, self.palette(), &format!("in {} (cached {}) · out {}{cost}", crate::export::kfmt(get("input_tokens") as f64), crate::export::kfmt(get("cached_tokens") as f64), crate::export::kfmt(get("output_tokens") as f64)), "dim");
                Self::say(&mut area.log, self.palette(), &format!("Your plan's usage page: {}", crate::auth::USAGE_URL), "dim");
            }
            "/model" => self.model_picker(area, rest),
            "/effort" => {
                let levels = ["low", "medium", "high", "xhigh", "max"];
                let rows: Vec<(String, String)> = levels.iter().map(|l| (l.to_string(), String::new())).collect();
                if let Pick::Row(i) = super::select(&mut area.log, &p, "Reasoning effort", &rows, "", levels.iter().position(|l| *l == self.agent.cfg.text_or("reasoning_effort", "high")).unwrap_or(2), false, None, &[], "") {
                    self.set_config(area, "reasoning_effort", json!(levels[i]));
                }
            }
            "/thinking" => {
                let on = !self.agent.cfg.flag("show_thinking", false);
                self.set_config(area, "show_thinking", json!(on));
                Self::say(&mut area.log, self.palette(), if on { "Reasoning summaries are shown." } else { "Reasoning summaries are left out." }, "dim");
            }
            "/theme" => {
                let names = ["auto", "dark", "light"];
                let rows: Vec<(String, String)> = names.iter().map(|n| (n.to_string(), String::new())).collect();
                if let Pick::Row(i) = super::select(&mut area.log, &p, "Colours", &rows, "auto follows the terminal's background", names.iter().position(|n| *n == self.theme_setting).unwrap_or(0), false, None, &[], "") {
                    self.theme_setting = names[i].to_string();
                    self.theme = style::detect(Some(&self.theme_setting), None);
                    let _ = settings::save_setting("theme", json!(names[i]));
                    Self::say(&mut area.log, self.palette(), &format!("Colours: {}", names[i]), "dim");
                }
            }
            "/vim" => {
                self.vim = !self.vim;
                let _ = settings::save_setting("editor_mode", json!(if self.vim { "vim" } else { "emacs" }));
                Self::say(&mut area.log, self.palette(), if self.vim { "Vim keys in the input." } else { "The usual keys in the input." }, "dim");
            }
            "/mouse" => {
                self.mouse = !self.mouse;
                let _ = settings::save_setting("mouse", json!(self.mouse));
                Self::say(&mut area.log, self.palette(), if self.mouse { "Mouse capture on: the wheel scrolls, a drag copies." } else { "Mouse capture off: the terminal's own selection works." }, "dim");
            }
            "/new" => {
                Self::say(&mut area.log, self.palette(), "Starting a new session is done from the command line: quit (Ctrl-D) and run `tokencode` again.", "dim");
            }
            "/rename" => {
                if rest.is_empty() {
                    Self::say(&mut area.log, self.palette(), "Give the title after /rename.", "warn");
                } else if let Err(e) = session::set_title(&self.dir, rest) {
                    Self::say(&mut area.log, self.palette(), &format!("Not renamed: {e}"), "err");
                } else {
                    Self::say(&mut area.log, self.palette(), &format!("Renamed to {rest}."), "dim");
                }
            }
            "/resume" | "/fork" | "/export" | "/diff" | "/undo" | "/copy" | "/context" | "/login" | "/logout" | "/mcp" | "/skills" => {
                Self::say(&mut area.log, self.palette(), &format!("{cmd} is not part of the interactive session; run `tokencode {}` in a terminal.", cmd.trim_start_matches('/')), "dim");
            }
            _ => {}
        }
        None
    }

    fn set_config(&mut self, _area: &mut InputArea, key: &str, value: Value) {
        self.agent.cfg.set(key, value.clone());
        let path = self.dir.join("config.json");
        if let Some(Value::Object(mut cfg)) = home::read_json(&path) {
            cfg.insert(key.to_string(), value.clone());
            let _ = home::atomic_write_json(&path, &Value::Object(cfg));
        }
        let _ = session::save_session_setting(&self.agent.cfg.0, key, value);
    }

    /// /model and Alt-P: the models this session's provider offers, plus what was typed.
    fn model_picker(&mut self, area: &mut InputArea, _typed: &str) {
        let p = self.palette();
        let current = self.agent.cfg.model();
        let mut rows: Vec<(String, String)> = vec![(current.clone(), "this session's model".to_string())];
        if let Ok(models) = crate::models::refresh_models("", &self.agent.cfg.text_or("api_base", ""), &self.agent.cfg.text_or("provider", "openai-responses")) {
            for model in models {
                let name = model["id"].as_str().or_else(|| model["name"].as_str()).unwrap_or_default().to_string();
                if !name.is_empty() && name != current {
                    rows.push((name, String::new()));
                }
            }
        }
        let pick = super::select(&mut area.log, &p, "Switch the model", &rows, "Enter picks · typing filters", 0, true, Some(("Use “{}”", "the model as typed")), &[], "");
        let name = match pick {
            Pick::Row(i) => rows[i].0.clone(),
            Pick::Typed(text) => text,
            _ => return,
        };
        if name == current {
            return;
        }
        self.set_config(area, "model", json!(name));
        let window = settings::context_window(&name);
        if let Some(window) = window {
            self.set_config(area, "context_window", json!(window));
        }
        Self::say(&mut area.log, self.palette(), &format!("Model: {name} (from the next turn)."), "dim");
    }

    /// Ctrl-R: what was sent, newest first, filtered by typing; the pick goes in the input, else what was there.
    fn search_history(&mut self, area: &mut InputArea) {
        let left = area.left.clone();
        let mut sent: Vec<String> = Vec::new();
        for text in area.buffer.strings() {
            if !sent.contains(text) {
                sent.push(text.clone());
            }
        }
        if sent.is_empty() {
            area.flash("Nothing sent yet", 1.5);
            self.prefill = left;
            return;
        }
        let rows: Vec<(String, String)> = sent
            .iter()
            .map(|t| {
                let first: String = t.lines().next().unwrap_or_default().chars().take(200).collect();
                let more = if t.contains('\n') { format!("+{} lines", t.lines().count() - 1) } else { String::new() };
                (first, more)
            })
            .collect();
        let pick = super::select(&mut area.log, self.palette(), "Search what you sent", &rows, "Type to filter · Enter puts it in the input", 0, true, None, &[], "");
        match pick {
            Pick::Row(i) => {
                if !left.trim().is_empty() && left != sent[i] {
                    area.history.append(&left); // replaced, not lost: ↑ brings it back
                    area.buffer.append_history(&left);
                }
                self.prefill = sent[i].clone();
            }
            _ => self.prefill = left,
        }
    }

    /// Esc Esc on an empty input: put the last message back in the input to send again or change.
    fn rewind(&mut self, area: &mut InputArea) {
        let entries = crate::export::timeline(&self.dir);
        let mut last: Option<String> = None;
        for entry in entries {
            if let crate::export::Entry::User { text, queued: false, .. } = entry {
                last = Some(crate::export::user_text(&text));
            }
        }
        match last {
            Some(text) if !text.trim().is_empty() => {
                Self::say(&mut area.log, self.palette(), "Rewinding the conversation and the files is not part of tokencode; the message is back in the input to send again.", "dim");
                self.prefill = text;
                let _ = area;
            }
            _ => Self::say(&mut area.log, self.palette(), "Nothing to rewind yet.", "dim"),
        }
    }

    /// The welcome at the top of a clean page.
    fn banner(&mut self, log: &mut ScreenLog) {
        let p = self.palette();
        let drawn = log.width >= style::MARK_WIDTH + 24;
        let mark = style::mark(&p);
        let about = format!("{} · {}", self.agent.cfg.model(), self.agent.cfg.text_or("reasoning_effort", "none"));
        let beside: Vec<Line> = vec![
            {
                let mut line = Line::new();
                line.add(style::NAME, Style::bold());
                line.add(&format!("  v{}", crate::cli::VERSION), Style::fg(p.dim));
                line
            },
            {
                let mut line = Line::new();
                line.add(style::SLOGAN, Style { fg: Some(p.dim.to_string()), italic: true, ..Style::default() });
                line
            },
            {
                let mut line = Line::new();
                line.add(&about, Style::fg(p.dim));
                line
            },
            {
                let mut line = Line::new();
                line.add(&self.cwd.display().to_string(), Style::fg(p.dim));
                line
            },
        ];
        for (i, row) in mark.iter().enumerate() {
            let mut line = Line::new();
            line.add("  ", Style::default());
            if drawn {
                for (st, text) in &row.parts {
                    line.add(text, st.clone());
                }
                line.add("   ", Style::default());
            }
            if let Some(text) = beside.get(i) {
                for (st, part) in &text.parts {
                    line.add(part, st.clone());
                }
            }
            Self::print(log, &line);
        }
        for text in beside.iter().skip(mark.len()) {
            let mut line = Line::new();
            line.add("  ", Style::default());
            if drawn {
                line.add(&" ".repeat(style::MARK_WIDTH + 3), Style::default());
            }
            for (st, part) in &text.parts {
                line.add(part, st.clone());
            }
            Self::print(log, &line);
        }
    }

    /// The session: the alternate screen, the welcome, then the input until Ctrl-D.
    pub fn run_with(this: &mut Interactive, mut area: InputArea) -> i32 {
        let mut out = std::io::stdout();
        let _ = terminal::enable_raw_mode();
        let _ = queue!(out, terminal::EnterAlternateScreen, terminal::Clear(terminal::ClearType::All), cursor::Hide);
        // Without this the terminal keeps the wheel for its own scrollback and we never see it, so the pane above
        // the input could not be scrolled at all. `/mouse` turns it off again, for the terminal's own selection.
        if this.mouse {
            let _ = queue!(out, crossterm::event::EnableMouseCapture);
        }
        let _ = out.flush();
        let (width, height) = terminal::size().unwrap_or((80, 24));
        area.log.width = width as usize;
        area.log.height = height as usize;
        area.width = width as usize;
        area.height = height as usize;
        this.banner(&mut area.log);
        let mut quit = false;
        loop {
            // Between messages: anything the turn's thread queued while `read` was not looking. `read` drains on
            // every pass of its own; this is only for the moments it is not running (a picker, a command).
            this.drain(&mut area.log);
            let prefill = std::mem::take(&mut this.prefill);
            let first = this.first.take();
            area.commands = this.menu_commands();
            let read = match first {
                Some(text) => Read::Text(text),
                None => area.read(&prefill),
            };
            match read {
                Read::Quit => break,
                Read::Text(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if let Some(Read::Quit) = this.handle(&mut area, &text) {
                        quit = true;
                        break;
                    }
                }
                Read::History => this.search_history(&mut area),
                Read::Model => {
                    this.prefill = area.left.clone();
                    this.model_picker(&mut area, "");
                }
                Read::Rewind => this.rewind(&mut area),
            }
        }
        let _ = quit;
        // a turn still running goes with the session
        if this.busy() {
            cancel::request();
            for _ in 0..100 {
                if !this.busy() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let mut out = std::io::stdout();
        let _ = queue!(out, crossterm::event::DisableMouseCapture, cursor::Show, terminal::LeaveAlternateScreen);
        let _ = out.flush();
        let _ = terminal::disable_raw_mode();
        // the conversation stays in the terminal's scrollback, as other coding agents leave it
        for line in area.log.lines.iter().rev().take(SCROLLBACK_LINES).collect::<Vec<_>>().into_iter().rev() {
            let plain = super::parse_ansi(line).text();
            println!("{plain}\x1b[0m");
        }
        let m = &this.agent.meta;
        let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
        let used = if get("input_tokens") > 0 { format!("{} in · {} out", crate::export::kfmt(get("input_tokens") as f64), crate::export::kfmt(get("output_tokens") as f64)) } else { String::new() };
        println!("{}", ["Session saved".to_string(), used, format!("tokencode -c resumes it here (or --resume {})", this.dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "));
        0
    }
}

impl Host for Interactive {
    fn busy(&self) -> bool {
        self.busy()
    }

    fn drain(&mut self, log: &mut ScreenLog) {
        Interactive::drain(self, log)
    }

    fn palette(&self) -> &'static style::Palette {
        style::palette(self.theme)
    }

    fn activity(&mut self, log: &ScreenLog) -> Vec<Line> {
        let p = self.palette();
        let now = home::now();
        let live = self.live.lock().unwrap();
        let pulse = 0.5 + 0.5 * (now * 2.0 * std::f64::consts::PI / meter::BREATH).sin();
        let mut line = Line::new();
        line.add(&format!(" {DOT} "), Style::fg(&style::tint(p.dim, p.accent, 0.35 + 0.65 * pulse, 0.0)));
        let mut parts = vec![duration(now - self.turn_t0)];
        let tokens = live.stream_chars / 4;
        if tokens > 0 {
            parts.push(format!("↓ {} tokens", crate::export::kfmt(tokens as f64).to_lowercase()));
        }
        if !self.stopping.load(Ordering::SeqCst) {
            parts.push("esc to interrupt".into());
        }
        let doing = if self.stopping.load(Ordering::SeqCst) { "Stopping".to_string() } else { live.doing.clone() };
        let width = log.width;
        while parts.len() > 1 && style::width(&doing) + format!("  {}", parts.join(" · ")).chars().count() + 5 > width {
            parts.pop(); // what is being done comes before the key and the count
        }
        let tail = format!("  {}", parts.join(" · "));
        let shown = style::fit(&doing, width.saturating_sub(tail.chars().count() + 6).max(12));
        let text = if shown.ends_with('…') { shown } else { format!("{shown}…") };
        for (ch, colour) in text.chars().zip(meter::shimmer(text.chars().count(), now, &p)) {
            line.push(ch, Style::fg(&colour));
        }
        line.add(&tail, Style::fg(p.dim));
        let mut out = vec![line];
        if let Some((name, shown)) = &live.tool {
            if name == "bash" {
                let mut row = Line::new();
                row.add(&format!("{PIPE}  "), Style::fg(p.rule));
                row.add("$ ", Style::fg(p.shell));
                row.add(&style::fit(shown, width.saturating_sub(8).max(12)), Style::default());
                out.push(row);
            }
        }
        for text in &self.queued {
            let mut row = Line::new();
            row.add(&format!("{PIPE}  "), Style::fg(p.rule));
            row.add("↳ ", Style::fg(p.accent));
            row.add(&style::fit(text.lines().next().unwrap_or_default(), width.saturating_sub(24).max(12)), Style::fg(p.dim));
            row.add(" · at the next step", Style::fg(p.dim));
            out.push(row);
        }
        out
    }

    fn activity_rows(&self) -> usize {
        let bash = self.live.lock().unwrap().tool.as_ref().is_some_and(|(name, _)| name == "bash");
        1 + self.queued.len() + usize::from(bash)
    }

    fn footer_parts(&self) -> (String, Option<f64>, String) {
        let cost = self.agent.meta.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        let tail = if self.agent.meta.get("cost_known").map_or(true, crate::config::truthy) && cost >= 0.01 { format!("${cost:.2}") } else { String::new() };
        (format!("{} · {}", self.agent.cfg.model(), self.agent.cfg.text_or("reasoning_effort", "none")), self.context_level(), tail)
    }

    fn interrupt(&mut self) {
        if self.busy() {
            self.stopping.store(true, Ordering::SeqCst);
            cancel::request();
        }
    }

    fn on_paste(&mut self, log: &mut ScreenLog, data: &str) -> String {
        if let Some(path) = inputs::image_path(data, &self.cwd) {
            if let Ok(bytes) = std::fs::read(&path) {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let token = self.add_image(log, bytes, &name);
                if !token.is_empty() {
                    self.image_paths.push((self.images.len(), path.display().to_string()));
                    return format!("{token} ");
                }
            }
        }
        let lines = data.split('\n').count();
        if data.chars().count() > 1500 || lines > 20 {
            self.pastes.push((self.pastes.len() + 1, data.to_string()));
            return format!("[Pasted text #{} +{lines} lines] ", self.pastes.len());
        }
        data.to_string()
    }

    fn paste_image(&mut self, log: &mut ScreenLog) -> Option<String> {
        // nothing on the clipboard: the input area says so, as FreeHand's brief notice does
        let data = platform::read_clipboard_image()?;
        let token = self.add_image(log, data, "clipboard");
        if token.is_empty() {
            return Some(String::new()); // not an image, or above the limit: said in the log
        }
        Some(format!("{token} "))
    }

    fn expand_last(&mut self) {}

    fn take_back(&mut self) -> Option<String> {
        self.queued.pop()
    }

    fn queued(&self) -> usize {
        self.queued.len()
    }

    fn mouse_capture(&self) -> bool {
        self.mouse
    }

    fn expand_pastes(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (n, body) in &self.pastes {
            let lines = body.split('\n').count();
            text = text.replace(&format!("[Pasted text #{n} +{lines} lines]"), body);
        }
        text
    }

    fn for_history(&self, text: &str) -> String {
        let mut text = self.expand_pastes(text);
        for (n, path) in &self.image_paths {
            text = text.replace(&format!("[Image #{n}]"), &format!("\"{path}\""));
        }
        // a clipboard image, which nothing can bring back, is left out
        while let Some(at) = text.find("[Image #") {
            let tail = &text[at + 8..];
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() || !tail[digits.len()..].starts_with(']') {
                break;
            }
            let end = at + 8 + digits.len() + 1;
            let after = text[end..].strip_prefix(' ').map_or(end, |rest| text.len() - rest.len());
            text.replace_range(at..after, "");
        }
        text
    }

    fn reflow(&mut self, _width: usize) {}
}

/// The commands as /help groups them; the `/` menu lists them in this order.
const COMMAND_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Session",
        &[
            ("/status", "model, credentials, context and cost of this session"),
            ("/new", "start a new session in this directory"),
            ("/rename", "give this session a title"),
            ("/quit", "leave (Ctrl-D also works)"),
        ],
    ),
    ("Model", &[("/model", "switch the model"), ("/effort", "reasoning effort, among those the model takes"), ("/usage", "this session's tokens and cost (and your ChatGPT plan's page)")]),
    (
        "Setup",
        &[
            ("/theme", "dark or light colours, or auto (the terminal's)"),
            ("/vim", "vim keys in the input, or back to the usual ones"),
            ("/mouse", "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)"),
            ("/thinking", "show the model's reasoning summaries or leave them out"),
            ("/help", "commands and keys"),
        ],
    ),
];

const COMMANDS: &[(&str, &str)] = &[
    ("/status", "model, credentials, context and cost of this session"),
    ("/new", "start a new session in this directory"),
    ("/rename", "give this session a title"),
    ("/quit", "leave (Ctrl-D also works)"),
    ("/model", "switch the model"),
    ("/effort", "reasoning effort, among those the model takes"),
    ("/usage", "this session's tokens and cost (and your ChatGPT plan's page)"),
    ("/theme", "dark or light colours, or auto (the terminal's)"),
    ("/vim", "vim keys in the input, or back to the usual ones"),
    ("/mouse", "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)"),
    ("/thinking", "show the model's reasoning summaries or leave them out"),
    ("/help", "commands and keys"),
    // listed so that they are answered with what to run instead, rather than sent to the model
    ("/resume", "switch to an earlier session (run `tokencode sessions list`)"),
    ("/fork", "copy this conversation into a new session (run `tokencode --fork --resume`)"),
    ("/export", "save this session as a web page (run `tokencode sessions export`)"),
    ("/diff", "file changes since your last message (not part of tokencode)"),
    ("/undo", "put the files back (not part of tokencode)"),
    ("/copy", "copy the model's last reply (select it with the mouse instead)"),
    ("/context", "open the model's editable transcript (edit transcript.json)"),
    ("/login", "sign in with ChatGPT, or save an API key (run `tokencode login`)"),
    ("/logout", "remove the sign-in or a saved API key (run `tokencode logout`)"),
    ("/mcp", "your MCP servers and their tools (run `tokencode mcp`)"),
    ("/skills", "the skills a new session here is told about (run `tokencode skills`)"),
];

/// Commands that are answered while the model works.
const BUSY_OK: [&str; 6] = ["/help", "/status", "/usage", "/theme", "/vim", "/mouse"];
/// The words other coding agents use for these, so that habit does not end in "no command"; not in the menu.
const ALIASES: &[(&str, &str)] = &[("/exit", "/quit"), ("/clear", "/new"), ("/branch", "/fork")];

fn is_command_name(cmd: &str) -> bool {
    let Some(rest) = cmd.strip_prefix('/') else { return false };
    let mut chars = rest.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// What a finished turn says in the log.
fn report(outcome: Result<crate::agent::Outcome, Stop>, events: &Arc<Mutex<Vec<(String, Value)>>>, stopping: &Arc<AtomicBool>, t0: f64) {
    let mut events = events.lock().unwrap();
    match outcome {
        Ok(outcome) => {
            let ok = matches!(outcome.status.as_str(), "replied" | "done");
            let text = if ok { format!("Worked for {}", duration(home::now() - t0)) } else { format!("{}: {}", outcome.status, outcome.summary) };
            events.push(("turn".into(), json!({"ok": ok, "text": text})));
        }
        Err(Stop::Cancelled) => events.push(("turn".into(), json!({"ok": false, "text": if stopping.load(Ordering::SeqCst) { "Stopped".to_string() } else { "Interrupted".to_string() }}))),
        Err(Stop::Model(err)) => events.push(("turn".into(), json!({"ok": false, "text": format!("error: {err}")}))),
        Err(Stop::NeedLogin(message)) => events.push(("turn".into(), json!({"ok": false, "text": message}))),
    }
}
