#![allow(dead_code)]
//! Telling the terminal what this program is doing (OSC 7501) and showing progress in its tab bar (OSC 9;4).
//!
//! Terminals that understand OSC 7501 (including the REX terminal) probe a program with `ESC ] 7501 ; ? ST`;
//! a program that gets that reply answers with `state=working|done|blocked|error|idle`, an app identifier and
//! an optional base64 message. Terminals that do not understand it simply ignore every report, so the status
//! is only sent after the terminal confirms support, unless forced with HANDFREE_PROGRAM_STATUS=1.
//!
//! The tab title is the fallback every terminal shows: `handfree ⟳` while a turn runs, `handfree` otherwise.

use base64::Engine as _;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};

/// The query written to the terminal at startup: OSC 7501 capability probe, terminated by ST.
pub const QUERY: &[u8] = b"\x1b]7501;?\x1b";
const WAIT: Duration = Duration::from_secs(5);
const PREFIX: &str = "7501;?";
const MAX_SEQUENCE: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgramState {
    #[default]
    Idle,
    Working,
    Blocked(BlockedKind),
    Done,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl ProgramState {
    fn name(self) -> &'static str {
        match self {
            ProgramState::Idle => "idle",
            ProgramState::Working => "working",
            ProgramState::Blocked(_) => "blocked",
            ProgramState::Done => "done",
            ProgramState::Error => "error",
        }
    }
}

/// The OSC 7501 report a terminal reads, including its ST terminator.
pub fn encode(state: ProgramState, app: &str, message: Option<&str>) -> String {
    let mut report = format!("\x1b]7501;state={}", state.name());
    if !app.is_empty()
        && app.len() <= 32
        && app
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-'))
    {
        report.push_str(":app=");
        report.push_str(app);
    }
    if let ProgramState::Blocked(kind) = state {
        report.push_str(":kind=");
        report.push_str(match kind {
            BlockedKind::Permission => "permission",
            BlockedKind::Question => "question",
            BlockedKind::Auth => "auth",
        });
    }
    if let Some(message) = message {
        let clean: String = message
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let mut cut = String::new();
        for ch in clean.trim().chars() {
            if cut.len() + ch.len_utf8() > 2048 {
                break;
            }
            cut.push(ch);
        }
        let cut = cut.trim();
        if !cut.is_empty() {
            report.push_str(":msg=");
            report.push_str(&base64::engine::general_purpose::STANDARD.encode(cut));
        }
    }
    report.push_str("\x1b\u{5c}");
    report
}

/// The clear report, written when the interface gives the terminal back.
pub fn write_clear(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(b"\x1b]7501;state=clear\x1b")?;
    out.write_all(&[0x5c])?;
    out.write_all(b"\x1b]9;4;0;0\x07")?;
    out.write_all(b"\x1b]2;handfree\x07")?;
    Ok(())
}

/// Watches for the terminal's answer to the OSC 7501 probe without letting it reach the input.
/// crossterm decodes an OSC reply as `Alt+]`, the payload characters, and `Alt+\` or `Ctrl+G`; some Windows
/// console paths drop the ESC and deliver the same payload as a plain `]` onward, which is accepted only when
/// it is exactly the advertised capability reply. Everything else is buffered and handed back in order.
#[derive(Default)]
pub struct Probe {
    deadline: Option<Instant>,
    started: Option<Instant>,
    plain: bool,
    reply: String,
    buffered: VecDeque<Event>,
    ready: VecDeque<Event>,
    detected: Option<bool>,
}

impl Probe {
    pub fn arm(&mut self) {
        self.deadline = Some(Instant::now() + WAIT);
        self.started = None;
        self.plain = false;
        self.reply.clear();
        self.buffered.clear();
    }

    pub fn waiting(&self) -> bool {
        self.started.is_some() || self.deadline.is_some_and(|d| Instant::now() < d)
    }

    pub fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    fn key(ev: &Event) -> Option<(char, KeyModifiers)> {
        match ev {
            Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            }) => Some((*c, *modifiers)),
            _ => None,
        }
    }

    fn flush_buffered(&mut self) {
        self.ready.append(&mut self.buffered);
    }

    fn expire(&mut self) {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.deadline = None;
        }
        if self.started.is_some_and(|s| s.elapsed() >= WAIT) {
            self.fail();
        }
    }

    pub fn tick(&mut self) {
        self.expire();
    }

    pub fn feed(&mut self, ev: Event) {
        self.expire();
        let key = Self::key(&ev);
        if self.started.is_none() {
            let alt_bracket = matches!(key, Some((']', m)) if m.contains(KeyModifiers::ALT));
            let plain_bracket = matches!(key, Some((']', m)) if m.is_empty());
            if alt_bracket && self.deadline.is_some() {
                self.started = Some(Instant::now());
                self.deadline = None;
                self.plain = false;
                self.reply.clear();
                self.buffered.clear();
                self.buffered.push_back(ev);
            } else if plain_bracket && self.deadline.is_some() {
                self.started = Some(Instant::now());
                self.deadline = None;
                self.plain = true;
                self.reply.clear();
                self.buffered.clear();
                self.buffered.push_back(ev);
            } else {
                self.ready.push_back(ev);
            }
            return;
        }
        self.buffered.push_back(ev);
        let Some((c, m)) = key else {
            self.fail();
            return;
        };
        let plain_char = (m - KeyModifiers::SHIFT).is_empty();
        if (c == char::from(92) && m.contains(KeyModifiers::ALT))
            || (c == 'g' && m.contains(KeyModifiers::CONTROL))
            || (c == '\x07' && plain_char)
        {
            let reply = self.reply.strip_prefix(PREFIX).unwrap_or_default();
            if reply.contains("states=") && reply.contains("working") {
                self.detected = Some(true);
                self.buffered.clear();
                self.finish();
            } else {
                self.fail();
            }
            return;
        }
        if plain_char && self.reply.chars().count() < MAX_SEQUENCE {
            self.reply.push(c);
            if self.plain && !PREFIX.starts_with(&self.reply) {
                self.fail();
                return;
            }
            if self.plain && self.reply.len() >= PREFIX.len() {
                self.plain = false; // the prefix matched; carry on to the terminator
            }
            return;
        }
        self.fail();
    }

    fn finish(&mut self) {
        self.started = None;
        self.plain = false;
        self.reply.clear();
        self.deadline = None;
    }

    fn fail(&mut self) {
        self.finish();
        self.flush_buffered();
    }

    pub fn pop_ready(&mut self) -> Option<Event> {
        self.expire();
        self.ready.pop_front()
    }

    pub fn take_detected(&mut self) -> Option<bool> {
        self.detected.take()
    }
}

fn flag_from_env() -> Option<bool> {
    let value = std::env::var_os("HANDFREE_PROGRAM_STATUS")
        .or_else(|| std::env::var_os("FREEHAND_PROGRAM_STATUS"))?;
    match value.to_string_lossy().as_ref() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn enabled_from_settings() -> bool {
    let settings = crate::settings::load_settings();
    settings
        .get("show_terminal_progress")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

/// The terminal's program status, progress indicator and tab title for this interface.
pub struct TerminalStatus {
    enabled: bool,
    forced: Option<bool>,
    probe: Probe,
    probed: bool,
    supported: bool,
    desired: (ProgramState, Option<String>),
    last_status: Option<String>,
    progress: Option<bool>,
    title: Option<String>,
    visible: bool,
}

impl TerminalStatus {
    pub fn new() -> TerminalStatus {
        let forced = flag_from_env();
        let enabled = forced.unwrap_or_else(|| {
            std::io::IsTerminal::is_terminal(&std::io::stdout()) && enabled_from_settings()
        });
        TerminalStatus {
            enabled,
            forced,
            probe: Probe::default(),
            probed: false,
            supported: false,
            desired: (ProgramState::Idle, None),
            last_status: None,
            progress: None,
            title: None,
            visible: false,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    fn write(&self, bytes: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(bytes.as_bytes());
        let _ = out.flush();
    }

    /// Ask the terminal once whether it supports OSC 7501. Safe to call more than once.
    pub fn arm(&mut self) {
        if !self.enabled || self.probed {
            return;
        }
        self.probed = true;
        if self.forced == Some(true) {
            self.supported = true;
            self.publish();
            return;
        }
        if self.forced == Some(false) {
            self.supported = false;
            return;
        }
        self.probe.arm();
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(QUERY);
        let _ = out.write_all(&[0x5c]);
        let _ = out.flush();
    }

    pub fn tick(&mut self) {
        self.probe.tick();
    }

    pub fn has_ready(&self) -> bool {
        self.probe.has_ready()
    }

    pub fn waiting(&self) -> bool {
        self.probe.waiting()
    }

    /// Feed one input event; the reply is swallowed, and other events come back from `pop_ready`.
    pub fn feed(&mut self, ev: Event) {
        self.probe.feed(ev);
        if let Some(true) = self.probe.take_detected() {
            self.supported = true;
            self.publish();
        }
    }

    pub fn pop_ready(&mut self) -> Option<Event> {
        self.probe.pop_ready()
    }

    fn publish(&mut self) {
        if !self.enabled {
            return;
        }
        let (state, message) = &self.desired;
        let working = matches!(state, ProgramState::Working);
        let title = if working { "handfree ⟳" } else { "handfree" };
        if self.title.as_deref() != Some(title) {
            self.write(&format!("\x1b]2;{title}\x07"));
            self.title = Some(title.to_string());
        }
        if self.progress != Some(working) {
            self.write(if working {
                "\x1b]9;4;1;0\x07"
            } else {
                "\x1b]9;4;0;0\x07"
            });
            self.progress = Some(working);
        }
        if !(self.supported || self.forced == Some(true)) {
            return;
        }
        let report = encode(*state, "handfree", message.as_deref());
        if self.last_status.as_deref() != Some(report.as_str()) {
            self.write(&report);
            self.last_status = Some(report);
            self.visible = true;
        }
    }

    /// Set what this program is doing right now (an unchanged state is not sent again).
    pub fn set(&mut self, state: ProgramState, message: Option<String>) {
        if self.desired.0 == state && self.desired.1 == message {
            return;
        }
        self.desired = (state, message);
        self.publish();
    }

    /// The terminal is being given back: clear the status and progress indicator.
    pub fn clear(&mut self) {
        if !self.enabled {
            return;
        }
        let mut out = std::io::stdout().lock();
        let _ = write_clear(&mut out);
        let _ = out.flush();
        self.last_status = None;
        self.progress = None;
        self.title = None;
        self.visible = false;
    }
}

impl Default for TerminalStatus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), mods))
    }

    fn reply(payload: &str, st: bool) -> Vec<Event> {
        let mut out = vec![key(']', KeyModifiers::ALT)];
        out.extend(payload.chars().map(|c| key(c, KeyModifiers::empty())));
        out.push(if st {
            key(char::from(92), KeyModifiers::ALT)
        } else {
            key('g', KeyModifiers::CONTROL)
        });
        out
    }

    #[test]
    fn encodes_the_program_status_shape() {
        let report = encode(ProgramState::Working, "handfree", Some("Fix login"));
        assert!(report.starts_with("\x1b]7501;state=working:app=handfree:msg="));
        assert!(report.ends_with("\x1b\u{5c}"));
        let blocked = encode(ProgramState::Blocked(BlockedKind::Question), "handfree", None);
        assert!(blocked.contains(":kind=question"));
    }

    #[test]
    fn the_capability_reply_is_detected_and_swallowed() {
        let mut probe = Probe::default();
        probe.arm();
        for ev in reply(
            "7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth",
            true,
        ) {
            probe.feed(ev);
        }
        assert_eq!(probe.take_detected(), Some(true));
        assert!(probe.pop_ready().is_none());
        assert!(!probe.waiting());
    }

    #[test]
    fn typed_keys_while_waiting_are_kept() {
        let mut probe = Probe::default();
        probe.arm();
        probe.feed(key('a', KeyModifiers::empty()));
        for ev in reply("7501;?not-a-reply", true) {
            probe.feed(ev);
        }
        assert!(probe.take_detected().is_none());
        let mut chars = Vec::new();
        while let Some(ev) = probe.pop_ready() {
            if let Some((c, _)) = Probe::key(&ev) {
                chars.push(c);
            }
        }
        assert!(chars.contains(&'a'));
    }
}
