//! The interactive session: the input stays at the bottom while the model works in a background thread. Enter while
//! it works queues a message for its next step; Esc or Ctrl-C stops the turn; Ctrl-D quits when idle.
//!
//! This is FreeHand's `Interactive` (ui.py), the host `tui.py` draws for: it owns the agent, turns what the agent
//! reports into the thread in the log, and answers the input area's questions (what the model is doing, what the
//! footer shows, what a paste stands for).

use super::lock;
use super::{InputArea, Line, Pick, Read, ScreenLog, Style, duration, style};
use crate::agent::{Agent, Stop};
use crate::connections;
use crate::inputs;
use crate::meter;
use crate::providers::ProviderKind;
use crate::session;
use crate::settings;
use crate::{cancel, home, platform, pyjson, usercommands};
use base64::Engine;
use crossterm::terminal;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io::Write;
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

/// What a submission is made of: the text, the images as (label, bytes), the attachment labels to show, the
/// problems found while reading it.
type Composed = (String, Vec<(String, Vec<u8>)>, Vec<String>, Vec<String>);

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
    fn interrupt(&mut self) -> Option<String>;
    /// What pasted text becomes in the input: a placeholder when it is longer than the box can show, an image
    /// attachment, or the text itself. One rule for every paste, however it arrived.
    fn on_paste(&mut self, log: &mut ScreenLog, data: &str) -> String;
    /// The body of a paste already folded into slot `n`, replaced by `body` as more of it arrives; the line count
    /// it now has. The placeholder in the input is rewritten from that count.
    fn set_paste(&mut self, n: usize, body: &str) -> usize;
    /// Ctrl-V: the token to insert for the image on the clipboard. `None` when the clipboard holds no image (the
    /// input area says so); an empty token when the image was refused, which the session has already said why.
    fn paste_image(&mut self, log: &mut ScreenLog) -> Option<String>;
    /// The next question the model is waiting on, as {request_id, questions}, if any.
    fn pending_question(&mut self) -> Option<serde_json::Value> {
        None
    }
    /// Submit answers (or None to skip) for a pending question.
    fn answer_question(
        &mut self,
        _request_id: &str,
        _answers: Option<Vec<String>>,
    ) -> Result<serde_json::Value, String> {
        Ok(serde_json::Value::Null)
    }
    fn expand_last(&mut self);
    fn take_back(&mut self) -> Option<String>;
    /// Takes the queued message at `index` out of the queue: it never goes to the model.
    fn take_back_index(&mut self, _index: usize) -> Option<String> {
        None
    }
    /// A queued message the model's last step never took: it starts the next turn, taken once.
    fn take_unsent(&mut self) -> Option<String> {
        None
    }
    /// Text to put in the input before the next read (a draft kept across an automatic follow-up turn).
    fn set_prefill(&mut self, _text: String) {}
    /// A context edit big enough to see: (before, after, note, the model did it), for the input's stage.
    fn take_slam(&mut self) -> Option<(f64, f64, String, bool)> {
        None
    }
    fn queued(&self) -> usize;
    /// The input is being cleared: a prefill left by a stopped turn must not come back in the next prompt.
    fn clear_prefill(&mut self) {}
    fn mouse_capture(&self) -> bool;
    /// What the text stands for, as it goes to the model.
    fn expand_pastes(&self, text: &str) -> String;
    /// What ↑ brings back of a sent message.
    fn for_history(&self, text: &str) -> String;
    /// Whether the terminal should be asked for its background (OSC 11) before the next draw.
    fn take_theme_probe(&mut self) -> bool {
        false
    }
    /// The terminal answered whether its background is light; true when the palette changed.
    fn report_terminal_theme(&mut self, _light: bool) -> bool {
        false
    }
    /// Apply `/prevent-sleep` for the current busy state; a failure is returned once for the interface to show.
    fn sync_power(&mut self, _working: bool) -> Option<String> {
        None
    }
    /// Draw the log again at a new width.
    fn reflow(&mut self, width: usize);
    /// The user's status-line command output, shown above the footer when present.
    fn status_line_text(&self) -> Option<String> {
        None
    }
    /// Periodic refresh tick for the status-line command while the session is idle.
    fn tick_status(&mut self) {}
    /// `/name` of each skill, offered in the middle of a message as well as at its start.
    fn skill_commands(&self) -> Vec<String> {
        Vec::new()
    }
    /// The outcome of a turn that ended since the last call: (ok, message).
    fn take_program_outcome(&mut self) -> Option<(bool, String)> {
        None
    }
    /// The session's title, shown in the terminal's status pill while working or done.
    fn program_title(&self) -> Option<String> {
        None
    }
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
    /// The log line the turn's last block started on, to draw it again when it grows.
    block: Option<(usize, String)>,
    /// The reply streamed so far, and the transcript's length when its model call began: what a stopped turn keeps.
    said: String,
    said_at: usize,
}

/// A message typed while a turn runs: what was typed, what the model gets, and the labels of its images
/// (shown under the message when the model's next step delivers it).
struct SentAs {
    typed: String,
    model: String,
    labels: Vec<String>,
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
    /// The turn whose events may still reach the screen. Ctrl-C raises it, so a thread that never returns cannot
    /// write into the turn the person is now typing into.
    turn_gen: Arc<std::sync::atomic::AtomicU64>,
    turn_t0: f64,
    queued: Vec<String>,
    sent_as: Vec<SentAs>,
    /// Messages typed while a turn runs, shared with the turn thread's agent, which takes them at its next model
    /// step. `take_back` removes from it until the model has; what it never takes comes back to the input.
    inbox: Arc<Mutex<crate::agent::Inbox>>,
    images: Vec<(String, Vec<u8>)>,
    image_paths: Vec<(usize, String)>,
    pastes: Vec<(usize, String)>,
    /// Files pasted by name: slot and path, standing in the input as `[File #N name]`.
    files: Vec<(usize, String)>,
    /// Until the next request reports real usage, the estimate after a context edit.
    context_estimate: Option<(f64, i64)>,
    theme: &'static str,
    theme_setting: String,
    /// Set when the next read should ask the terminal for its background (auto theme chosen or first open).
    theme_probe: bool,
    /// Optional system sleep inhibitor controlled by `/prevent-sleep`.
    power: crate::power::PreventSleep,
    mouse: bool,
    bar_kind: meter::Kind,
    vim: bool,
    /// What a stopped turn left for the next read.
    prefill: String,
    /// A queued message the model's last step did not take, to put back in the input.
    unsent: std::collections::VecDeque<String>,
    /// A context edit's stage (before, after, note, the model did it), for the input area to play.
    slam_request: Option<(f64, f64, String, bool)>,
    /// Whether this turn has already said that a command waits for the model.
    deferred_notice: bool,
    /// A ChatGPT sign-in is waiting for its browser callback: one at a time, on its own port.
    logging_in: Arc<AtomicBool>,
    /// The first message, sent at once.
    first: Option<String>,
    /// Whether the session's own instructions have gone in (the first message carries them).
    fresh: bool,
    /// Whether a title has been asked for: one try per session opened, a failed one is not repeated.
    titling: bool,
    /// The `/` menu's commands: built once for the session's folder and trust, not rebuilt on every read pass
    /// (scanning every skill root costs a few hundred milliseconds, and the input loop asks on every message).
    menu: Vec<(String, String)>,
    /// User status-line command above the footer (#739); output never goes to the model.
    status_cmd: crate::hooks::StatusLineCommand,
    status_last_trigger: Option<std::time::Instant>,
    /// `/name` of each skill in this session's folder, for completion inside a message.
    skills: Vec<String>,
    /// The model's questions to the person (`request_user_input`).
    questions: Arc<crate::questions::Questions>,
    /// The outcome of the turn that just ended, for the terminal's program status.
    program_outcome: Option<(bool, String)>,
}

/// Neighbouring `text` delta events are joined before the Markdown stream sees them: a fast model sends many
/// pieces per frame, and parsing each piece separately laid out the same unfinished block over and over.
fn coalesce_events(queued: Vec<(String, serde_json::Value)>) -> Vec<(String, serde_json::Value)> {
    let mut out: Vec<(String, serde_json::Value)> = Vec::with_capacity(queued.len());
    for (kind, data) in queued {
        if kind == "text"
            && let Some((last_kind, last_data)) = out.last_mut()
            && last_kind == "text"
            && let Some(text) = last_data.as_str().map(str::to_string)
            && let Some(more) = data.as_str()
        {
            *last_data = serde_json::Value::String(format!("{text}{more}"));
            continue;
        }
        out.push((kind, data));
    }
    out
}

/// Gives the terminal back however the session ends.
///
/// `draw_guarded` reports a panic inside one frame, and the panic hook deliberately leaves the screen alone while
/// the interface is live so that session can carry on — but a panic that unwinds out of the session itself (a key
/// handler, a drain) reaches neither of them, and the terminal was left raw on the alternate screen. A `Drop`
/// guard runs on every way out, so the screen comes back even then. It writes the same teardown the hook does, so
/// the order that is checked there is the order that runs here; every call ignores its error, because this can
/// run while a panic unwinds and a panic here would abort.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        super::tui_live(false);
        let mut out = std::io::stdout();
        let _ = super::restore_terminal(&mut out);
        let _ = terminal::disable_raw_mode();
        crate::platform::restore_console();
    }
}

impl Drop for Interactive {
    fn drop(&mut self) {
        self.status_cmd.close();
    }
}

impl Interactive {
    pub fn open(
        dir: &Path,
        cwd: &Path,
        overrides: &Map<String, Value>,
        first: Option<String>,
    ) -> Result<Interactive, String> {
        let mut agent = Agent::open(dir)
            .map_err(|e| format!("cannot open the session {}: {e}", dir.display()))?;
        agent.log_to_stderr = false;
        let resumed = agent.start()?;
        agent.hooks = Some(crate::hooks::SessionHooks::attach(dir, cwd));
        settings::apply_run_overrides(&mut agent.cfg, overrides);
        agent.login_hint = login_hint_for(&agent.cfg).into(); // a failed sign-in is fixed from here, without leaving
        let settings = settings::load_settings();
        let theme_setting = settings
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let theme = style::detect(Some(&theme_setting), None);
        let bar_kind = settings
            .get("context_bar")
            .and_then(Value::as_str)
            .filter(|name| meter::KINDS.contains(name))
            .and_then(meter::Kind::parse)
            .unwrap_or(meter::Kind::Wide);
        let fresh = !resumed || agent.items.is_empty();
        let inbox = Arc::new(Mutex::new(crate::agent::Inbox::new()));
        let question_inbox = Arc::clone(&inbox);
        let questions = crate::questions::Questions::new(
            None,
            Some(Arc::new(move |text: String| {
                question_inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_quiet(text);
                Ok(())
            })),
        );
        agent.user_input = Some(questions.clone());
        agent.load_prompt();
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
            turn_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            turn_t0: 0.0,
            queued: Vec::new(),
            sent_as: Vec::new(),
            inbox,
            images: Vec::new(),
            image_paths: Vec::new(),
            pastes: Vec::new(),
            files: Vec::new(),
            context_estimate: None,
            theme,
            theme_probe: theme_setting == "auto",
            theme_setting,
            power: crate::power::PreventSleep::load(),
            mouse: settings
                .get("mouse")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            bar_kind,
            vim: settings.get("editor_mode").and_then(Value::as_str) == Some("vim"),
            prefill: String::new(),
            unsent: std::collections::VecDeque::new(),
            slam_request: None,
            deferred_notice: false,
            logging_in: Arc::new(AtomicBool::new(false)),
            first: first.clone(),
            fresh,
            titling: false,
            menu: Vec::new(),
            status_cmd: crate::hooks::StatusLineCommand::new(cwd),
            status_last_trigger: None,
            skills: Vec::new(),
            questions,
            program_outcome: None,
        };
        interactive.trigger_status();
        if first.is_some() && settings::credentials_problem(&interactive.agent.cfg).is_some() {
            // the message waits in the input while the person signs in first
            interactive.prefill = first.unwrap_or_default();
            interactive.first = None;
        }
        Ok(interactive)
    }

    /// The commands the `/` menu lists: the session's own, then the ones that are messages (yours, the project's
    /// when it is trusted, the skills by name).
    pub fn menu_commands(&mut self) -> Vec<(String, String)> {
        if !self.menu.is_empty() {
            return self.menu.clone();
        }
        let mut commands = COMMANDS
            .iter()
            .map(|(name, about)| (name.to_string(), about.to_string()))
            .collect::<Vec<_>>();
        let taken: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
        self.skills.clear();
        for command in usercommands::available(&self.cwd, self.trusted(), &taken) {
            let about = if command.kind == usercommands::Kind::Skill {
                self.skills.push(format!("/{}", command.name));
                format!("{} (skill)", command.description)
            } else {
                command.description
            };
            commands.push((format!("/{}", command.name), about));
        }
        self.menu = commands.clone();
        commands
    }

    pub fn trusted(&self) -> bool {
        self.agent.cfg.get("project_instructions") != &Value::Bool(false)
    }

    fn print(log: &mut ScreenLog, line: &Line) {
        let mut text = String::new();
        for (st, part) in &line.parts {
            // Tabs are widened and control bytes dropped here for every log line: one raw tab makes the frame's
            // cell geometry disagree with the terminal and wraps the row, which garbles everything below it.
            let mut clean = String::with_capacity(part.len());
            for ch in part.chars() {
                match ch {
                    '\r' => {}
                    '\n' => clean.push('\n'),
                    '\t' => clean.push_str("    "),
                    c if c.is_control() => {}
                    c => clean.push(c),
                }
            }
            text.push_str(&st.ansi());
            text.push_str(&clean);
            text.push_str("\x1b[0m");
        }
        text.push('\n');
        log.write(&text);
    }

    /// Plain text wrapped at spaces to `width` cells. A word wider than a row is cut by cells; a break space at the
    /// end of a row is dropped. This is for messages printed whole (errors, status), not for Markdown.
    fn wrap_text(text: &str, width: usize) -> Vec<String> {
        let width = width.max(1);
        let mut rows: Vec<String> = Vec::new();
        let mut row = String::new();
        let mut used = 0;
        for word in text.split_inclusive(' ') {
            let mut rest = word;
            loop {
                let w = style::width(rest);
                if used > 0 && used + w > width {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    rest = rest.trim_start_matches(' ');
                    if rest.is_empty() {
                        break;
                    }
                }
                if w <= width.saturating_sub(used) {
                    row.push_str(rest);
                    used += w;
                    break;
                }
                let fits = width.saturating_sub(used);
                let cut = style::cells(rest, 0, fits);
                if cut.is_empty() {
                    if used > 0 {
                        rows.push(std::mem::take(&mut row));
                        used = 0;
                        continue;
                    }
                    let one: String = rest.chars().take(1).collect();
                    row.push_str(&one);
                    used = style::width(&one);
                    rest = &rest[one.len()..];
                } else {
                    row.push_str(&cut);
                    used += style::width(&cut);
                    rest = &rest[cut.len()..];
                }
                if used >= width && !rest.is_empty() {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    rest = rest.trim_start_matches(' ');
                }
            }
        }
        if !row.is_empty() || rows.is_empty() {
            rows.push(row);
        }
        rows.into_iter().map(|r| r.trim_end().to_string()).collect()
    }

    fn say(log: &mut ScreenLog, p: &style::Palette, text: &str, role: &str) {
        let colour = match role {
            "err" => p.err,
            "warn" => p.warn,
            "ok" => p.ok,
            "dim" => p.dim,
            _ => p.text,
        };
        // Errors and the per-turn status can be longer than the pane. Wrap at spaces so a word is not cut in half;
        // the log's own wrap is by cell and stays for preformatted rows.
        let width = log.width.max(8).saturating_sub(2);
        for paragraph in text.split('\n') {
            for chunk in Self::wrap_text(paragraph, width) {
                let mut line = Line::new();
                line.add(" ", Style::default());
                line.add(&chunk, Style::fg(colour));
                Self::print(log, &line);
            }
        }
    }

    /// A dim rule and a blank row before a turn: the log is dense, and the eye needs a line where one message
    /// ends and the next begins.
    fn separator(log: &mut ScreenLog, p: &style::Palette) {
        let width = log.width.max(8);
        Self::print(log, &Line::new());
        let mut line = Line::new();
        // Short enough not to re-wrap into several rows when the pane is made narrower later.
        line.add(
            &"─".repeat(width.saturating_sub(1).min(24)),
            Style::fg(p.rule),
        );
        Self::print(log, &line);
    }

    fn user(log: &mut ScreenLog, p: &style::Palette, text: &str, labels: &[String]) {
        Self::separator(log, p);
        let mut line = Line::new();
        line.add(
            &format!("{DOT} "),
            Style {
                fg: Some(p.accent.to_string()),
                bold: true,
                ..Style::default()
            },
        );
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
        log.marks.push(log.mark().saturating_sub(1));
    }

    fn close_turn(log: &mut ScreenLog, p: &style::Palette, text: &str, ok: bool) {
        let mut line = Line::new();
        line.add(CLOSE, Style::fg(p.rule));
        line.add(
            if ok { "✓ " } else { "✗ " },
            Style::fg(if ok { p.ok } else { p.err }),
        );
        line.add(text, Style::fg(p.dim));
        Self::print(log, &line);
    }

    /// What the agent reports, turned into the thread in the log. Runs on the working thread, so it only queues
    /// what to print; `drain` prints it on the thread that draws.
    fn observe(
        kind: &str,
        data: &Value,
        live: &Arc<Mutex<Live>>,
        events: &Arc<Mutex<Vec<(String, Value)>>>,
        generation: u64,
        current: &Arc<std::sync::atomic::AtomicU64>,
    ) {
        if current.load(Ordering::SeqCst) != generation {
            return;
        }
        {
            let mut live = lock(live);
            match kind {
                "model_call" => {
                    live.doing = "Thinking".into();
                    live.writing = false;
                    live.said.clear();
                    live.said_at = data["items"].as_u64().unwrap_or(0) as usize;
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
                        live.said.push_str(delta);
                        lock(events).push(("text".into(), json!(delta)));
                    } else if event == "response.reasoning_summary_text.delta" {
                        live.doing = "Thinking".into();
                    }
                }
                "tools_batch" => {
                    let count = data["count"].as_u64().unwrap_or(0);
                    if count > 0 {
                        live.doing = format!("Running {count} commands");
                        live.tool = None;
                        live.writing = false;
                        live.block = None;
                    }
                }
                "tool_start" => {
                    let name = data["name"].as_str().unwrap_or_default().to_string();
                    let args = &data["args"];
                    // A bash call is shown as its first line and a "+N lines" note (as FreeHand's header does):
                    // printing the whole script, tabs and all, flooded the log and broke the row geometry.
                    let (shown, extra) = if name == "bash" {
                        bash_tool_summary(args["command"].as_str().unwrap_or_default())
                    } else {
                        let text = args["description"]
                            .as_str()
                            .or_else(|| args["command"].as_str())
                            .unwrap_or(name.as_str());
                        let cleaned = clean_tool_text(text);
                        let first = cleaned.lines().next().unwrap_or_default().to_string();
                        (first, 0)
                    };
                    let timeout = if name == "bash" {
                        args["timeout_s"].as_f64()
                    } else {
                        None
                    };
                    live.doing = if name == "bash" {
                        "Running a command".into()
                    } else {
                        format!("Calling {name}")
                    };
                    live.tool = Some((name.clone(), shown.clone()));
                    live.writing = false;
                    live.block = None;
                    lock(events).push((
                        "tool".into(),
                        json!({"name": name, "shown": shown, "extra": extra, "timeout": timeout}),
                    ));
                }
                "tool_end" => {
                    live.tool = None;
                    live.doing = "Thinking".into();
                    let name = data["name"].as_str().unwrap_or_default().to_string();
                    let result = data["result"].as_str().unwrap_or_default().to_string();
                    lock(events).push(("result".into(), json!({"name": name, "result": result})));
                }
                "retry" => {
                    live.doing =
                        format!("Retrying: {}", data["reason"].as_str().unwrap_or_default());
                    lock(events).push(("retry".into(), data.clone()));
                }
                "transport_fallback" => {
                    live.doing = "Reconnecting".into();
                    lock(events).push((
                        "note".into(),
                        json!("The connection dropped; trying again."),
                    ));
                }
                "compaction_start" => live.doing = "Compacting the context".into(),
                "compaction" => lock(events).push(("compaction".into(), data.clone())),
                "compaction_failed" => lock(events).push((
                    "note".into(),
                    json!(format!(
                        "Compaction failed: {}",
                        data["error"].as_str().unwrap_or_default()
                    )),
                )),
                "transcript_edit" => lock(events).push(("transcript_edit".into(), data.clone())),
                "delivered" => lock(events).push(("delivered".into(), data.clone())),
                "login" => lock(events).push(("login".into(), data.clone())),
                "log" => {}
                _ => {}
            }
        }
    }

    /// Print what the working thread queued, in order, into `log` — the one the input area draws, which is not
    /// the session's own. Everything the model does reaches the screen only here.
    fn drain(&mut self, log: &mut ScreenLog) {
        let queued = coalesce_events(std::mem::take(&mut *lock(&self.events)));
        // The turn's last word is `turn`: if the thread has finished and its closing line is not in this batch, the
        // loop is not draining while the turn runs, and the reply was never shown. That is invisible to a build and
        // to any test that does not run a turn, so make it loud in a debug build.
        debug_assert!(
            queued.iter().any(|(kind, _)| kind == "turn")
                || !self.turn_finished.load(Ordering::SeqCst),
            "the turn ended but its output was never drained: `read` must call `drain` on every pass"
        );
        if queued.iter().any(|(kind, _)| kind == "turn") {
            self.turn_finished.store(false, Ordering::SeqCst);
            self.trigger_status();
        }
        let p = self.palette();
        for (kind, data) in queued {
            match kind.as_str() {
                "text" => {
                    let delta = data.as_str().unwrap_or_default();
                    for rows in self.reply.push(delta, log.width, BRANCH, REST, p) {
                        self.reply_block(log, p, rows);
                    }
                }
                "tool" => {
                    self.flush_reply(log, p);
                    let name = data["name"].as_str().unwrap_or_default();
                    let shown = clean_tool_text(data["shown"].as_str().unwrap_or_default());
                    let extra = data["extra"].as_u64().unwrap_or(0) as usize;
                    let mut notes = String::new();
                    if extra > 0 {
                        notes.push_str(&format!(
                            " +{extra} line{}",
                            if extra == 1 { "" } else { "s" }
                        ));
                    }
                    if let Some(seconds) = data["timeout"].as_f64() {
                        notes.push_str(&format!(" · timeout {}", duration(seconds)));
                    }
                    let mut line = Line::new();
                    line.add(BRANCH, Style::fg(p.rule));
                    if name == "bash" {
                        line.add("$ ", Style::fg(p.shell));
                    }
                    let room = log
                        .width
                        .saturating_sub(6 + style::width(&notes) + 2)
                        .max(12);
                    line.add(&style::fit(&shown, room), Style::default());
                    if !notes.is_empty() {
                        line.add(&notes, Style::fg(p.dim));
                    }
                    Self::print(log, &line);
                }
                "result" => {
                    self.flush_reply(log, p);
                    let (name, raw_result) = if data.is_object() {
                        (
                            data["name"].as_str().unwrap_or_default().to_string(),
                            data["result"].as_str().unwrap_or_default().to_string(),
                        )
                    } else {
                        (String::new(), data.as_str().unwrap_or_default().to_string())
                    };
                    let result = if name == "request_user_input" {
                        let (label, detail) = crate::questions::receipt(&raw_result);
                        if detail.is_empty() {
                            label
                        } else {
                            format!("{label} · {detail}")
                        }
                    } else {
                        clean_tool_text(&raw_result)
                    };
                    let mut lines = result.trim_end().split('\n');
                    let first = lines.next().unwrap_or_default();
                    let mut line = Line::new();
                    line.add(CLOSE, Style::fg(p.rule));
                    line.add(
                        &style::fit(first, log.width.saturating_sub(6).max(10)),
                        Style::fg(p.dim),
                    );
                    Self::print(log, &line);
                    for extra in lines.take(3) {
                        let mut line = Line::new();
                        line.add(&format!("{PIPE}    "), Style::fg(p.rule));
                        line.add(
                            &style::fit(extra, log.width.saturating_sub(8).max(10)),
                            Style::fg(p.dim),
                        );
                        Self::print(log, &line);
                    }
                }
                "retry" => {
                    self.flush_reply(log, p);
                    let mut line = Line::new();
                    line.add(BRANCH, Style::fg(p.rule));
                    line.add(
                        &format!(
                            "retrying: {} (in {}s)",
                            data["reason"].as_str().unwrap_or_default(),
                            pyjson::fmt_g(data["wait_s"].as_f64().unwrap_or(0.0))
                        ),
                        Style::fg(p.warn),
                    );
                    Self::print(log, &line);
                }
                "note" => {
                    self.flush_reply(log, p);
                    Self::say(log, p, data.as_str().unwrap_or_default(), "dim");
                }
                "compaction" => {
                    self.flush_reply(log, p);
                    let mut line = Line::new();
                    line.add(BRANCH, Style::fg(p.rule));
                    line.add(
                        &format!(
                            "context compacted ({} → {} items)",
                            data["old_items"], data["new_items"]
                        ),
                        Style::fg(p.dim),
                    );
                    Self::print(log, &line);
                }
                "login" => {
                    let text = data["text"].as_str().unwrap_or_default();
                    let role = data["role"].as_str().unwrap_or("dim");
                    Self::say(log, p, text, role);
                }
                "delivered" => {
                    let text = data["text"].as_str().unwrap_or_default().to_string();
                    let mut labels: Vec<String> = Vec::new();
                    if let Some(at) = self.sent_as.iter().position(|s| s.model == text) {
                        let sent = self.sent_as.remove(at);
                        labels = sent.labels;
                        if let Some(i) = self.queued.iter().position(|t| *t == sent.typed) {
                            self.queued.remove(i);
                        }
                    }
                    self.flush_reply(log, p);
                    Self::user(log, p, &text, &labels);
                }
                "unsent" => {
                    let models: Vec<String> = data
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut restored: Vec<String> = Vec::new();
                    for model in models {
                        let typed = match self.sent_as.iter().position(|s| s.model == model) {
                            Some(i) => self.sent_as.remove(i).typed,
                            None => model,
                        };
                        if let Some(i) = self.queued.iter().position(|t| *t == typed) {
                            self.queued.remove(i);
                        }
                        restored.push(typed);
                    }
                    if !restored.is_empty() {
                        // Queued messages the last step did not consume start the next turn by themselves.
                        let count = restored.len();
                        self.unsent.extend(restored);
                        Self::say(
                            log,
                            p,
                            &format!(
                                "Queued {} message{}: starting the next turn",
                                count,
                                if count == 1 { "" } else { "s" }
                            ),
                            "dim",
                        );
                    }
                }
                "turn" => {
                    // The turn ran its own Agent, so this one's counters are as old as the session open:
                    // re-read them, or the context bar and the cost sit at 0 for the whole session.
                    self.agent.reload_meta();
                    self.context_estimate = None;
                    self.flush_reply(log, p);
                    let ok = data["ok"].as_bool().unwrap_or(false);
                    let text = data["text"].as_str().unwrap_or_default().to_string();
                    Self::close_turn(log, p, &text, ok);
                    let status = live_status(
                        &self.agent.meta,
                        self.agent.cfg.number("context_window").map(|w| w as i64),
                    );
                    Self::say(log, p, &status, "dim");
                    if ok && !self.titling && session::auto_titles() {
                        // one small call of its own, in a thread: the session goes on meanwhile
                        self.titling = true;
                        let dir = self.dir.clone();
                        std::thread::spawn(move || {
                            session::auto_title(&dir);
                        });
                    }
                    self.program_outcome = Some((ok, if ok { String::new() } else { text.clone() }));
                    if ok {
                        self.notify_turn_end();
                    }
                }
                "transcript_edit" => {
                    self.flush_reply(log, p);
                    self.context_edited(log, &data);
                }
                _ => {}
            }
        }
    }

    /// Says a turn is done: a system notification or a bell, when the terminal is not in the foreground and
    /// the `notify` setting allows it (`off` silences both; `bell` only rings).
    fn notify_turn_end(&self) {
        // Windows can tell whether this terminal owns the foreground; Unix has no cheap check, so notify always.
        if cfg!(windows) && crate::platform::notify::foreground_is_terminal() {
            return;
        }
        let setting = settings::load_settings();
        let mode = setting
            .get("notify")
            .and_then(Value::as_str)
            .unwrap_or("system");
        if mode.eq_ignore_ascii_case("off") || mode.eq_ignore_ascii_case("none") {
            return;
        }
        let title = session::info(&self.dir)
            .map(|info| info.title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "Freehand".to_string());
        // Codex/Grok style: OSC 9 / OSC 777 / OSC 99 to the terminal itself, or BEL where the terminal has no
        // notification protocol. No hidden Win32 window and no tray icon is ever created by a terminal session.
        let mode = match mode {
            "system" | "auto" => "system",
            other => other,
        };
        crate::platform::notify::terminal_notify(&title, "The model is done.", mode);
    }

    /// The share of the context window the session is using. `None` only when no usable window is configured:
    /// before the first response this is an estimate from the transcript, so the bar is never blank.
    fn context_level(&self) -> Option<f64> {
        let window = self
            .agent
            .cfg
            .number("context_window")
            .filter(|w| *w > 0.0)?;
        let used = self
            .agent
            .meta
            .get("last_context_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if let Some((share, at)) = self.context_estimate
            && Some(at)
                == self
                    .agent
                    .meta
                    .get("last_context_tokens")
                    .and_then(Value::as_i64)
        {
            return Some(share.clamp(0.0, 1.0));
        }
        if used > 0.0 {
            return Some((used / window).clamp(0.0, 1.0));
        }
        Some((crate::compaction::estimate_items(&self.agent.items) as f64 / window).clamp(0.0, 1.0))
    }

    /// A context edit: the bar shows the runtime's token estimate until the next request reports real usage, and
    /// the stage plays when the move is big enough to see it.
    fn context_edited(&mut self, log: &mut ScreenLog, data: &Value) {
        let before = self.context_level();
        let window = self.agent.cfg.number("context_window");
        let after_tokens = data["tokens_after_est"].as_f64();
        if let (Some(before), Some(window), Some(tokens)) = (before, window, after_tokens) {
            let after = (tokens / window).min(1.0);
            self.context_estimate = Some((
                after,
                self.agent
                    .meta
                    .get("last_context_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ));
            // A fresh session has a real baseline of 0 now, so a zero-token event must not announce an edit.
            if (after - before).abs() <= f64::EPSILON {
                return;
            }
            let note = crate::export::edit_note(data);
            if (after - before).abs() > 0.005 && !data["viewed"].as_bool().unwrap_or(false) {
                self.slam_request = Some((
                    before,
                    after,
                    note.clone(),
                    data["when"].as_str() != Some("between turns"),
                ));
            }
            let p = self.palette();
            let mut line = Line::new();
            line.add(" ◆ ", Style::fg(p.text));
            line.add(
                "The model edited its own context",
                Style {
                    fg: Some(p.text.to_string()),
                    bold: true,
                    ..Style::default()
                },
            );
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
        self.deferred_notice = false;
        self.turn_t0 = home::now();
        *lock(&self.live) = Live {
            doing: "Thinking".into(),
            ..Live::default()
        };
        let generation = self.turn_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let current = self.turn_gen.clone();
        let (live, events, busy) = (self.live.clone(), self.events.clone(), self.busy.clone());
        self.turn_finished.store(false, Ordering::SeqCst);
        let finished = self.turn_finished.clone();
        let dir = self.dir.clone();
        let inbox = self.inbox.clone();
        let hooks = self.agent.hooks.clone();
        let question_box = self.questions.clone();
        let t0 = self.turn_t0;
        let mut text = text;
        if self.fresh {
            text = session::context_block(&self.cwd, self.trusted(), self.agent.cfg.text("shell"))
                + &text;
            self.fresh = false;
        }
        std::thread::spawn(move || {
            let mut agent = match Agent::open(&dir) {
                Ok(agent) => agent,
                Err(e) => {
                    if current.load(Ordering::SeqCst) == generation {
                        lock(&events).push((
                            "note".into(),
                            json!(format!("cannot open the session: {e}")),
                        ));
                    }
                    finished.store(false, Ordering::SeqCst);
                    busy.store(false, Ordering::SeqCst);
                    return;
                }
            };
            agent.log_to_stderr = false;
            agent.set_inbox(inbox.clone());
            agent.hooks = hooks;
            agent.user_input = Some(question_box.clone());
            agent.load_prompt();
            agent.steerable = true;
            if agent.start().is_err() {
                if current.load(Ordering::SeqCst) == generation {
                    lock(&events).push(("note".into(), json!("the session could not be loaded")));
                }
                finished.store(false, Ordering::SeqCst);
                busy.store(false, Ordering::SeqCst);
                return;
            }
            agent.login_hint = login_hint_for(&agent.cfg).into();
            {
                let (live, events) = (live.clone(), events.clone());
                let current = current.clone();
                agent.set_observer(Box::new(move |kind, data| {
                    Interactive::observe(kind, data, &live, &events, generation, &current)
                }));
            }
            // The turn goes through `submit` either way, so it takes the session lock, syncs, flushes the harness
            // notes, journals the message and saves the transcript; with images, the message is the text and then
            // the pictures, as `agent.py` builds it.
            let caps = agent.capabilities();
            let mut parts: Vec<Value> = Vec::new();
            for (_, data) in &images {
                // kept with the session, as the export and the page read them back: one file per part, so the
                // folder and the journal's image count stay in step
                let path = crate::export::store_image(&dir, data);
                parts.push(caps.image_part(data, path.as_deref()));
            }
            // Run by `submit` while it still holds the session lock: saved after that, this could replace the turn
            // another process had started meanwhile. What was on screen when the person stopped the turn stays in
            // the conversation, for the model too.
            let live_stop = Arc::clone(&live);
            let mut stopped = move |agent: &mut Agent| {
                let (said, said_at) = {
                    let live = lock(&live_stop);
                    (live.said.trim().to_string(), live.said_at)
                };
                let cut = if agent.items.len() == said_at {
                    said
                } else {
                    String::new()
                };
                let kept =
                    crate::control::said_item(agent.provider, &cut).filter(|_| !cut.is_empty());
                if kept.is_some() {
                    agent.journal("assistant", json!({"text": cut}));
                }
                agent.interrupted();
                if let Some(item) = kept {
                    agent.items.push(item);
                    agent.save_transcript(true);
                    agent.save_meta();
                }
            };
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                agent.submit_with_images_after_stop(&text, &parts, Some(&mut stopped))
            }));
            let outcome = match ran {
                Ok(outcome) => outcome,
                Err(_) => {
                    // The turn's own state is gone with the panic; the session on disk is what the next turn
                    // reads, so the interface only has to stop saying it is busy.
                    let why = super::last_panic().unwrap_or_else(|| "(no message)".into());
                    agent.log(&format!("the turn panicked: {why}"));
                    Err(Stop::Model(crate::agent::failures::ModelError::new(
                        0,
                        format!("the turn stopped after a panic: {why}"),
                    )))
                }
            };
            let solved =
                matches!(&outcome, Ok(o) if matches!(o.status.as_str(), "replied" | "done"));
            question_box.finish_turn(solved);
            if current.load(Ordering::SeqCst) == generation {
                report(outcome, &events, t0);
            }
            finished.store(true, Ordering::SeqCst);
            busy.store(false, Ordering::SeqCst);
            // What the model's last step did not take: the turn is over, so it goes back to the input rather than
            // waiting invisibly for the next one.
            let unsent: Vec<String> = {
                let mut inbox = lock(&inbox);
                inbox.take().into_iter().map(|(text, _)| text).collect()
            };
            if !unsent.is_empty() && current.load(Ordering::SeqCst) == generation {
                lock(&events).push(("unsent".into(), json!(unsent)));
            }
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
            inputs::FileIndex::new(&self.cwd).with_project(self.project_path().as_deref()),
            inputs::ProjectHistory::new(&crate::home::home().join("history"), &self.cwd),
            ScreenLog::new(),
        )
    }

    /// The project folder this session belongs to (session.json's project, else its cwd).
    fn project_path(&self) -> Option<PathBuf> {
        let info = crate::session::info(&self.dir)?;
        info.data
            .get("project")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .or_else(|| info.data.get("cwd").and_then(Value::as_str))
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }

    fn additional_directory(&mut self, area: &mut InputArea, arg: &str, remove: bool) {
        let p = self.palette();
        let Some(project) = self.project_path() else {
            Self::say(
                &mut area.log,
                p,
                "Open a project to manage additional folders.",
                "dim",
            );
            return;
        };
        let paths = crate::session::additional_directories(&project);
        let arg = if !arg.trim().is_empty() {
            arg.trim().to_string()
        } else if remove {
            if paths.is_empty() {
                Self::say(&mut area.log, p, "No additional folders.", "dim");
                return;
            }
            let rows: Vec<(String, String)> = paths
                .iter()
                .map(|path| (path.display().to_string(), String::new()))
                .collect();
            match super::select(
                &mut area.log,
                p,
                &super::Question {
                    title: "Remove a folder from @ completion",
                    subtitle: "",
                    rows: &rows,
                    typed: None,
                    keys: "",
                },
                0,
                false,
            ) {
                Pick::Row(i) => rows[i].0.clone(),
                _ => return,
            }
        } else {
            match super::ask(
                &mut area.log,
                p,
                "Add a folder to @ completion",
                "A folder searched in @ mentions without changing the working directory",
                &self.cwd.display().to_string(),
                false,
            ) {
                Some(value) => value,
                None => return,
            }
        };
        match crate::session::set_additional_directory(&project, &self.cwd, &arg, remove) {
            Ok(paths) => {
                let text = if paths.is_empty() {
                    "No additional folders.".to_string()
                } else {
                    format!(
                        "Additional folders for @ completion:
{}",
                        paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(
                                "
"
                            )
                    )
                };
                Self::say(&mut area.log, p, &text, "dim");
                area.files = inputs::FileIndex::new(&self.cwd).with_project(Some(&project));
            }
            Err(e) => Self::say(&mut area.log, p, &e, "err"),
        }
    }

    /// What is waiting for the model's next step: the typed text for the display, the model's text for the
    /// agent, and the images the message carries. A text-only message steers a running response when one can take
    /// it; one with images waits for the next step, where the agent stores the pictures with the session and puts
    /// them in with the text.
    fn queue(
        &mut self,
        typed: String,
        model: String,
        images: Vec<(String, Vec<u8>)>,
        labels: Vec<String>,
    ) {
        lock(&self.inbox).push(model.clone(), images);
        self.sent_as.push(SentAs {
            typed: typed.clone(),
            model,
            labels,
        });
        self.queued.push(typed);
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
        let caps = self.agent.capabilities();
        if self.images.len() >= caps.max_images {
            Self::flash(
                log,
                self.palette(),
                &format!("{} images at most for {}", caps.max_images, caps.model),
            );
            return String::new();
        }
        // A picture larger than the sending budget is shrunk here, once, rather than refused: what the box
        // shows and what the model gets are then the same bytes, whichever interface the person used.
        let limit = crate::attachments::budget(&self.agent.cfg).min(caps.max_image_bytes);
        let data = match crate::attachments::prepare(data, limit) {
            Ok(data) => data,
            Err(why) => {
                Self::flash(
                    log,
                    self.palette(),
                    &format!("{label} was not attached ({why})"),
                );
                return String::new();
            }
        };
        if !caps.accepts_images() {
            Self::flash(
                log,
                self.palette(),
                &format!(
                    "{} does not accept images natively; it will be saved for local bash inspection (or switch models with /model).",
                    caps.model
                ),
            );
        }
        let size = Self::size_text(data.len());
        self.images.push((label.to_string(), data));
        let token = format!("[Image #{}]", self.images.len());
        // Said in passing: the token in the box is short, and what it stands for would otherwise be invisible.
        Self::flash(log, self.palette(), &format!("{token} {label} · {size}"));
        token
    }

    fn flash(log: &mut ScreenLog, p: &style::Palette, text: &str) {
        Self::say(log, p, text, "warn");
    }

    /// What the model receives: pasted text expanded, `[Image #n]` and named image files attached. Returns
    /// (text, images as (label, bytes), attachment labels to show, problems).
    fn compose(&mut self, text: &str) -> Composed {
        let text = self.expand_pastes(text);
        let budget = crate::attachments::budget(&self.agent.cfg);
        let caps = self.agent.capabilities();
        let mut problems = Vec::new();
        let mut labels = Vec::new();
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        let mut seen: Vec<usize> = Vec::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find("[Image #") {
            let tail = &rest[at + 8..];
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            let Some(n) = digits
                .parse::<usize>()
                .ok()
                .filter(|_| tail[digits.len()..].starts_with(']'))
            else {
                rest = &rest[at + 8..];
                continue;
            };
            if !seen.contains(&n) && n >= 1 && n <= self.images.len() {
                seen.push(n);
                let (label, data) = self.images[n - 1].clone();
                if images.len() >= caps.max_images {
                    problems.push(format!(
                        "Only {} images can be attached per message.",
                        caps.max_images
                    ));
                    break;
                }
                // Prepared for the budget in force when it was picked; the model may have changed since.
                match crate::attachments::prepare(data, budget) {
                    Ok(data) => {
                        labels.push(format!(
                            "[Image #{n}] {label} · {}",
                            Self::size_text(data.len())
                        ));
                        images.push((label, data));
                    }
                    Err(why) => problems.push(format!("{label} was not attached ({why})")),
                }
            }
            rest = &rest[at + 8 + digits.len() + 1..];
        }
        let (found, notes) = inputs::find_images(
            &text,
            &self.cwd,
            budget,
            caps.max_images.saturating_sub(images.len()),
        );
        problems.extend(notes);
        if !caps.accepts_images() && !found.is_empty() {
            problems.push(format!(
                "{} does not accept images natively; they are saved and passed as local files for bash (or switch models with /model).",
                caps.model
            ));
        }
        for (path, data) in found {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            labels.push(format!("{name} · {}", Self::size_text(data.len())));
            images.push((name, data));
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
        let cmd = if literal || stripped.is_empty() {
            String::new()
        } else {
            stripped
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        let mut stripped = stripped.to_string();
        if let Some((alias, to)) = ALIASES.iter().find(|(a, _)| *a == cmd) {
            stripped = format!("{to}{}", &stripped[alias.len()..]);
        }
        let cmd = ALIASES
            .iter()
            .find(|(a, _)| *a == cmd)
            .map_or(cmd, |(_, to)| to.to_string());
        if stripped.starts_with('/') && COMMANDS.iter().any(|(name, _)| *name == cmd) {
            if self.busy() && !BUSY_OK.contains(&cmd.as_str()) {
                // it cannot run mid-turn; back in the input, Enter runs it once the model is done. Say so once:
                // pressing Enter again is not news.
                self.prefill = stripped.clone();
                if !self.deferred_notice {
                    self.deferred_notice = true;
                    Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!(
                            "{cmd} runs once the model is done; it is back in the input (esc stops the model)"
                        ),
                        "dim",
                    );
                }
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
        if model_text.is_none() && !stripped.starts_with('/') {
            let taken: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
            let inline = usercommands::expand_inline(&self.cwd, text, self.trusted(), &taken);
            if inline != text {
                model_text = Some(inline);
            }
        }
        if model_text.is_none() && is_command_name(&cmd) {
            let near = self.menu_commands().into_iter().find(|(name, _)| {
                name.starts_with(&cmd) || name.contains(cmd.trim_start_matches('/'))
            });
            Self::say(
                &mut area.log,
                self.palette(),
                &format!(
                    "No command {cmd}.{} /help lists them; a space first sends it to the model.",
                    near.map_or(String::new(), |(n, _)| format!(" Did you mean {n}?"))
                ),
                "warn",
            );
            self.prefill = stripped;
            return None;
        }
        if !self.busy()
            && let Some(problem) = settings::credentials_problem(&self.agent.cfg)
        {
            // the message waits in the input while the person signs in
            self.prefill = text.to_string();
            Self::say(&mut area.log, self.palette(), &problem, "warn");
            Self::say(
                &mut area.log,
                self.palette(),
                "Run /login here to sign in with ChatGPT, or /provider to add an API key; then press Enter to send your message.",
                "dim",
            );
            return None;
        }
        let (model_text, images, labels, problems) =
            self.compose(model_text.as_deref().unwrap_or(text));
        if self.busy() {
            // A message with images waits for the model's next step as a text one does: the inbox never steers a
            // message that carries images, and the agent stores the pictures with the session when it delivers
            // the message, before the next call.
            for note in problems {
                Self::say(&mut area.log, self.palette(), &note, "warn");
            }
            self.queue(stripped.clone(), model_text, images, labels);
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
        let command = if share {
            text[1..].trim()
        } else {
            text[2..].trim()
        }
        .to_string();
        if command.is_empty() {
            return;
        }
        let limit = self
            .agent
            .cfg
            .number("tool_output_max_chars")
            .unwrap_or(40000.0) as usize;
        let first = command.lines().next().unwrap_or_default();
        let label = format!("Running {}", first.chars().take(48).collect::<String>());
        let chunks: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let tail_chunks = chunks.clone();
        let tail = Box::new(move || {
            let chunks = lock(&tail_chunks);
            inputs::shown_so_far(&chunks, 200_000)
        });
        let shell_cfg = self.agent.cfg.text("shell").map(str::to_string);
        let work = Box::new({
            let (command, cwd, chunks) = (command.clone(), self.cwd.clone(), chunks.clone());
            move |stop: Arc<std::sync::atomic::AtomicBool>| {
                inputs::run_shell(
                    &command,
                    &cwd,
                    shell_cfg.as_deref(),
                    limit,
                    &stop,
                    Some(chunks),
                )
            }
        });
        let (done, got) = super::wait(&mut area.log, self.palette(), &label, work, Some(tail));
        if !done {
            Self::say(
                &mut area.log,
                self.palette(),
                &format!("stopped: {}", first.chars().take(60).collect::<String>()),
                "warn",
            );
            return;
        }
        let Some(Ok((rc, output))) = got else {
            Self::say(
                &mut area.log,
                self.palette(),
                "The command could not be run.",
                "err",
            );
            return;
        };
        let p = self.palette();
        let mut line = Line::new();
        line.add(BRANCH, Style::fg(p.rule));
        line.add("$ ", Style::fg(p.shell));
        line.add(&command, Style::default());
        line.add(
            &format!("  [exit {rc}]"),
            Style::fg(if rc == 0 { p.dim } else { p.err }),
        );
        Self::print(&mut area.log, &line);
        for out in output.trim_end().split('\n').take(8) {
            let mut line = Line::new();
            line.add(&format!("{PIPE}    "), Style::fg(p.rule));
            line.add(
                &style::fit(out, area.log.width.saturating_sub(8).max(10)),
                Style::fg(p.dim),
            );
            Self::print(&mut area.log, &line);
        }
        if !share {
            return;
        }
        let shared = format!(
            "I ran this command myself:\n$ {command}\n{}\n[exit {rc}]",
            output.trim_end()
        );
        if self.busy() {
            // the model sees the output at its next step, but it is not one of the person's queued messages
            lock(&self.inbox).push(shared.clone(), Vec::new());
        } else {
            self.agent.append_note(&shared);
        }
        let later = if self.busy() {
            "at its next step"
        } else {
            "with your next message"
        };
        Self::say(
            &mut area.log,
            self.palette(),
            &format!("The model will see this output {later} (!! runs without sharing)."),
            "dim",
        );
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
                Self::say(
                    &mut area.log,
                    self.palette(),
                    "? on an empty input lists the keys. When the model asks a question it appears in place of the input: choose an option or type an answer; Esc skips it.",
                    "dim",
                );
            }
            "/status" => {
                let m = self.agent.meta.clone();
                let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
                let share = self
                    .context_level()
                    .map(|s| format!("{:.0}% of the window", s * 100.0))
                    .unwrap_or_else(|| "not reported yet".into());
                Self::say(
                    &mut area.log,
                    self.palette(),
                    &format!(
                        "{} · {} · context {} ({share})",
                        self.agent.cfg.model(),
                        self.agent.cfg.text_or("reasoning_effort", "none"),
                        crate::export::kfmt(get("last_context_tokens") as f64)
                    ),
                    "dim",
                );
                Self::say(
                    &mut area.log,
                    self.palette(),
                    &format!(
                        "session in {} out {} · {} model calls · {} tool calls",
                        crate::export::kfmt(get("input_tokens") as f64),
                        crate::export::kfmt(get("output_tokens") as f64),
                        get("turn"),
                        get("tool_calls")
                    ),
                    "dim",
                );
                if let Some(problem) = settings::credentials_problem(&self.agent.cfg) {
                    Self::say(&mut area.log, self.palette(), &problem, "warn");
                }
            }
            "/usage" => {
                let m = &self.agent.meta;
                let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
                let cost = if m.get("cost_known").is_none_or(crate::config::truthy) {
                    format!(
                        " · ${:.2}",
                        m.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)
                    )
                } else {
                    String::new()
                };
                Self::say(
                    &mut area.log,
                    self.palette(),
                    &format!(
                        "in {} (cached {}) · out {}{cost}",
                        crate::export::kfmt(get("input_tokens") as f64),
                        crate::export::kfmt(get("cached_tokens") as f64),
                        crate::export::kfmt(get("output_tokens") as f64)
                    ),
                    "dim",
                );
                Self::say(
                    &mut area.log,
                    self.palette(),
                    &format!("Your plan's usage page: {}", crate::auth::USAGE_URL),
                    "dim",
                );
            }
            "/model" => self.model_picker(area, rest),
            "/provider" => self.provider_menu(area),
            "/effort" => {
                let levels = crate::control::model_efforts(&self.agent.cfg, None);
                let rows: Vec<(String, String)> = levels
                    .iter()
                    .map(|l| (l.to_string(), String::new()))
                    .collect();
                if let Pick::Row(i) = super::select(
                    &mut area.log,
                    p,
                    &super::Question {
                        title: "Reasoning effort",
                        subtitle: "",
                        rows: &rows,
                        typed: None,
                        keys: "",
                    },
                    levels
                        .iter()
                        .position(|l| *l == self.agent.cfg.text_or("reasoning_effort", "high"))
                        .unwrap_or(2),
                    false,
                ) {
                    self.set_config(area, "reasoning_effort", json!(levels[i]));
                    self.trigger_status();
                }
            }
            "/prevent-sleep" => {
                let p = self.palette();
                match self.power.command(rest) {
                    Ok(message) => match self.power.update(self.busy()) {
                        Ok(()) => Self::say(&mut area.log, p, &message, "dim"),
                        Err(e) => Self::say(
                            &mut area.log,
                            p,
                            &format!("Cannot prevent sleep: {e}"),
                            "warn",
                        ),
                    },
                    Err(e) => Self::say(&mut area.log, p, &e, "warn"),
                }
            }
            "/thinking" => {
                let on = !self.agent.cfg.flag("show_thinking", false);
                self.set_config(area, "show_thinking", json!(on));
                Self::say(
                    &mut area.log,
                    self.palette(),
                    if on {
                        "Reasoning summaries are shown."
                    } else {
                        "Reasoning summaries are left out."
                    },
                    "dim",
                );
            }
            "/theme" => {
                let names = style::THEMES;
                let rows: Vec<(String, String)> = names
                    .iter()
                    .map(|n| (n.to_string(), String::new()))
                    .collect();
                if let Pick::Row(i) = super::select(
                    &mut area.log,
                    p,
                    &super::Question {
                        title: "Colours",
                        subtitle: "auto follows the terminal's background",
                        rows: &rows,
                        typed: None,
                        keys: "",
                    },
                    names
                        .iter()
                        .position(|n| *n == self.theme_setting.as_str())
                        .unwrap_or(0),
                    false,
                ) {
                    self.theme_setting = names[i].to_string();
                    self.theme = style::detect(Some(&self.theme_setting), None);
                    self.theme_probe = self.theme_setting == "auto";
                    let _ = settings::save_setting("theme", json!(names[i]));
                    Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!("Colours: {}", names[i]),
                        "dim",
                    );
                }
            }
            "/vim" => {
                self.vim = !self.vim;
                let _ = settings::save_setting(
                    "editor_mode",
                    json!(if self.vim { "vim" } else { "emacs" }),
                );
                Self::say(
                    &mut area.log,
                    self.palette(),
                    if self.vim {
                        "Vim keys in the input."
                    } else {
                        "The usual keys in the input."
                    },
                    "dim",
                );
            }
            "/mouse" => {
                self.mouse = !self.mouse;
                let _ = settings::save_setting("mouse", json!(self.mouse));
                // The terminal has to be told, not only the event filter above: while capture is on a terminal
                // never runs its own selection, so "off" with the mouse still held is the one state the message
                // below must not describe — the wheel and the drag both did nothing.
                let mut out = std::io::stdout();
                let _ = out.write_all(if self.mouse {
                    super::MOUSE_ON
                } else {
                    super::MOUSE_OFF
                });
                let _ = out.flush();
                Self::say(
                    &mut area.log,
                    self.palette(),
                    if self.mouse {
                        "Mouse capture on: the wheel scrolls, a drag copies."
                    } else {
                        "Mouse capture off: the terminal's own selection works."
                    },
                    "dim",
                );
            }
            "/new" => {
                // A fresh session in this window: the old turn is stopped, a new session directory is created, and
                // the switch clears the log and starts the context bar at zero.
                let _ = self.interrupt();
                crate::cancel::clear();
                let trusted = crate::settings::trust(&self.cwd) == Some(true);
                let mut overrides = Map::new();
                for key in [
                    "model",
                    "provider",
                    "api_base",
                    "auth",
                    "api_key_env",
                    "reasoning_effort",
                ] {
                    let value = self.agent.cfg.get(key);
                    if crate::config::truthy(value) {
                        overrides.insert(key.to_string(), value.clone());
                    }
                }
                match crate::session::create(&self.cwd, true, &overrides, trusted) {
                    Ok(dir) => {
                        if let Err(e) = self.switch_to(area, &dir) {
                            Self::say(
                                &mut area.log,
                                self.palette(),
                                &format!("Could not start a new session: {e}"),
                                "err",
                            );
                        }
                    }
                    Err(e) => Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!("Could not start a new session: {e}"),
                        "err",
                    ),
                }
            }
            "/rename" => {
                if rest.is_empty() {
                    Self::say(
                        &mut area.log,
                        self.palette(),
                        "Give the title after /rename.",
                        "warn",
                    );
                } else if let Err(e) = session::set_title(&self.dir, rest) {
                    Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!("Not renamed: {e}"),
                        "err",
                    );
                } else {
                    Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!("Renamed to {rest}."),
                        "dim",
                    );
                }
            }
            "/login" => self.login(area),
            "/logout" => self.logout(area),
            "/resume" => self.resume(area, rest),
            "/fork" => self.fork(area),
            "/export" => self.export(area, rest),
            "/copy" => self.copy_reply(area),
            "/context" => self.context(area),
            "/mcp" => Self::say(
                &mut area.log,
                self.palette(),
                "MCP servers and tools: run `handfree mcp` in a terminal.",
                "dim",
            ),
            "/skills" => Self::say(
                &mut area.log,
                self.palette(),
                "Skills: run `handfree skills` in a terminal.",
                "dim",
            ),
            "/add-dir" => self.additional_directory(area, rest, false),
            "/remove-dir" => self.additional_directory(area, rest, true),
            "/diff" | "/undo" => Self::say(
                &mut area.log,
                self.palette(),
                "File checkpoints (diff and undo) are not part of the interactive session yet; no files were touched.",
                "dim",
            ),
            _ => {}
        }
        None
    }

    fn status_payload(&self) -> Value {
        let cfg = &self.agent.cfg;
        let meta = &self.agent.meta;
        let elapsed = meta
            .get("t0")
            .and_then(Value::as_f64)
            .map(|t0| ((home::now() - t0).max(0.0) * 10.0).round() / 10.0);
        json!({
            "session": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            "cwd": self.cwd.display().to_string(),
            "model": cfg.get("model"),
            "provider": cfg.get("provider"),
            "effort": cfg.get("reasoning_effort"),
            "last_context_tokens": meta.get("last_context_tokens").cloned().unwrap_or(json!(0)),
            "context_window": cfg.get("context_window"),
            "input_tokens": meta.get("input_tokens").cloned().unwrap_or(json!(0)),
            "output_tokens": meta.get("output_tokens").cloned().unwrap_or(json!(0)),
            "cost_usd": meta.get("cost_usd").cloned().unwrap_or(json!(0.0)),
            "elapsed_s": elapsed.map_or(Value::Null, |e| json!(e)),
            "status": meta.get("status"),
        })
    }

    fn trigger_status(&mut self) {
        let payload = self.status_payload();
        self.status_cmd.trigger(payload);
        self.status_last_trigger = Some(std::time::Instant::now());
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

    /// Another session on the screen: its directory, agent, transcript, files and history replace this one's.
    /// Everything the turn thread and the input area use comes from `self`, so a half switch cannot write to the old
    /// folder by accident.
    fn switch_to(&mut self, area: &mut InputArea, dir: &Path) -> Result<(), String> {
        let info = crate::session::info(dir)
            .ok_or_else(|| format!("{} is not a readable session", dir.display()))?;
        let cwd = info
            .cwd()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.cwd.clone());
        if let Some(hooks) = &self.agent.hooks {
            hooks.end();
        }
        self.questions.clear();
        let mut fresh = Interactive::open(dir, &cwd, &Map::new(), None)?;
        let (files, history, mut log) = fresh.parts();
        log.width = area.width.max(40);
        log.height = area.height.max(10);
        fresh.banner(&mut log);
        fresh.replay(&mut log);
        *self = fresh;
        area.files = files;
        area.history = history;
        area.log = log;
        area.buffer.reset("");
        area.buffer.set_history(area.history.strings());
        // A press from the old session must not count as the first half of a double press in the new one.
        area.last_esc = None;
        area.reset_packet();
        area.reset_paste();
        area.menu.clear();
        area.menu_closed = true;
        area.help = false;
        // The new session replaces the log wholesale, and a picker may still be on the screen from choosing it:
        // paint every row rather than trusting the old screen's row cache.
        area.full_paint = true;
        area.bar_drawn = None;
        area.commands = self.menu_commands();
        Ok(())
    }

    /// The conversation this session already holds, drawn again after a switch. Only the conversation: the
    /// harness's own turn/status notes and the tool rows are bookkeeping, and a long session has hundreds of them.
    fn replay(&mut self, log: &mut ScreenLog) {
        let p = self.palette();
        let rows = replay_rows(&self.agent.items);
        let hidden = rows.len().saturating_sub(REPLAY_ROWS);
        if hidden > 0 {
            Self::say(
                log,
                p,
                &format!("— {hidden} earlier messages not shown —"),
                "dim",
            );
        }
        for (user, text) in rows.into_iter().skip(hidden) {
            if user {
                Self::user(log, p, &text, &[]);
            } else {
                for row in super::markdown::block(&text, log.width.max(8), BRANCH, REST, p) {
                    Self::print(log, &row);
                }
            }
        }
    }

    /// /resume [id|all]: an earlier session of this folder, or every folder's with `all` (and when this folder has
    /// none at all), switched to here.
    fn resume(&mut self, area: &mut InputArea, rest: &str) {
        let p = self.palette();
        if !rest.trim().is_empty() {
            match crate::session::find(rest.trim()) {
                Some(dir) => {
                    let name = dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    match self.switch_to(area, &dir) {
                        Ok(()) => Self::say(
                            &mut area.log,
                            self.palette(),
                            &format!("Resumed {name}."),
                            "dim",
                        ),
                        Err(e) => Self::say(
                            &mut area.log,
                            self.palette(),
                            &format!("Could not resume {name}: {e}"),
                            "err",
                        ),
                    }
                }
                None => Self::say(
                    &mut area.log,
                    p,
                    &format!("No single session matches {rest}."),
                    "err",
                ),
            }
            return;
        }
        // `all` (or `*`) asks for every folder; otherwise this folder's own, which is the list a person means when
        // two sessions are called the same thing.
        let wanted_all = matches!(rest.trim(), "all" | "*" | "--all");
        let mut found: Vec<crate::session::SessionInfo> = if wanted_all {
            crate::session::all_sessions()
                .into_iter()
                .filter(|s| s.path != self.dir)
                .take(50)
                .collect()
        } else {
            crate::session::for_cwd(&self.cwd, true)
                .into_iter()
                .filter(|s| s.path != self.dir)
                .collect()
        };
        // Nothing in this folder: every folder's, rather than "no earlier sessions" for someone who just walked in.
        let fell_back = found.is_empty() && !wanted_all;
        if fell_back {
            found = crate::session::all_sessions()
                .into_iter()
                .filter(|s| s.path != self.dir)
                .take(50)
                .collect();
        }
        let elsewhere = if wanted_all {
            found
                .iter()
                .filter(|s| {
                    !s.cwd().is_some_and(|c| {
                        crate::session::same_path(std::path::Path::new(c), &self.cwd)
                    })
                })
                .count()
        } else {
            crate::session::count_elsewhere(&self.cwd)
        };
        if found.is_empty() {
            Self::say(&mut area.log, p, "No earlier sessions.", "dim");
            return;
        }
        let rows: Vec<(String, String)> = found
            .iter()
            .map(|s| {
                let title = if s.title.is_empty() {
                    s.id.clone()
                } else {
                    s.title.chars().take(60).collect::<String>()
                };
                let when = crate::home::local_time(s.updated).minutes();
                let place = match s.cwd() {
                    Some(c) if !crate::session::same_path(std::path::Path::new(&c), &self.cwd) => {
                        let path = std::path::Path::new(&c);
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| c.to_string());
                        format!(" · {name}")
                    }
                    _ => String::new(),
                };
                (
                    title,
                    format!("{when} · {} turn(s) · {}{place}", s.turns, s.id),
                )
            })
            .collect();
        let subtitle = if fell_back {
            "Nothing in this folder: every folder's, newest first · Esc cancels".to_string()
        } else if wanted_all {
            format!("Every folder · {elsewhere} elsewhere · Esc cancels")
        } else if elsewhere > 0 {
            format!("This folder · {elsewhere} more elsewhere: /resume all · Esc cancels")
        } else {
            "This folder · Esc cancels".to_string()
        };
        if let Pick::Row(i) = super::select(
            &mut area.log,
            p,
            &super::Question {
                title: "Resume a session",
                subtitle: &subtitle,
                rows: &rows,
                typed: None,
                keys: "",
            },
            0,
            true,
        ) {
            let chosen = &found[i];
            let name = chosen
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let title = if chosen.title.is_empty() {
                "untitled".to_string()
            } else {
                chosen.title.clone()
            };
            match self.switch_to(area, &chosen.path) {
                Ok(()) => Self::say(
                    &mut area.log,
                    self.palette(),
                    &format!("Resumed {name} · {title}"),
                    "dim",
                ),
                Err(e) => Self::say(
                    &mut area.log,
                    self.palette(),
                    &format!("Could not resume {name}: {e}"),
                    "err",
                ),
            }
        }
    }

    /// /fork: this conversation copied into a new session, which is the one that goes on.
    fn fork(&mut self, area: &mut InputArea) {
        let p = self.palette();
        if self.agent.items.is_empty() {
            Self::say(
                &mut area.log,
                p,
                "Nothing to fork yet: send a message first.",
                "dim",
            );
            return;
        }
        let before = self
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.agent.save_transcript(true);
        match crate::session::fork(&self.dir) {
            Ok(dir) => {
                let after = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match self.switch_to(area, &dir) {
                    Ok(()) => Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!(
                            "Forked into {after}; the conversation goes on here. {before} is kept as it was."
                        ),
                        "dim",
                    ),
                    Err(e) => Self::say(
                        &mut area.log,
                        self.palette(),
                        &format!("Forked into {after}, but this session did not switch: {e}"),
                        "err",
                    ),
                }
            }
            Err(e) => Self::say(&mut area.log, p, &format!("Could not fork: {e}"), "err"),
        }
    }

    /// /export [md|html|PATH]: the same text `handfree sessions export` writes, saved to a file.
    fn export(&mut self, area: &mut InputArea, rest: &str) {
        let p = self.palette();
        let id = self
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let arg = rest.trim();
        let mut path = if arg.is_empty()
            || arg.eq_ignore_ascii_case("md")
            || arg.eq_ignore_ascii_case("markdown")
        {
            self.cwd.join(format!("freehand-{id}.md"))
        } else if arg.eq_ignore_ascii_case("html") {
            self.cwd.join(format!("freehand-{id}.html"))
        } else {
            PathBuf::from(arg)
        };
        if !path.is_absolute() {
            path = self.cwd.join(path);
        }
        let html = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
        let text = if html {
            crate::export::export_html(&self.dir)
        } else {
            crate::export::export_markdown(&self.dir)
        };
        match std::fs::write(&path, text) {
            Ok(()) => Self::say(
                &mut area.log,
                p,
                &format!("Exported to {}", path.display()),
                "dim",
            ),
            Err(e) => Self::say(
                &mut area.log,
                p,
                &format!("Could not write {}: {e}", path.display()),
                "err",
            ),
        }
    }

    /// /copy: the model's last reply, through the terminal's own clipboard path (OSC 52).
    fn copy_reply(&mut self, area: &mut InputArea) {
        let p = self.palette();
        match self.last_reply() {
            Some(text) => {
                let count = text.chars().count();
                area.copy_to_clipboard(&text);
                let message = format!("Copied {count} characters");
                area.flash(&message, 2.0);
                Self::say(&mut area.log, p, &message, "dim");
            }
            None => Self::say(&mut area.log, p, "No reply to copy yet.", "dim"),
        }
    }

    /// The model's last reply as text, skipping a message that held only tool calls.
    fn last_reply(&self) -> Option<String> {
        self.agent.items.iter().rev().find_map(|item| {
            if item["role"] != "assistant" {
                return None;
            }
            let text = message_text(item);
            (!text.trim().is_empty()).then_some(text)
        })
    }

    /// /context: how much is in the transcript and how much room is left.
    fn context(&mut self, area: &mut InputArea) {
        let p = self.palette();
        let m = &self.agent.meta;
        let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
        Self::say(
            &mut area.log,
            p,
            &format!(
                "transcript: {} items · in {} (cached {}) · out {}",
                self.agent.items.len(),
                crate::export::kfmt(get("input_tokens") as f64),
                crate::export::kfmt(get("cached_tokens") as f64),
                crate::export::kfmt(get("output_tokens") as f64)
            ),
            "dim",
        );
        match self.agent.cfg.number("context_window") {
            Some(window) if window > 0.0 => {
                let window = window as i64;
                let used = get("last_context_tokens");
                let free = (window - used).max(0);
                let share = self.context_level().map(|s| s * 100.0).unwrap_or(0.0);
                Self::say(
                    &mut area.log,
                    p,
                    &format!(
                        "window: {} tokens · using {} ({share:.0}%) · {} free{}",
                        crate::export::kfmt(window as f64),
                        crate::export::kfmt(used as f64),
                        crate::export::kfmt(free as f64),
                        if used == 0 {
                            " · nothing sent yet"
                        } else {
                            ""
                        }
                    ),
                    "dim",
                );
            }
            _ => Self::say(&mut area.log, p, "window: not known for this model", "dim"),
        }
    }

    /// The list a picker offers: opening `/model` asks the connection for its current list right away (bounded
    /// by `PICKER_TIMEOUT`) and only falls back to the saved list when that request fails.
    fn picker_models(
        &self,
        token: Option<&str>,
        base: &str,
        provider: &str,
    ) -> (Vec<Value>, Option<String>) {
        crate::models::models_for_picker(token.unwrap_or(""), base, provider)
    }

    fn model_picker(&mut self, area: &mut InputArea, _typed: &str) {
        let p = self.palette();
        let current = self.agent.cfg.model();
        let provider = self.agent.cfg.text_or("provider", "openai-responses");
        let kind = ProviderKind::parse(Some(&provider)).unwrap_or(ProviderKind::Responses);
        let base = self.agent.cfg.text_or("api_base", kind.api_base());
        let (listed, error) = match self.agent.list_token() {
            Ok(token) => self.picker_models(token.as_deref(), &base, &provider),
            Err(error) => (Vec::new(), Some(error)),
        };
        let contexts = crate::settings::models_cache();
        let mut rows: Vec<(String, String)> = vec![(
            current.clone(),
            Self::model_detail_in(&contexts, "this session's model", &current),
        )];
        for name in connections::saved_models(&self.agent.cfg.0).unwrap_or_default() {
            if !rows.iter().any(|r| r.0 == name) {
                rows.push((
                    name.clone(),
                    Self::model_detail_in(&contexts, "saved for this connection", &name),
                ));
            }
        }
        let mut seen: HashSet<String> = rows.iter().map(|r| r.0.clone()).collect();
        let mut subtitle = format!(
            "{provider} · {} · Enter picks · typing filters",
            if base.is_empty() {
                "the provider's address"
            } else {
                base.as_str()
            }
        );
        for model in listed {
            let name = model["slug"]
                .as_str()
                .or_else(|| model["id"].as_str())
                .or_else(|| model["name"].as_str())
                .unwrap_or_default()
                .to_string();
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let shown = model["display_name"]
                .as_str()
                .or_else(|| model["name"].as_str())
                .filter(|s| !s.is_empty() && *s != name)
                .unwrap_or_default()
                .to_string();
            let note = if shown.is_empty() {
                "listed by the provider".to_string()
            } else {
                shown
            };
            rows.push((name.clone(), Self::model_detail_in(&contexts, &note, &name)));
        }
        let names: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let prices = crate::pricing::standard_prices(&names);
        if !prices.is_empty() {
            subtitle.push_str(
                "
Standard USD / 1M tokens · read/write = cache",
            );
        }
        for row in rows.iter_mut() {
            if let Some(price) = prices.get(&row.0) {
                let hint = crate::pricing::price_hint(price);
                row.1 = if row.1.is_empty() {
                    hint
                } else {
                    format!("{} · {hint}", row.1)
                };
            }
        }
        if let Some(error) = &error {
            subtitle.push_str(&format!(" · {error}"));
        }
        let pick = super::select(
            &mut area.log,
            p,
            &super::Question {
                title: "Switch the model",
                subtitle: &subtitle,
                rows: &rows,
                typed: Some(("Use “{}”", "a name the service did not list")),
                keys: "",
            },
            0,
            true,
        );
        let name = match pick {
            Pick::Row(i) => rows[i].0.clone(),
            Pick::Typed(text) => text,
            _ => return,
        };
        if name == current {
            return;
        }
        // A pick moves the session through `switch_api`, then the setting is written to this session's config.
        if let Err(e) = self.agent.switch_api(&name, &provider, &Map::new()) {
            Self::say(
                &mut area.log,
                self.palette(),
                &format!("Not switched: {e}"),
                "err",
            );
            return;
        }
        self.set_config(area, "model", json!(name));
        if let Some(window) = settings::context_window(&name) {
            self.set_config(area, "context_window", json!(window));
        }
        Self::say(
            &mut area.log,
            self.palette(),
            &format!("Model: {name} (from the next turn)."),
            "dim",
        );
        self.trigger_status();
    }

    /// What a model row says: its note, then the context window when a catalog knows the model.
    /// `model_detail` against a cache read once, for a list of thousands of rows.
    fn model_detail_in(cache: &Map<String, Value>, note: &str, model: &str) -> String {
        match settings::context_window_in(cache, model) {
            Some(window) => format!("{note} · {} context", crate::export::kfmt(window as f64)),
            None => note.to_string(),
        }
    }

    /// Whether an address is this machine: a local server may need no key at all, as fx allows.
    fn loopback(base: &str) -> bool {
        let Some((scheme, rest)) = base.split_once("://") else {
            return false;
        };
        if scheme != "http" && scheme != "https" {
            return false;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = match authority.find('[') {
            Some(open) => authority[open + 1..].split(']').next().unwrap_or(""),
            None => authority.split(':').next().unwrap_or(""),
        };
        matches!(
            host.to_ascii_lowercase().as_str(),
            "localhost" | "127.0.0.1" | "::1"
        )
    }

    /// /login: the ChatGPT browser sign-in, on a thread so the wheel, Esc and Ctrl-C keep working while it waits.
    /// The URL goes into the log as a line like any other, selectable with the mouse.
    fn login(&mut self, area: &mut InputArea) {
        self.login_with(
            area,
            Arc::new(|url: &str| {
                let _ = platform::open_with_default(url);
            }),
        );
    }

    /// The sign-in itself; the opener is a parameter so the caller decides how the URL is opened.
    fn login_with(&mut self, area: &mut InputArea, open_browser: Arc<dyn Fn(&str) + Send + Sync>) {
        let p = self.palette();
        if self.logging_in.swap(true, Ordering::SeqCst) {
            Self::say(
                &mut area.log,
                p,
                "A ChatGPT sign-in is already waiting for the browser.",
                "dim",
            );
            return;
        }
        Self::say(
            &mut area.log,
            p,
            "ChatGPT sign-in: opening the browser; the log shows the link as well.",
            "dim",
        );
        let events = self.events.clone();
        let running = self.logging_in.clone();
        std::thread::spawn(move || {
            let store = crate::auth::Store::new();
            let notify = |text: &str| {
                let mut message = text.to_string();
                // The authorize URL is longer than the pane and would be clipped; a short path keeps it reachable
                // (and copyable on a machine where the browser opened somewhere else).
                if let Some(url) = text
                    .lines()
                    .find(|line| line.starts_with("http://") || line.starts_with("https://"))
                {
                    let path = home::home().join("login-url.txt");
                    if std::fs::write(&path, format!("{url}\n")).is_ok() {
                        message.push_str(&format!("\nThe full link is also in {}", path.display()));
                    }
                }
                lock(&events).push(("login".into(), json!({"text": message, "role": "dim"})));
            };
            let open = |url: &str| open_browser(url);
            let options = crate::auth::LoginOptions {
                new_account: false,
                port: crate::auth::DEFAULT_PORT,
                open_browser: &open,
                notify: &notify,
                timeout: std::time::Duration::from_secs(600),
            };
            let (role, text) = match crate::auth::login(&store, &options) {
                Ok((acct, first)) => {
                    let who = ["email", "subject"]
                        .iter()
                        .find_map(|k| {
                            acct.get(*k)
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or("");
                    if !acct.get("plan_usage").is_some_and(crate::config::truthy) {
                        let text = format!(
                            "Signed in as {who}, but plan usage was not granted: the ChatGPT plan cannot be used. Run /login again and allow it, or add an API key with /provider."
                        );
                        ("err", text)
                    } else {
                        let mut text = format!("Signed in with ChatGPT as {who}.");
                        if first {
                            text.push_str(&format!(
                                "\nUsing ChatGPT plan · Manage usage: {}",
                                crate::auth::USAGE_URL
                            ));
                        }
                        ("ok", text)
                    }
                }
                Err(e) => ("err", format!("Sign-in failed: {e}")),
            };
            lock(&events).push(("login".into(), json!({"text": text, "role": role})));
            running.store(false, Ordering::SeqCst);
        });
    }

    /// /logout: what `handfree logout` does with no service named: revoke and forget the ChatGPT sign-in.
    fn logout(&mut self, area: &mut InputArea) {
        let p = self.palette();
        if self.logging_in.load(Ordering::SeqCst) {
            Self::say(
                &mut area.log,
                p,
                "A sign-in is waiting for the browser; finish it, or wait for it to time out.",
                "dim",
            );
            return;
        }
        let store = crate::auth::Store::new();
        if !store
            .active()
            .is_some_and(|a| a.get("refresh_token").is_some_and(crate::config::truthy))
        {
            Self::say(&mut area.log, p, "Not signed in with ChatGPT.", "dim");
            return;
        }
        Self::say(&mut area.log, p, "Signing out of ChatGPT…", "dim");
        let events = self.events.clone();
        std::thread::spawn(move || {
            let (role, text) = match crate::auth::logout(&store) {
                Ok(true) => ("dim", "Signed out; the refresh token was revoked.".to_string()),
                Ok(false) => (
                    "warn",
                    "Signed out locally, but revocation could not be confirmed. To be sure, disconnect the sign-in in ChatGPT Settings > Security and login > Sign in with ChatGPT.".to_string(),
                ),
                Err(e) => ("err", format!("Sign-out failed: {e}")),
            };
            lock(&events).push(("login".into(), json!({"text": text, "role": role})));
        });
    }

    /// The model list for a connection, offered the way `/model` offers this session's.
    fn choose_model(
        &mut self,
        area: &mut InputArea,
        provider: &str,
        base: &str,
        token: Result<Option<String>, String>,
        saved: &[String],
        current: Option<&str>,
    ) -> Option<String> {
        let p = self.palette();
        let kind = ProviderKind::parse(Some(provider)).unwrap_or(ProviderKind::Responses);
        let base = if base.trim().is_empty() {
            kind.api_base()
        } else {
            base
        };
        let (listed, error) = match &token {
            Ok(token) => self.picker_models(token.as_deref(), base, provider),
            Err(error) => (Vec::new(), Some(error.clone())),
        };
        let contexts = crate::settings::models_cache();
        let mut rows: Vec<(String, String)> = Vec::new();
        if let Some(current) = current.filter(|m| !m.is_empty()) {
            rows.push((
                current.to_string(),
                Self::model_detail_in(&contexts, "this connection's model", current),
            ));
        }
        for name in saved {
            if !rows.iter().any(|r| r.0 == *name) {
                rows.push((
                    name.clone(),
                    Self::model_detail_in(&contexts, "saved for this connection", name),
                ));
            }
        }
        let mut seen: HashSet<String> = rows.iter().map(|r| r.0.clone()).collect();
        let mut subtitle = format!(
            "{provider} · {} · Enter picks · typing filters",
            if base.is_empty() { "its address" } else { base }
        );
        for model in listed {
            let name = model["slug"]
                .as_str()
                .or_else(|| model["id"].as_str())
                .or_else(|| model["name"].as_str())
                .unwrap_or_default()
                .to_string();
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let shown = model["display_name"]
                .as_str()
                .or_else(|| model["name"].as_str())
                .filter(|s| !s.is_empty() && *s != name)
                .unwrap_or_default()
                .to_string();
            let note = if shown.is_empty() {
                "listed by the provider".to_string()
            } else {
                shown
            };
            rows.push((name.clone(), Self::model_detail_in(&contexts, &note, &name)));
        }
        let names: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let prices = crate::pricing::standard_prices(&names);
        if !prices.is_empty() {
            subtitle.push_str(
                "
Standard USD / 1M tokens · read/write = cache",
            );
        }
        for row in rows.iter_mut() {
            if let Some(price) = prices.get(&row.0) {
                let hint = crate::pricing::price_hint(price);
                row.1 = if row.1.is_empty() {
                    hint
                } else {
                    format!("{} · {hint}", row.1)
                };
            }
        }
        if let Some(error) = &error {
            subtitle.push_str(&format!(" · {error}"));
        }
        let pick = super::select(
            &mut area.log,
            p,
            &super::Question {
                title: "Model",
                subtitle: &subtitle,
                rows: &rows,
                typed: Some(("Use “{}”", "a name the service did not list")),
                keys: "",
            },
            0,
            true,
        );
        match pick {
            Pick::Row(i) => Some(rows[i].0.clone()),
            Pick::Typed(text) => Some(text),
            _ => None,
        }
    }

    /// /provider: switch this session to a saved connection, or add a custom one from the interface.
    fn provider_menu(&mut self, area: &mut InputArea) {
        let p = self.palette();
        let overview = match connections::overview() {
            Ok(overview) => overview,
            Err(e) => {
                Self::say(
                    &mut area.log,
                    p,
                    &format!("Providers cannot be read: {e}"),
                    "err",
                );
                return;
            }
        };
        let current = self.agent.cfg.text_or("connection_id", "current");
        let mut rows: Vec<(String, String)> = Vec::new();
        let mut items: Vec<Value> = Vec::new();
        for item in overview["items"].as_array().into_iter().flatten() {
            let id = item["id"].as_str().unwrap_or_default().to_string();
            let name = item["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or(&id)
                .to_string();
            let config = &item["config"];
            let provider = config["provider"]
                .as_str()
                .unwrap_or(ProviderKind::Responses.name());
            let base = config["api_base"].as_str().unwrap_or("");
            let saved = item["models"].as_array().map_or(0, |m| m.len());
            let here = if id == current {
                "this session's · "
            } else {
                ""
            };
            let saved = if saved == 0 {
                String::new()
            } else {
                format!(" · {saved} saved model(s)")
            };
            rows.push((name, format!("{here}{provider} · {base}{saved}")));
            items.push(item.clone());
        }
        let add = rows.len();
        rows.push((
            "Add a provider…".to_string(),
            "a name, protocol, address, key and model".to_string(),
        ));
        let pick = super::select(
            &mut area.log,
            p,
            &super::Question {
                title: "Provider",
                subtitle: "Enter picks · a saved connection, or a new one",
                rows: &rows,
                typed: None,
                keys: "",
            },
            0,
            false,
        );
        match pick {
            Pick::Row(i) if i == add => self.new_provider(area),
            Pick::Row(i) => self.use_connection(area, &items[i]),
            _ => {}
        }
    }

    /// A saved connection picked in `/provider`: choose its model, convert the transcript if its API differs, and
    /// make it this session's provider.
    fn use_connection(&mut self, area: &mut InputArea, item: &Value) {
        let config = item["config"].as_object().cloned().unwrap_or_default();
        let provider = config
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(ProviderKind::Responses.name())
            .to_string();
        let kind = ProviderKind::parse(Some(&provider)).unwrap_or(ProviderKind::Responses);
        let base = config
            .get("api_base")
            .and_then(Value::as_str)
            .filter(|b| !b.is_empty())
            .unwrap_or(kind.api_base())
            .to_string();
        let env = config
            .get("api_key_env")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let auth = config.get("auth").and_then(Value::as_str).unwrap_or("auto");
        let official = base.trim_end_matches('/') == kind.api_base().trim_end_matches('/');
        let token: Result<Option<String>, String> = if auth == "chatgpt"
            || (auth == "auto"
                && kind == ProviderKind::Responses
                && official
                && crate::auth::Store::new().has_login())
        {
            Ok(crate::auth::Store::new().access_token(false).ok())
        } else {
            crate::auth::request_key(&env).map_err(|e| e.to_string())
        };
        let saved: Vec<String> = item["models"]
            .as_array()
            .map(|m| {
                m.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let current = config.get("model").and_then(Value::as_str);
        let Some(model) = self.choose_model(area, &provider, &base, token, &saved, current) else {
            return;
        };
        let mut settings = config.clone();
        settings.remove("model");
        settings.insert("connection_id".into(), item["id"].clone());
        if let Err(e) = self.agent.switch_api(&model, &provider, &settings) {
            Self::say(
                &mut area.log,
                self.palette(),
                &format!("Not switched: {e}"),
                "err",
            );
            return;
        }
        self.persist_connection(area, &settings, &model);
        let name = item["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .unwrap_or(&provider)
            .to_string();
        Self::say(
            &mut area.log,
            self.palette(),
            &format!("Provider: {name} · model {model} (from the next turn)."),
            "dim",
        );
    }

    /// A new connection, step by step: name, protocol, address, key and model, saved through `connections::mutate`
    /// so the web editor and this session see the same profile.
    fn new_provider(&mut self, area: &mut InputArea) {
        let p = self.palette();
        let name = loop {
            let Some(name) = super::ask(
                &mut area.log,
                p,
                "New provider",
                "A name for this connection",
                "",
                false,
            ) else {
                return;
            };
            if name.chars().count() <= 80 {
                break name;
            }
            Self::say(
                &mut area.log,
                p,
                "Name the connection (1–80 characters).",
                "warn",
            );
        };
        let protocols: Vec<(String, String)> = crate::providers::NAMES
            .iter()
            .map(|n| {
                let detail = match *n {
                    "openai-responses" => "OpenAI Responses: the ChatGPT sign-in or an API key",
                    "anthropic" => "Anthropic Messages: an API key",
                    _ => "OpenAI Chat Completions: a gateway or a local server",
                };
                (n.to_string(), detail.to_string())
            })
            .collect();
        let protocol = match super::select(
            &mut area.log,
            p,
            &super::Question {
                title: "Protocol",
                subtitle: "What the service speaks",
                rows: &protocols,
                typed: None,
                keys: "",
            },
            0,
            false,
        ) {
            Pick::Row(i) => protocols[i].0.clone(),
            _ => return,
        };
        let kind = match ProviderKind::parse(Some(&protocol)) {
            Ok(kind) => kind,
            Err(e) => {
                Self::say(&mut area.log, p, &e, "err");
                return;
            }
        };
        let default_base = kind.api_base();
        let base = loop {
            let subtitle = format!(
                "The service's http(s) address{}",
                if default_base.is_empty() {
                    ""
                } else {
                    " (leave empty for its default)"
                }
            );
            let Some(text) =
                super::ask(&mut area.log, p, "API base", &subtitle, default_base, false)
            else {
                return;
            };
            let base = if text.trim().is_empty() {
                default_base.to_string()
            } else {
                text.trim().to_string()
            };
            if base.is_empty() {
                Self::say(
                    &mut area.log,
                    p,
                    "An address is needed for this protocol.",
                    "warn",
                );
                continue;
            }
            let mut probe = Map::new();
            probe.insert("provider".into(), json!(protocol));
            probe.insert("api_base".into(), json!(base));
            match connections::validate(&Value::Object(probe)) {
                Ok(_) => break base,
                Err(e) => Self::say(&mut area.log, p, &format!("{e} · try again"), "warn"),
            }
        };
        let official = base.trim_end_matches('/') == kind.api_base().trim_end_matches('/');
        let login =
            kind == ProviderKind::Responses && official && crate::auth::Store::new().has_login();
        let local = Self::loopback(&base);
        let env_default = kind.api_key_env();
        // A custom service gets a variable of its own from `connections::mutate`; borrowing OPENAI_API_KEY here
        // would send an OpenAI key to a server that is not OpenAI.
        let fallback = if official { env_default } else { "" };
        let env = if login || local {
            fallback.to_string()
        } else {
            let subtitle = if fallback.is_empty() {
                "The variable the key is read from; empty gives this connection a variable of its own".to_string()
            } else {
                format!("The variable the key is read from; empty uses {fallback}")
            };
            match super::ask(
                &mut area.log,
                p,
                "Key environment variable",
                &subtitle,
                fallback,
                false,
            ) {
                Some(env) if !env.trim().is_empty() => env.trim().to_string(),
                _ => fallback.to_string(),
            }
        };
        let mut key: Option<String> = None;
        let mut token: Result<Option<String>, String> = if login {
            Ok(crate::auth::Store::new().access_token(false).ok())
        } else {
            crate::auth::request_key(&env).map_err(|e| e.to_string())
        };
        if !login && token.as_ref().is_ok_and(Option::is_none) {
            let subtitle = if env.is_empty() {
                "Paste it to save it with this connection; Enter skips a key".to_string()
            } else if local {
                format!("Optional for a local server: Enter skips (a key would be read from {env})")
            } else {
                format!(
                    "Not found in {env}: paste it to save it, or leave empty to set the variable yourself"
                )
            };
            key = super::ask(&mut area.log, p, "API key", &subtitle, "", true);
            token = Ok(key.clone());
        }
        let Some(model) = self.choose_model(area, &protocol, &base, token, &[], None) else {
            return;
        };
        let mut config = Map::new();
        config.insert("provider".into(), json!(protocol));
        if !base.is_empty() {
            config.insert("api_base".into(), json!(base));
        }
        if !env.is_empty() {
            config.insert("api_key_env".into(), json!(env));
        }
        config.insert(
            "auth".into(),
            json!(if login { "chatgpt" } else { "api_key" }),
        );
        config.insert("model".into(), json!(model));
        let mut request = Map::new();
        request.insert("operation".into(), json!("save"));
        request.insert("name".into(), json!(name));
        request.insert("config".into(), Value::Object(config.clone()));
        request.insert("default".into(), json!(true));
        if let Some(key) = &key {
            request.insert("key".into(), json!(key));
        }
        let saved = match connections::mutate(&request) {
            Ok(saved) => saved,
            Err(e) => {
                Self::say(&mut area.log, p, &format!("Not saved: {e}"), "err");
                return;
            }
        };
        let saved_id = saved.id;
        // `mutate` may give a custom connection its own key variable; the session must carry that name, not the
        // one this form would have guessed.
        let mut settings = connections::overview()
            .ok()
            .and_then(|overview| {
                let item = overview["items"]
                    .as_array()?
                    .iter()
                    .find(|item| item["id"].as_str() == Some(saved_id.as_str()))?;
                item["config"].as_object().cloned()
            })
            .unwrap_or(config);
        settings.remove("model");
        settings.insert("connection_id".into(), json!(saved_id));
        if let Err(e) = self.agent.switch_api(&model, &protocol, &settings) {
            Self::say(
                &mut area.log,
                p,
                &format!("Saved, but this session did not switch: {e}"),
                "err",
            );
            return;
        }
        self.persist_connection(area, &settings, &model);
        Self::say(
            &mut area.log,
            self.palette(),
            &format!("Provider: {name} · {protocol} · model {model} (from the next turn)."),
            "dim",
        );
    }

    /// Write the connection's settings to this session, so the next turn opens with them.
    fn persist_connection(
        &mut self,
        area: &mut InputArea,
        settings: &Map<String, Value>,
        model: &str,
    ) {
        if let Some(id) = settings.get("connection_id") {
            self.set_config(area, "connection_id", id.clone());
        }
        for (key, value) in settings {
            if key != "connection_id" && !value.is_null() {
                self.set_config(area, key, value.clone());
            }
        }
        self.set_config(area, "model", json!(model));
        if let Some(window) = settings::context_window(model) {
            self.set_config(area, "context_window", json!(window));
        }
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
                let first: String = t
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                let more = if t.contains('\n') {
                    format!("+{} lines", t.lines().count() - 1)
                } else {
                    String::new()
                };
                (first, more)
            })
            .collect();
        let pick = super::select(
            &mut area.log,
            self.palette(),
            &super::Question {
                title: "Search what you sent",
                subtitle: "Type to filter · Enter puts it in the input",
                rows: &rows,
                typed: None,
                keys: "",
            },
            0,
            true,
        );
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

    /// Ctrl-Q: manage what was queued while the model works. Enter takes a message back into the input to
    /// edit, Delete removes it from the queue for good.
    fn queue_picker(&mut self, area: &mut InputArea) {
        let left = area.left.clone();
        let rows: Vec<(String, String)> = self
            .queued
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let first: String = t
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                let more = if t.contains(char::from(10)) {
                    format!("+{} lines", t.lines().count() - 1)
                } else {
                    String::new()
                };
                (first, format!("#{} {}", i + 1, more))
            })
            .collect();
        if rows.is_empty() {
            area.flash("Nothing is queued", 1.5);
            self.prefill = left;
            return;
        }
        let p = self.palette();
        let at = std::cell::Cell::new(rows.len() - 1);
        let action = std::cell::Cell::new(0usize); // 1 = edit, 2 = delete
        let body = || {
            let mut out = Vec::new();
            let mut line = Line::new();
            line.add(" Queued messages", Style::bold());
            out.push(line);
            let mut hint = Line::new();
            hint.add(
                " enter takes one back into the input to edit · delete removes it · esc closes",
                Style::fg(p.dim),
            );
            out.push(hint);
            out.push(Line::new());
            for (i, (label, detail)) in rows.iter().enumerate() {
                let mut row = Line::new();
                let chosen = i == at.get();
                let mark = if chosen { " › " } else { "   " };
                let style = if chosen {
                    Style {
                        fg: Some(p.accent.to_string()),
                        bold: true,
                        ..Style::default()
                    }
                } else {
                    Style::default()
                };
                row.add(mark, style.clone());
                row.add(label, style);
                if !detail.is_empty() {
                    row.add(&format!("  {detail}"), Style::fg(p.dim));
                }
                out.push(row);
            }
            out
        };
        let mut on_key = |key: crossterm::event::KeyEvent| -> bool {
            use crossterm::event::KeyCode;
            match key.code {
                KeyCode::Up => at.set(at.get().saturating_sub(1)),
                KeyCode::Down => at.set((at.get() + 1).min(rows.len() - 1)),
                KeyCode::Enter => {
                    action.set(1);
                    return true;
                }
                KeyCode::Delete | KeyCode::Backspace => {
                    action.set(2);
                    return true;
                }
                KeyCode::Esc => return true,
                _ => {}
            }
            false
        };
        super::question(
            &mut area.log,
            p,
            &body,
            &mut on_key,
            std::time::Duration::from_millis(16),
        );
        match action.get() {
            1 => match self.take_back_index(at.get()) {
                Some(text) => {
                    self.prefill = text;
                    if !left.trim().is_empty() {
                        self.prefill.push(char::from(10));
                        self.prefill.push_str(&left);
                    }
                }
                None => {
                    area.flash("The model has read it already", 2.0);
                    self.prefill = left;
                }
            },
            2 => match self.take_back_index(at.get()) {
                Some(_) => {
                    area.flash("Removed from the queue", 1.5);
                    self.prefill = left;
                }
                None => {
                    area.flash("The model has read it already", 2.0);
                    self.prefill = left;
                }
            },
            _ => self.prefill = left,
        }
    }

    /// Esc Esc on an empty input: put the last message back in the input to send again or change.
    fn rewind(&mut self, area: &mut InputArea) {
        let entries = crate::export::timeline(&self.dir);
        let mut last: Option<String> = None;
        for entry in entries {
            if let crate::export::Entry::User {
                text,
                queued: false,
                ..
            } = entry
            {
                last = Some(crate::export::user_text(&text));
            }
        }
        match last {
            Some(text) if !text.trim().is_empty() => {
                Self::say(
                    &mut area.log,
                    self.palette(),
                    "Rewinding the conversation and the files is not part of handfree; the message is back in the input to send again.",
                    "dim",
                );
                self.prefill = text;
                let _ = area;
            }
            _ => Self::say(
                &mut area.log,
                self.palette(),
                "Nothing to rewind yet.",
                "dim",
            ),
        }
    }

    /// The welcome at the top of a clean page.
    fn banner(&mut self, log: &mut ScreenLog) {
        let p = self.palette();
        let drawn = log.width >= style::MARK_WIDTH + 24;
        let mark = style::mark(p);
        let about = format!(
            "{} · {}",
            self.agent.cfg.model(),
            self.agent.cfg.text_or("reasoning_effort", "none")
        );
        let beside: Vec<Line> = vec![
            {
                let mut line = Line::new();
                line.add(style::NAME, Style::bold());
                line.add(&format!("  v{}", crate::cli::VERSION), Style::fg(p.dim));
                line
            },
            {
                let mut line = Line::new();
                line.add(
                    style::SLOGAN,
                    Style {
                        fg: Some(p.dim.to_string()),
                        italic: true,
                        ..Style::default()
                    },
                );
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
        platform::console_utf8();
        super::install_panic_hook();
        crate::models::refresh_catalog_in_background();
        let mut out = std::io::stdout();
        let _ = terminal::enable_raw_mode();
        let _ = super::enter_terminal(&mut out);
        super::tui_live(true);
        // Declared after the terminal is entered, so it gives it back on every path out of this function.
        let _terminal = TerminalGuard;
        // Without this the terminal keeps the wheel for its own scrollback and we never see it, so the pane above
        // the input could not be scrolled at all. `/mouse` turns it off again, for the terminal's own selection.
        if this.mouse {
            let _ = out.write_all(super::MOUSE_ON);
        }
        let _ = out.flush();
        let (width, height) = terminal::size().unwrap_or((80, 24));
        area.log.width = width as usize;
        area.log.height = height as usize;
        area.width = width as usize;
        area.height = height as usize;
        area.bar_kind = this.bar_kind;
        // Ask the terminal for its background before the banner is drawn, so an auto theme picks the right
        // palette for the first frame instead of leaving old colours in the log.
        area.probe_theme_now();
        area.terminal_status.arm();
        this.banner(&mut area.log);
        if let Some(notice) = crate::updates::notice() {
            Self::say(&mut area.log, this.palette(), &notice, "dim");
        }
        crate::updates::check_later();
        // A session opened by id — `handfree resume`, `--resume`, `-c` — arrives with its transcript loaded,
        // and the screen used to show only the banner: the conversation was there for the model and nowhere
        // for the person. It is drawn here, under a line that says which session this is.
        if !this.agent.items.is_empty() {
            let p = this.palette();
            let name = this
                .dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let calls = this
                .agent
                .meta
                .get("model_calls")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            Self::say(
                &mut area.log,
                p,
                &format!(
                    "Resumed {name} · {calls} model calls · {}",
                    this.cwd.display()
                ),
                "dim",
            );
            this.replay(&mut area.log);
        }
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
                Read::Queue => this.queue_picker(&mut area),
            }
        }
        let _ = quit;
        // A turn still running goes with the session, unless the person asked to leave: Ctrl-D and /quit do not
        // wait for it, as Ctrl-C twice does not.
        if this.busy() && !quit {
            cancel::request();
            for _ in 0..100 {
                if !this.busy() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        if let Some(hooks) = &this.agent.hooks {
            hooks.end();
        }
        super::tui_live(false);
        let mut out = std::io::stdout();
        let _ = super::restore_terminal(&mut out);
        let _ = terminal::disable_raw_mode();
        let m = &this.agent.meta;
        let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
        let used = if get("input_tokens") > 0 {
            format!(
                "{} in · {} out",
                crate::export::kfmt(get("input_tokens") as f64),
                crate::export::kfmt(get("output_tokens") as f64)
            )
        } else {
            String::new()
        };
        println!(
            "{}",
            [
                "Session saved".to_string(),
                used,
                format!(
                    "handfree -c resumes it here (or --resume {})",
                    this.dir
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                )
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
        );
        platform::restore_console();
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
        let live = lock(&self.live);
        let pulse = 0.5 + 0.5 * (now * 2.0 * std::f64::consts::PI / meter::BREATH).sin();
        let mut line = Line::new();
        line.add(
            &format!(" {DOT} "),
            Style::fg(&style::tint(p.dim, p.accent, 0.35 + 0.65 * pulse, 0.0)),
        );
        let mut parts = vec![duration(now - self.turn_t0)];
        let tokens = live.stream_chars / 4;
        if tokens > 0 {
            parts.push(format!(
                "↓ {} tokens",
                crate::export::kfmt(tokens as f64).to_lowercase()
            ));
        }
        parts.push("esc to interrupt".into());
        let doing = live.doing.clone();
        let width = log.width;
        while parts.len() > 1
            && style::width(&doing) + style::width(&format!("  {}", parts.join(" · "))) + 5 > width
        {
            parts.pop(); // what is being done comes before the key and the count
        }
        let tail = format!("  {}", parts.join(" · "));
        let shown = style::fit(
            &doing,
            width.saturating_sub(style::width(&tail) + 6).max(12),
        );
        let text = if shown.ends_with('…') {
            shown
        } else {
            format!("{shown}…")
        };
        // one colour per character: this count is not a column count
        for (ch, colour) in text
            .chars()
            .zip(meter::shimmer(text.chars().count(), now, p))
        {
            line.push(ch, Style::fg(&colour));
        }
        line.add(&tail, Style::fg(p.dim));
        let mut out = vec![line];
        // A live status row under the activity: the turn, the context against the window, and the running totals.
        // It is drawn only while a turn runs and never appended to the conversation.
        let status = live_status(
            &self.agent.meta,
            self.agent.cfg.number("context_window").map(|w| w as i64),
        );
        let mut row = Line::new();
        row.add("   ", Style::default());
        row.add(
            &style::fit(&status, width.saturating_sub(3).max(12)),
            Style::fg(p.dim),
        );
        out.push(row);
        if let Some((name, shown)) = &live.tool
            && name == "bash"
        {
            let shown = clean_tool_text(shown);
            let mut row = Line::new();
            row.add(&format!("{PIPE}  "), Style::fg(p.rule));
            row.add("$ ", Style::fg(p.shell));
            row.add(
                &style::fit(&shown, width.saturating_sub(8).max(12)),
                Style::default(),
            );
            out.push(row);
        }
        for text in &self.queued {
            let mut row = Line::new();
            row.add(&format!("{PIPE}  "), Style::fg(p.rule));
            row.add("↳ ", Style::fg(p.accent));
            row.add(
                &style::fit(
                    text.lines().next().unwrap_or_default(),
                    width.saturating_sub(24).max(12),
                ),
                Style::fg(p.dim),
            );
            row.add(" · at the next step", Style::fg(p.dim));
            out.push(row);
        }
        out
    }

    fn activity_rows(&self) -> usize {
        let bash = lock(&self.live)
            .tool
            .as_ref()
            .is_some_and(|(name, _)| name == "bash");
        2 + self.queued.len() + usize::from(bash)
    }

    fn footer_parts(&self) -> (String, Option<f64>, String) {
        // The cumulative cost was repeated here and in every turn's status line; `/usage` has the breakdown.
        (
            format!(
                "{} · {}",
                self.agent.cfg.model(),
                self.agent.cfg.text_or("reasoning_effort", "none")
            ),
            self.context_level(),
            String::new(),
        )
    }

    fn interrupt(&mut self) -> Option<String> {
        if !self.busy() {
            return None;
        }
        cancel::request();
        // The UI is not waiting for the network: this turn is over here. A new generation and new idle and
        // completion flags mean the old thread's clones can only write to state nobody reads.
        self.turn_gen.fetch_add(1, Ordering::SeqCst);
        self.busy = Arc::new(AtomicBool::new(false));
        self.turn_finished = Arc::new(AtomicBool::new(false));
        self.events = Arc::new(Mutex::new(Vec::new()));
        self.live = Arc::new(Mutex::new(Live::default()));
        self.reply = super::markdown::Stream::new();
        self.in_reply = false;
        // Messages typed during the stopped turn belong to the person, not to the next turn's inbox. What the
        // model had not taken goes back to the input; what it had taken is already in the old turn's transcript.
        let pending = lock(&self.inbox).take();
        let mut back: Vec<String> = Vec::new();
        for (model, _) in pending {
            if let Some(at) = self.sent_as.iter().position(|s| s.model == model) {
                let typed = self.sent_as.remove(at).typed;
                self.queued.retain(|text| text != &typed);
                back.push(typed);
            }
        }
        self.queued.clear();
        self.sent_as.clear();
        if !back.is_empty() {
            self.prefill = back.join("\n");
        }
        Some("Stopped; you can keep typing. The request may still be in flight.".to_string())
    }

    fn on_paste(&mut self, log: &mut ScreenLog, data: &str) -> String {
        // Some terminals hand the program their own clipboard protocol instead of the text. Trust the system
        // clipboard over the packet, and never insert the packet itself.
        let mut replacing: Option<String> = None;
        if packet_like(data) {
            // The same answers the paste key takes: copied files, text, or nothing.
            let text = match platform::read_clipboard() {
                platform::Clipboard::Files(paths) => paths
                    .iter()
                    .map(|path| inputs::quote_path(path))
                    .collect::<Vec<_>>()
                    .join("\n"),
                platform::Clipboard::Text(text) if !packet_like(&text) => text,
                _ => {
                    Self::flash(log, self.palette(), "Ignored a terminal clipboard packet");
                    return String::new();
                }
            };
            replacing = Some(text);
        }
        let source = replacing.as_deref().unwrap_or(data);
        // A copied block usually ends with the newline that ended its last line: left in, it would put the
        // cursor on an empty row under the text and leave the box looking blank.
        let body = paste_body(source);
        let body = body.trim_end_matches('\n').to_string();
        let data = body.as_str();
        // An image copied as a data URL arrives as text; it is an attachment, not a paragraph.
        if let Some(rest) = data.strip_prefix("data:image/")
            && let Some((_meta, payload)) = rest.split_once(";base64,")
        {
            let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
            match base64::engine::general_purpose::STANDARD.decode(clean) {
                Ok(bytes) => {
                    let token = self.add_image(log, bytes, "clipboard");
                    return if token.is_empty() {
                        String::new()
                    } else {
                        format!("{token} ")
                    };
                }
                Err(_) => {
                    Self::flash(log, self.palette(), "That image data could not be decoded");
                    return String::new();
                }
            }
        }
        // Files dragged into the terminal or copied in a file manager: each one stands in the input as a short
        // token, and the model gets its path.
        let paths = inputs::pasted_paths(data, &self.cwd);
        if !paths.is_empty() {
            let mut tokens = String::new();
            for path in paths {
                let shown = path.display().to_string();
                // Read through the attachments budget: a drag of a stray 2 GB file must not be read into memory
                // just to be refused.
                if inputs::looks_like_image(&path)
                    && let Ok(bytes) = crate::attachments::read(&path)
                {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let token = self.add_image(log, bytes, &name);
                    if !token.is_empty() {
                        self.image_paths.push((self.images.len(), shown));
                        tokens.push_str(&token);
                        tokens.push(' ');
                        continue;
                    }
                }
                let n = self.files.len() + 1;
                tokens.push_str(&file_token(n, &shown));
                tokens.push(' ');
                self.files.push((n, shown));
            }
            if !tokens.is_empty() {
                return tokens;
            }
        }
        // A bare run of base64 is a wall of letters nobody can read, and guessing an image out of it is worse.
        let compact: String = data.chars().filter(|c| *c != '\n' && *c != '\r').collect();
        if compact.len() > 4096
            && compact
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        {
            // Not stored: nothing in the input stands for it, so it could never be sent or looked at.
            Self::flash(
                log,
                self.palette(),
                &format!(
                    "Pasted base64 text ({} KB) — not inserted",
                    data.len().div_ceil(1024)
                ),
            );
            return String::new();
        }
        if folds_as_paste(data) {
            let n = self.pastes.len() + 1;
            let token = pasted_token(n, data);
            self.pastes.push((n, data.to_string()));
            return format!("{token} ");
        }
        data.to_string()
    }

    fn set_paste(&mut self, n: usize, body: &str) -> usize {
        match self.pastes.iter_mut().find(|(slot, _)| *slot == n) {
            Some((_, text)) => *text = body.to_string(),
            None => self.pastes.push((n, body.to_string())),
        }
        paste_lines(body)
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

    fn pending_question(&mut self) -> Option<Value> {
        self.questions.snapshot().into_iter().next()
    }

    fn answer_question(
        &mut self,
        request_id: &str,
        answers: Option<Vec<String>>,
    ) -> Result<Value, String> {
        self.questions.answer(request_id, answers)
    }

    fn expand_last(&mut self) {}

    fn take_back(&mut self) -> Option<String> {
        let index = self.queued.len().checked_sub(1)?;
        self.take_back_index(index)
    }

    fn take_back_index(&mut self, index: usize) -> Option<String> {
        let typed = self.queued.get(index)?.clone();
        let at = self.sent_as.iter().position(|s| s.typed == typed)?;
        let model = self.sent_as[at].model.clone();
        {
            let mut inbox = lock(&self.inbox);
            if !inbox.take_back(&model) {
                return None;
            }
        }
        self.sent_as.remove(at);
        self.queued.remove(index);
        Some(typed)
    }

    fn take_unsent(&mut self) -> Option<String> {
        self.unsent.pop_front()
    }

    fn set_prefill(&mut self, text: String) {
        self.prefill = text;
    }

    fn take_slam(&mut self) -> Option<(f64, f64, String, bool)> {
        self.slam_request.take()
    }

    fn queued(&self) -> usize {
        self.queued.len()
    }

    fn clear_prefill(&mut self) {
        self.prefill.clear();
    }

    fn mouse_capture(&self) -> bool {
        self.mouse
    }

    fn take_theme_probe(&mut self) -> bool {
        let take = self.theme_setting == "auto" && self.theme_probe;
        self.theme_probe = false;
        take
    }

    fn report_terminal_theme(&mut self, light: bool) -> bool {
        if self.theme_setting != "auto" {
            return false;
        }
        let theme = if light { "light" } else { "dark" };
        if self.theme == theme {
            false
        } else {
            self.theme = theme;
            true
        }
    }

    fn sync_power(&mut self, working: bool) -> Option<String> {
        self.power
            .update(working)
            .err()
            .map(|e| format!("Cannot prevent sleep: {e}"))
    }

    fn status_line_text(&self) -> Option<String> {
        self.status_cmd.line()
    }

    fn skill_commands(&self) -> Vec<String> {
        self.skills.clone()
    }

    fn take_program_outcome(&mut self) -> Option<(bool, String)> {
        self.program_outcome.take()
    }

    fn program_title(&self) -> Option<String> {
        session::info(&self.dir)
            .map(|info| info.title)
            .filter(|t| !t.trim().is_empty())
    }

    fn tick_status(&mut self) {
        let Some(refresh) = self.status_cmd.refresh_s() else {
            return;
        };
        if self.busy() {
            return;
        }
        let due = self
            .status_last_trigger
            .is_none_or(|at| at.elapsed().as_secs_f64() >= refresh);
        if due {
            self.trigger_status();
        }
    }

    fn expand_pastes(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (n, body) in &self.pastes {
            text = text.replace(&pasted_token(*n, body), body);
        }
        for (n, path) in &self.files {
            text = text.replace(&file_token(*n, path), &inputs::quote_path(path));
        }
        text
    }

    fn for_history(&self, text: &str) -> String {
        let text = self.expand_pastes(text);
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find("[Image #") {
            out.push_str(&rest[..at]);
            let tail = &rest[at + 8..];
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() || !tail[digits.len()..].starts_with(']') {
                out.push_str("[Image #");
                rest = tail;
                continue;
            }
            let n: usize = digits.parse().unwrap_or(0);
            let mut end = at + 8 + digits.len() + 1;
            let had_space = rest[end..].starts_with(' ');
            if had_space {
                end += 1;
            }
            if let Some((_, path)) = self.image_paths.iter().find(|(slot, _)| *slot == n) {
                out.push_str(&format!("\"{path}\""));
                if had_space {
                    out.push(' ');
                }
            } else if (1..=self.images.len()).contains(&n) {
                // A clipboard image, which nothing can bring back, is left out.
            } else {
                // Literal labels are ordinary text, not unrecoverable clipboard attachments.
                out.push_str(&rest[at..end]);
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }

    fn reflow(&mut self, _width: usize) {}
}

/// The commands as /help groups them; the `/` menu lists them in this order.
const COMMAND_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Session",
        &[
            (
                "/status",
                "model, credentials, context and cost of this session",
            ),
            ("/new", "start a new session in this directory"),
            ("/rename", "give this session a title"),
            ("/quit", "leave (Ctrl-D also works)"),
        ],
    ),
    (
        "Model",
        &[
            ("/model", "switch the model"),
            ("/effort", "reasoning effort, among those the model takes"),
            (
                "/usage",
                "this session's tokens and cost (and your ChatGPT plan's page)",
            ),
        ],
    ),
    (
        "Setup",
        &[
            ("/theme", "dark or light colours, or auto (the terminal's)"),
            ("/vim", "vim keys in the input, or back to the usual ones"),
            (
                "/prevent-sleep",
                "keep the machine awake: off, while working, or always",
            ),
            (
                "/mouse",
                "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)",
            ),
            (
                "/thinking",
                "show the model's reasoning summaries or leave them out",
            ),
            ("/add-dir", "add a folder to @ file completion"),
            (
                "/remove-dir",
                "remove an additional folder from @ completion",
            ),
            ("/help", "commands and keys"),
        ],
    ),
];

pub(crate) const COMMANDS: &[(&str, &str)] = &[
    (
        "/status",
        "model, credentials, context and cost of this session",
    ),
    ("/new", "start a new session in this directory"),
    ("/rename", "give this session a title"),
    ("/quit", "leave (Ctrl-D also works)"),
    ("/model", "switch the model"),
    (
        "/provider",
        "add a provider from the interface, or switch to a saved one",
    ),
    ("/effort", "reasoning effort, among those the model takes"),
    (
        "/usage",
        "this session's tokens and cost (and your ChatGPT plan's page)",
    ),
    ("/theme", "dark or light colours, or auto (the terminal's)"),
    ("/vim", "vim keys in the input, or back to the usual ones"),
    (
        "/prevent-sleep",
        "keep the machine awake: off, while working, or always",
    ),
    (
        "/mouse",
        "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)",
    ),
    (
        "/thinking",
        "show the model's reasoning summaries or leave them out",
    ),
    ("/help", "commands and keys"),
    ("/resume", "switch to an earlier session in this window"),
    (
        "/fork",
        "copy this conversation into a new session and go on there",
    ),
    (
        "/export",
        "save this session as Markdown, or `/export html` / `/export notes.html`",
    ),
    ("/copy", "copy the model's last reply to the clipboard"),
    ("/context", "transcript size, tokens and the context window"),
    (
        "/login",
        "ChatGPT sign-in in your browser; Claude and Gemini need API keys, see /provider",
    ),
    ("/logout", "sign out of ChatGPT"),
    (
        "/mcp",
        "your MCP servers and their tools (run `handfree mcp`)",
    ),
    (
        "/skills",
        "the skills a new session here is told about (run `handfree skills`)",
    ),
    ("/add-dir", "add a folder to @ file completion"),
    (
        "/remove-dir",
        "remove an additional folder from @ completion",
    ),
];

/// Commands that are answered while the model works.
const BUSY_OK: [&str; 7] = [
    "/help",
    "/status",
    "/usage",
    "/theme",
    "/vim",
    "/mouse",
    "/prevent-sleep",
];
/// The words other coding agents use for these, so that habit does not end in "no command"; not in the menu.
const ALIASES: &[(&str, &str)] = &[
    ("/exit", "/quit"),
    ("/clear", "/new"),
    ("/branch", "/fork"),
    ("/connect", "/provider"),
];

fn is_command_name(cmd: &str) -> bool {
    let Some(rest) = cmd.strip_prefix('/') else {
        return false;
    };
    let mut chars = rest.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The text a transcript message carries, in any of the three API shapes.
/// Whether text is a terminal's clipboard-protocol packet rather than what the person copied.
fn packet_like(text: &str) -> bool {
    let visible = text.trim_start_matches('\u{1b}');
    if let Some(rest) = visible
        .strip_prefix(']')
        .or_else(|| visible.strip_prefix('】'))
    {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let tail = &rest[digits.len()..];
            if tail.starts_with(';') || tail.starts_with('；') {
                return true;
            }
        }
    }
    [
        "type=read",
        "status=OK",
        "status=DATA",
        "status=DONE",
        "pw=",
        "mime=",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// A bash command as one line in the log: its first line and how many more lines follow. A Python script or
/// heredoc is never drawn whole, and its tabs are widened so the frame's cell geometry matches the terminal's.
fn bash_tool_summary(command: &str) -> (String, usize) {
    let command = clean_tool_text(command);
    let lines: Vec<&str> = command.trim().split('\n').collect();
    let first = lines.first().copied().unwrap_or_default().to_string();
    (first, lines.len().saturating_sub(1))
}

/// A tool command or result as the log may draw it: escape runs and control bytes gone, carriage returns turned
/// into line breaks, tabs widened so the cell geometry the frame computes matches the terminal.
fn clean_tool_text(data: &str) -> String {
    let text = strip_terminal_sequences(data);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Pasted text as the model should read it: the terminal's escape runs gone, a carriage return per line turned
/// into a line break, and the other control bytes of terminal output (progress bars, bells) dropped.
fn paste_body(data: &str) -> String {
    let text = strip_terminal_sequences(data);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}
/// A file pasted by name: `[File #2 report.pdf]`, one editable unit that stands for its path.
pub(crate) fn file_token(n: usize, path: &str) -> String {
    let name = std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    // The token ends at the first `]`: a name with one in it would cut its own token short.
    let name = name.replace(']', ")");
    let shown: String = if name.chars().count() > 28 {
        name.chars().take(27).collect::<String>() + "…"
    } else {
        name
    };
    format!("[File #{n} {shown}]")
}

/// Pasted text longer than this many lines, or than this many characters, stands in the input as one
/// placeholder instead of a wall of text.
const PASTE_FOLD_LINES: usize = 12;
const PASTE_FOLD_CHARS: usize = 1200;

/// Whether a paste is long enough to hide behind `[Pasted text #N ...]`.
fn folds_as_paste(text: &str) -> bool {
    paste_lines(text) > PASTE_FOLD_LINES || text.chars().count() > PASTE_FOLD_CHARS
}

/// What a folded paste is called in the input: its lines when it has several, its characters when it is one
/// long line (`[Pasted text #2 4096 characters]`).
pub(crate) fn pasted_token(n: usize, text: &str) -> String {
    let lines = paste_lines(text);
    if lines > 1 {
        format!("[Pasted text #{n} +{lines} lines]")
    } else {
        let chars = text.trim_end().chars().count();
        format!("[Pasted text #{n} {chars} characters]")
    }
}

/// Lines in pasted text as an editor counts them: a newline at the end starts no line of its own.
fn paste_lines(data: &str) -> usize {
    // A console hands a pasted line break over as a carriage return as often as a line feed, and Windows hands a
    // paste over with CR: counted here as one break, so a block pasted with CR newlines is still counted by its
    // lines. (CR LF is one break, not two.) A break at the very end starts no line of its own.
    let mut lines = 1;
    let mut after_cr = false;
    for c in data.trim_end_matches(['\r', '\n']).chars() {
        match c {
            '\r' => {
                if !after_cr {
                    lines += 1;
                }
                after_cr = true;
            }
            '\n' => {
                if !after_cr {
                    lines += 1;
                }
                after_cr = false;
            }
            _ => after_cr = false,
        }
    }
    lines
}

/// Removes terminal escape runs from a paste; ordinary text, including Chinese and Windows paths, is kept byte
/// for byte (tabs, line breaks and carriage returns survive for the caller to normalise).
fn strip_terminal_sequences(text: &str) -> String {
    super::ansi::strip_sequences(text)
}

/// A user message without the `<context>` block the harness puts in front of the first one: the environment
/// and the skills are the harness's, not the person's, and replaying them puts a wall of XML where the
/// conversation should be.
fn strip_context(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("<context>")
        && let Some(end) = rest.find("</context>")
    {
        return rest[end + "</context>".len()..].trim_start_matches(char::is_whitespace);
    }
    text
}
/// The live status under the activity line: turn, context against the window, cumulative tokens and cost. It is
/// the same information the per-turn `[harness]` note carries, shown while it matters and not written anywhere.
fn live_status(meta: &Map<String, Value>, window: Option<i64>) -> String {
    let int = |key: &str| meta.get(key).and_then(Value::as_i64).unwrap_or(0);
    // Shorter than `kfmt`: this row shares the width with the activity line, so 571.0K becomes 571K.
    let compact = |n: i64| {
        if n >= 1_000_000 {
            format!("{:.2}M", n as f64 / 1e6)
        } else if n >= 1_000 {
            format!("{}K", n / 1_000)
        } else {
            n.to_string()
        }
    };
    let mut parts = vec![format!("turn {}", int("turn"))];
    let context = int("last_context_tokens");
    if context > 0 {
        let window = window
            .filter(|w| *w > 0)
            .map(|w| format!("/{}", compact(w)))
            .unwrap_or_default();
        parts.push(format!("ctx {}{window}", compact(context)));
    }
    let (input, cached, output) = (
        int("input_tokens"),
        int("cached_tokens"),
        int("output_tokens"),
    );
    if input > 0 || output > 0 {
        parts.push(format!(
            "in {} (cached {}) out {}",
            compact(input),
            compact(cached),
            compact(output)
        ));
    }
    let cost = meta.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    if cost > 0.0 && meta.get("cost_known").is_none_or(crate::config::truthy) {
        parts.push(format!("total ${cost:.2}"));
    }
    parts.join(" · ")
}

/// How many of a resumed session's messages are drawn: enough to pick the thread up, not the whole history.
const REPLAY_ROWS: usize = 6;

/// The rows a resumed session shows, newest kept: real user/assistant messages only. `[harness]` notes (the turn
/// status line, interruptions, repairs) and tool calls are not conversation and are left out.
fn replay_rows(items: &[Value]) -> Vec<(bool, String)> {
    let mut rows = Vec::new();
    for item in items {
        let kind = item["type"].as_str();
        let message = kind == Some("message") || (kind.is_none() && item["role"].is_string());
        if !message {
            continue;
        }
        let text = message_text(item);
        let text = strip_context(&text);
        if text.trim().is_empty() || text.trim_start().starts_with("[harness]") {
            continue;
        }
        rows.push((item["role"] == "user", text.to_string()));
    }
    rows
}

fn message_text(item: &Value) -> String {
    match &item["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part["text"]
                    .as_str()
                    .or_else(|| part["output_text"].as_str())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Where a 401 is fixed from here: the ChatGPT sign-in, or the connection's key and address.
fn login_hint_for(cfg: &crate::config::Config) -> &'static str {
    let kind = ProviderKind::of(cfg).unwrap_or(ProviderKind::Responses);
    let mode = cfg.text_or("auth", "auto");
    let official = cfg
        .text_or("api_base", kind.api_base())
        .trim_end_matches('/')
        == kind.api_base().trim_end_matches('/');
    if kind == ProviderKind::Responses
        && official
        && (mode == "auto" || mode == "chatgpt")
        && crate::auth::Store::new().has_login()
    {
        "/login"
    } else {
        "/provider"
    }
}

/// What a finished turn says in the log.
fn report(
    outcome: Result<crate::agent::Outcome, Stop>,
    events: &Arc<Mutex<Vec<(String, Value)>>>,
    t0: f64,
) {
    let mut events = lock(events);
    match outcome {
        Ok(outcome) => {
            let ok = matches!(outcome.status.as_str(), "replied" | "done");
            let text = if ok {
                format!("Worked for {}", duration(home::now() - t0))
            } else {
                format!("{}: {}", outcome.status, outcome.summary)
            };
            events.push(("turn".into(), json!({"ok": ok, "text": text})));
        }
        Err(Stop::Cancelled) => {
            events.push(("turn".into(), json!({"ok": false, "text": "Interrupted"})))
        }
        Err(Stop::Busy(message)) => {
            events.push(("turn".into(), json!({"ok": false, "text": message})))
        }
        Err(Stop::Model(err)) => events.push((
            "turn".into(),
            json!({"ok": false, "text": format!("error: {err}")}),
        )),
        Err(Stop::NeedLogin(message)) => {
            events.push(("turn".into(), json!({"ok": false, "text": message})))
        }
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    /// The block the harness writes in front of the first message is plumbing; a resumed session shows the
    /// person's own words.
    #[test]
    fn the_context_block_is_not_replayed() {
        let text = "<context>\n<environment>cwd: X</environment>\n</context>\n\n你好";
        assert_eq!(strip_context(text), "你好");
        assert_eq!(strip_context("你好"), "你好");
        assert_eq!(strip_context(""), "");
    }

    fn message(role: &str, text: &str) -> Value {
        let kind = if role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        serde_json::json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]})
    }

    #[test]
    fn a_resumed_session_shows_the_conversation_not_its_bookkeeping() {
        let items = vec![
            message(
                "user",
                "[harness] turn 320 | context 564,775 / 1,048,576 tokens",
            ),
            message("assistant", "hi"),
            serde_json::json!({"type": "function_call", "name": "bash", "arguments": "{}"}),
            message("user", "hello"),
            message("assistant", "still here"),
        ];
        assert_eq!(
            replay_rows(&items),
            vec![
                (false, "hi".to_string()),
                (true, "hello".to_string()),
                (false, "still here".to_string()),
            ]
        );
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn the_live_status_names_the_turn_the_context_and_the_totals() {
        let meta = serde_json::json!({
            "turn": 325,
            "last_context_tokens": 571000,
            "input_tokens": 106000,
            "cached_tokens": 105000,
            "output_tokens": 324000,
            "cost_usd": 0.56,
            "cost_known": true
        })
        .as_object()
        .cloned()
        .unwrap();
        let text = live_status(&meta, Some(1_048_576));
        assert!(text.contains("turn 325"), "{text}");
        assert!(text.contains("ctx 571K/1.05M"), "{text}");
        assert!(text.contains("in 106K (cached 105K) out 324K"), "{text}");
        assert!(text.contains("total $0.56"), "{text}");
        let no_window = live_status(&meta, None);
        assert!(no_window.contains("ctx 571K ·"), "{no_window}");
    }
}

#[cfg(test)]
mod spacing_tests {
    use super::*;

    #[test]
    fn a_user_message_is_preceded_by_a_rule_and_a_blank_row() {
        let p = style::palette("dark");
        let mut log = ScreenLog::new();
        log.rewrap(40);
        Interactive::user(&mut log, p, "hello", &[]);
        assert!(
            log.lines.iter().any(|l| l.contains("hello")),
            "the message is there"
        );
        assert!(
            log.lines.iter().any(|l| l.contains("──")),
            "a rule separates it from what came before"
        );
    }
}

#[cfg(test)]
mod wrap_text_tests {
    use super::*;

    #[test]
    fn a_long_message_wraps_at_spaces_before_it_cuts() {
        assert_eq!(
            Interactive::wrap_text("turn 325 context 571K", 10),
            vec!["turn 325", "context", "571K"]
        );
        assert_eq!(
            Interactive::wrap_text("abcdefghij", 4),
            vec!["abcd", "efgh", "ij"]
        );
        assert_eq!(Interactive::wrap_text("", 10), vec![""]);
    }
}

#[cfg(test)]
mod paste_body_tests {
    use super::*;

    #[test]
    fn a_terminals_line_endings_and_escapes_are_cleaned() {
        let raw = "\u{1b}[31mred\u{1b}[0m\r\nsecond\rthird\u{8}\u{7}";
        assert_eq!(paste_body(raw), "red\nsecond\nthird");
    }

    #[test]
    fn a_tab_and_chinese_text_survive_byte_for_byte() {
        let text = "a\tb\n中文🙂";
        assert_eq!(paste_body(text), text);
    }
}

#[test]
fn several_image_paths_in_one_paste_are_all_attached() {
    let dir = std::env::temp_dir().join(format!("handfree-image-paths-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let one = dir.join("one.png");
    let two = dir.join("two.png");
    std::fs::write(&one, b"png").unwrap();
    std::fs::write(&two, b"png").unwrap();
    let quoted = format!("\"{}\"", two.display());
    let text = format!("{}\n{}", one.display(), quoted);
    assert_eq!(inputs::pasted_paths(&text, &dir).len(), 2);
    // Windows' "Copy as path" writes them quoted, on one line, separated by spaces.
    let q = '"';
    let one_line = format!("{q}{}{q} {q}{}{q}", one.display(), two.display());
    assert_eq!(inputs::pasted_paths(&one_line, &dir).len(), 2);
    assert!(inputs::pasted_paths("one.png and two.png", &dir).is_empty());
    assert!(inputs::pasted_paths("missing.png", &dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_block_or_a_long_line_is_folded_and_a_short_paste_is_not() {
    let twelve = ["line"; PASTE_FOLD_LINES].join(
        "
",
    );
    assert!(!folds_as_paste(&twelve), "a boxful still shows its text");
    let thirteen = ["line"; PASTE_FOLD_LINES + 1].join(
        "
",
    );
    assert!(folds_as_paste(&thirteen), "one line past it folds");
    assert!(folds_as_paste(&"x".repeat(PASTE_FOLD_CHARS + 1)));
    assert!(!folds_as_paste(&"x".repeat(PASTE_FOLD_CHARS)));
    assert_eq!(pasted_token(2, &thirteen), "[Pasted text #2 +13 lines]");
    assert_eq!(
        pasted_token(3, &"x".repeat(5)),
        "[Pasted text #3 5 characters]"
    );
}

#[test]
fn adjacent_text_deltas_are_joined_and_other_events_stay_boundaries() {
    let events = vec![
        ("text".to_string(), serde_json::json!("Hel")),
        ("text".to_string(), serde_json::json!("lo")),
        ("tool".to_string(), serde_json::json!({"name": "bash"})),
        ("text".to_string(), serde_json::json!(" world")),
        ("text".to_string(), serde_json::json!("!")),
        ("turn".to_string(), serde_json::json!({"ok": true})),
    ];
    let joined = coalesce_events(events);
    assert_eq!(joined.len(), 4);
    assert_eq!(joined[0].0, "text");
    assert_eq!(joined[0].1.as_str(), Some("Hello"));
    assert_eq!(joined[1].0, "tool");
    assert_eq!(joined[2].1.as_str(), Some(" world!"));
    assert_eq!(joined[3].0, "turn");
}

#[test]
fn a_multiline_script_is_one_line_plus_a_count_with_control_bytes_gone() {
    let script = "python - <<'PY'\n\tprint('\x1b[31mred')\n\tprint(2)\nPY";
    let (first, extra) = bash_tool_summary(script);
    assert_eq!(first, "python - <<'PY'");
    assert_eq!(extra, 3);
    let cleaned = clean_tool_text("a\tb\x1b[31mc\r\nnext");
    assert_eq!(cleaned, "a    bc\nnext");
    assert!(!cleaned.contains('\t'));
    assert!(!cleaned.contains('\x1b'));
}
