//! The live bottom of the interactive screen and the arrow-key pickers.
//!
//! Everything the agent prints scrolls above. Below it, while the model works, the thread's live end: an activity
//! line (what it is doing, for how long, what is queued); then the input between two rules; then either suggestions
//! for `/` commands and `@` files, the shortcut list (`?`), or a footer with the model, the context bar and cost on
//! the left and hints on the right.
//! When the model shrinks its context the bar moves up to a stage above the input, plays a slam there (meter.rs)
//! and moves back.
//!
//! prompt_toolkit's buffer, key-binding registry, layout and fragment renderer are not available here: the subset
//! this screen uses is built on `crossterm` (raw mode, key and mouse events, ANSI output).

use crate::inputs::FileIndex;
use crate::meter::{self, Kind};
use crate::style::{self, Palette};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::{cursor, queue, style as ct, terminal};
use std::collections::HashSet;
use std::io::Write;
use std::time::{Duration, Instant};

pub mod ansi;
pub mod host;
pub mod markdown;
#[cfg(feature = "syntax")]
pub mod syntax;
pub mod program_status;
pub mod theme_probe;

/// Set while the interface owns the terminal, so a panic is reported without tearing the screen down.
static TUI_LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The last panic's message and location, taken by whatever catches it to say what happened.
static PANIC_TEXT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// What the last caught panic said, for the notice; taken once, so the same panic is not reported twice.
/// Locks a mutex and recovers the guard if a holder panicked: one bad frame must not make every later frame
/// panic too. Every lock in the terminal interface goes through this.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn last_panic() -> Option<String> {
    lock(&PANIC_TEXT).take()
}

/// Runs one frame, and a frame that panics is reported instead of ending the session.
///
/// The hook leaves the screen alone while `TUI_LIVE` is set, so the terminal is still raw and on the alternate
/// screen when this catches: the notice is drawn by the next frame like any other message.
pub fn draw_guarded(frame: &mut dyn FnMut()) -> Option<String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(frame)) {
        Ok(()) => None,
        Err(_) => last_panic(),
    }
}

/// Says that the interface owns the terminal now (a panic keeps the screen), or that it is giving it back.
pub fn tui_live(live: bool) {
    TUI_LIVE.store(live, std::sync::atomic::Ordering::SeqCst);
}

/// Enters the alternate screen. `?5522` is a terminal *mode* (Kitty paste events), not just an OSC number: a
/// program that dies without clearing it leaves the terminal handing the next program protocol packets instead
/// of text. Handfree never wants paste events, so it turns the mode off whatever it inherited, then enables
/// the normal bracketed paste it does understand.
///
/// Keyboard reporting is the same kind of inherited mode. Terminals that speak the Kitty keyboard protocol get
/// crossterm's push/pop pair, so Ctrl-C and Esc arrive as keys rather than CSI-u text, and a modified key keeps
/// its modifier. Windows needs it too now: with bracketed paste on, the input arrives as a VT stream, where Enter
/// and Shift+Enter are the same carriage return unless the protocol reports the modifier - without this,
/// Shift+Enter sent instead of breaking the line. The inherited state is cleared first on Windows
/// (`KEYBOARD_RESET`), so a previous program that died after enabling the protocol cannot leave every Ctrl-C as
/// the literal characters `[99;5u`.
fn enter_terminal(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(b"\x1b[?5522l")?;
    #[cfg(windows)]
    out.write_all(KEYBOARD_RESET)?;
    // Enter the alternate screen first: the Kitty keyboard protocol keeps one flag stack per screen, and
    // `?1049h` switches to the alternate screen's own stack. Pushed before the switch, the flag lands on the
    // main screen's stack and the alternate screen begins with none - Enter and Shift+Enter are the same
    // carriage return again and Shift+Enter sends the message. After it, the flag stays active for the whole
    // session, and `restore_terminal` pops it before leaving the alternate screen.
    enter_alternate_screen(out)?;
    queue!(
        out,
        event::EnableBracketedPaste,
        terminal::Clear(terminal::ClearType::All),
        cursor::Hide
    )
}

/// Enters the alternate screen and pushes the keyboard protocol onto its stack, in that order: the terminal
/// keeps a separate flag stack per screen, and entering the alternate screen switches to it.
fn enter_alternate_screen(out: &mut impl Write) -> std::io::Result<()> {
    queue!(out, terminal::EnterAlternateScreen)?;
    write_keyboard_protocol_push(out)
}

/// Pushes the Kitty keyboard protocol's DISAMBIGUATE flag onto the current screen's flag stack. The stacks
/// are per screen: `?1049h` and `?1049l` switch between the main and alternate ones, so this is called after
/// entering the alternate screen (and again after coming back to it), never before it - a flag pushed on the
/// main screen is not in effect on the alternate screen, and Shift+Enter would arrive there as a plain Enter.
///
/// crossterm's push writes `ESC[>1u`; our fork makes it reach Windows too (the branch's own command refused
/// there). With it, the terminal reports a modified key, so Shift+Enter is a line break, not a send.
fn write_keyboard_protocol_push(out: &mut impl Write) -> std::io::Result<()> {
    queue!(
        out,
        event::PushKeyboardEnhancementFlags(
            event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        )
    )
}

/// Pops the flag `write_keyboard_protocol_push` pushed from the current screen's stack, before leaving the
/// alternate screen (the terminal drops that screen's stack on the way out, or swaps it away). On Windows
/// this is also the reset that clears an inherited protocol, so the flag cannot survive a program that died.
fn write_keyboard_protocol_pop(out: &mut impl Write) -> std::io::Result<()> {
    #[cfg(unix)]
    queue!(out, event::PopKeyboardEnhancementFlags)?;
    #[cfg(windows)]
    out.write_all(KEYBOARD_RESET)?;
    Ok(())
}

/// A diagnostic, off unless `HANDFREE_KEYLOG` names a file: what the terminal layer actually delivered (each key,
/// each paste, a submit, a message put back) so an input bug is read off a log instead of guessed at.
fn klog(line: &str) {
    let Ok(path) = std::env::var("HANDFREE_KEYLOG") else {
        return;
    };
    use std::io::Write;
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[{ms}] {line}");
    }
}

/// What a text looks like in the log: escaped, so a line break shows as a backslash-n, and cut short.
fn preview(text: &str) -> String {
    let cut: String = text.chars().take(80).collect();
    format!("{cut:?}")
}

/// Queues the way out of raw mode and the alternate screen. Split out so the order can be checked without exiting.
fn restore_terminal(out: &mut impl Write) -> std::io::Result<()> {
    // ?5522l first: never leave paste events enabled for the next program. Then the keyboard protocol, the mouse,
    // cursor::Show, LeaveAlternateScreen. They are written directly so this can be checked without a console; the
    // order is the part that matters.
    out.write_all(b"\x1b[?5522l\x1b[?2004l")?;
    write_keyboard_protocol_pop(out)?;
    program_status::write_clear(out)?;
    out.write_all(MOUSE_OFF)?;
    // Back to the main screen, then wipe it and its scrollback so the next prompt starts on a clean terminal.
    out.write_all(b"\x1b[?25h\x1b[?1049l\x1b[0m\x1b[2J\x1b[3J\x1b[H")?;
    out.flush()
}

/// The mouse modes the interface asks for: button press and release (`?1000`), button motion — a drag — (`?1002`),
/// and SGR coordinates (`?1006`). Deliberately **not** all-motion (`?1003`): nothing here reacts to a pointer that
/// moves with no button held, `MouseEventKind::Moved` is ignored, and a terminal that reports every movement floods
/// the loop with events that each cost a whole frame. `pi` — the harness this one is measured against — writes
/// these same three and says why: a multiplexer forwards all-motion reports slowly enough to be felt.
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";
/// The inverse, in the reverse order. It names every mode the old `event::EnableMouseCapture` could have left
/// behind, `?1003` and `?1015` included, so a session that started before this changed still ends clean.
const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

/// Windows: clear a keyboard protocol a previous program may have left behind. `CSI < 1 u` pops one Kitty level,
/// `CSI = 0 u` clears the flags, and `CSI > 4 ; 0 m` turns xterm's modifyOtherKeys off. Crossterm's Windows console
/// backend reads legacy key records, so a terminal left in either mode would hand it CSI-u text instead.
#[cfg(windows)]
const KEYBOARD_RESET: &[u8] = b"\x1b[<1u\x1b[=0u\x1b[>4;0m";

/// The normal way out; a panic hook skips its message when this has been set.
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A panic must not leave the terminal raw and on the alternate screen, and must not end a session that can go on.
/// The hook records the message and location, and then either tears the screen down (nothing is left to keep) or
/// leaves it alone (the interface is live: the frame that panicked is skipped and the session continues). Every
/// operation is ignored on failure: a panicking hook would lose the original panic.
pub(crate) fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if EXITING.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Recorded first: a caught panic is a notice on the next frame, and an uncaught one is printed below.
        let where_ = info
            .location()
            .map(|l| format!(" at {}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".to_string());
        *lock(&PANIC_TEXT) = Some(format!("{what}{where_}"));
        // The interface still owns the terminal: tearing it down here would leave a running session writing
        // into a terminal that is back in cooked mode. `draw_guarded` reports it instead.
        if TUI_LIVE.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut out = std::io::stdout();
        let _ = restore_terminal(&mut out);
        let _ = terminal::disable_raw_mode();
        crate::platform::restore_console();
        let _ = out.write_all(
            b"
",
        );
        if let Some(text) = info.payload().downcast_ref::<&str>() {
            let _ = writeln!(out, "panic: {text}");
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            let _ = writeln!(out, "panic: {text}");
        } else {
            let _ = out.write_all(
                b"panic: (no message)
",
            );
        }
        if let Some(location) = info.location() {
            let _ = writeln!(
                out,
                "at {}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            );
        }
        let _ = out.flush();
    }));
}

/// Ctrl-C twice: put the terminal back, then leave at once. A blocked turn thread must not be able to hold the
/// process, so this does not join it or run destructors.
fn quit_now() -> ! {
    EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
    tui_live(false);
    let mut out = std::io::stdout();
    let _ = restore_terminal(&mut out);
    let _ = terminal::disable_raw_mode();
    crate::platform::restore_console();
    std::process::exit(0)
}

pub use host::{Host, Interactive};

/// The shortcuts `?` lists, in the order it shows them.
pub const SHORTCUTS: [(&str, &str); 21] = [
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("ctrl+enter", "queue"),
    ("shift+enter", "new line"),
    ("ctrl+q", "manage queued messages"),
    ("↑ ↓", "move between lines"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "stop, then clear or rewind"),
    ("ctrl+o", "command output"),
    ("ctrl+v", "paste text, images or files"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
    ("ctrl+c", "stop the model; clear the input"),
];
pub const MENU_ROWS: usize = 8;
pub const BAR_MIN: usize = 8; // cells: a context bar shorter than this is a percentage instead
/// Most rows the input grows to; longer text scrolls inside it, following the cursor.
pub const MAX_INPUT_ROWS: usize = 12;
pub const SPIN: &str = "◜◠◝◞◡◟"; // a pen going round, for something being waited for
pub const PICKER_ROWS: usize = 10;
pub const PICKER_SHORT: usize = 6; // rows: a list this short is shown whole, wrapped if need be
pub const PICKER_LABEL: usize = 36; // cells: beside labels longer than this, details drift too far
pub const TAIL_LINES: usize = 5; // of a running command's output, while it runs
/// The thread's marks at the start of a log line: left out of what a drag copies.
pub const GUTTER: [&str; 4] = [" ├─ ", " ╰─ ", " │", " › "];

/// A footer laid out: what sits on the left, what sits on the right, the bar's width, and the label beside it.
type FooterParts = (Vec<(Style, String)>, Vec<(Style, String)>, usize, String);

// ---- styled text ---------------------------------------------------------------------------------------------- //

/// How a run of text is drawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    pub fn fg(colour: &str) -> Style {
        Style {
            fg: Some(colour.to_string()),
            ..Style::default()
        }
    }

    pub fn bold() -> Style {
        Style {
            bold: true,
            ..Style::default()
        }
    }

    /// The SGR sequence that turns this style on, at the terminal's colour depth.
    pub fn ansi(&self) -> String {
        self.ansi_with(style::color_depth())
    }

    /// The SGR sequence for an explicit colour depth: 24-bit RGB, 256-colour, 16-colour or no colour at all.
    /// Attributes (bold, italic, underline, reverse) stay on every depth except where the terminal cannot show
    /// colour; a palette colour is only quantised, never dropped from the layout.
    pub fn ansi_with(&self, depth: style::ColorDepth) -> String {
        let mut out = String::new();
        if self.bold {
            out.push_str("\x1b[1m");
        }
        if self.italic {
            out.push_str("\x1b[3m");
        }
        if self.underline {
            out.push_str("\x1b[4m");
        }
        if self.reverse {
            out.push_str("\x1b[7m");
        }
        if let Some(fg) = &self.fg
            && let Some(code) = style::colour_escape(fg, depth, false)
        {
            out.push_str(&code);
        }
        if let Some(bg) = &self.bg
            && let Some(code) = style::colour_escape(bg, depth, true)
        {
            out.push_str(&code);
        }
        out
    }
}

/// A row of styled text: prompt_toolkit's fragments, with the style as a value rather than a class name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub parts: Vec<(Style, String)>,
}

impl Line {
    pub fn new() -> Line {
        Line { parts: Vec::new() }
    }

    pub fn push(&mut self, ch: char, style: Style) {
        self.parts.push((style, ch.to_string()));
    }

    pub fn add(&mut self, text: &str, style: Style) {
        if !text.is_empty() {
            self.parts.push((style, text.to_string()));
        }
    }

    pub fn text(&self) -> String {
        self.parts.iter().map(|(_, t)| t.as_str()).collect()
    }

    pub fn width(&self) -> usize {
        self.parts.iter().map(|(_, t)| style::width(t)).sum()
    }

    /// The ANSI string these styled runs would print: used when a log row has to be split for a new width.
    pub fn ansi(&self) -> String {
        let mut out = String::new();
        for (st, text) in &self.parts {
            out.push_str(&st.ansi());
            out.push_str(text);
            out.push_str("\x1b[0m");
        }
        out
    }

    /// This row split into rows of at most `width` cells, with each run's style kept.
    ///
    /// A log line carries a left margin — the bar, the dot, the corner — and the rows that follow keep it as
    /// blank space: without that the wrapped text starts at column 0, on top of the bar, and a line that breaks
    /// before a full stop puts the full stop where the bar should be.
    pub fn wrap_cells(&self, width: usize) -> Vec<Line> {
        if width == 0 {
            return vec![self.clone()];
        }
        let (margin, body) = self.split_margin();
        let margin_cells: usize = margin.iter().map(|(_, text)| style::width(text)).sum();
        let room = width.saturating_sub(margin_cells).max(1);
        let mut rows: Vec<Vec<(Style, char)>> = Vec::new();
        let mut row: Vec<(Style, char)> = Vec::new();
        let mut used = 0;
        for (st, ch) in body {
            let w = style::char_width(ch);
            if used > 0 && used + w > room {
                // A closing mark may not begin a row in Chinese or Japanese: it goes down with the character
                // it closes, even though the row above then ends a cell or two short.
                if closes(ch) && row.len() > 1 {
                    let (pst, pch) = row.pop().expect("len > 1");
                    rows.push(std::mem::take(&mut row));
                    row.push((pst, pch));
                    used = style::char_width(pch);
                } else {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
            }
            row.push((st, ch));
            used += w;
        }
        if !row.is_empty() {
            rows.push(row);
        }
        let mut out: Vec<Line> = Vec::with_capacity(rows.len());
        for (n, chars) in rows.into_iter().enumerate() {
            let mut line = Line::new();
            if n == 0 {
                for (st, text) in &margin {
                    line.add(text, st.clone());
                }
            } else if margin_cells > 0 {
                line.add(&" ".repeat(margin_cells), Style::default());
            }
            for (st, ch) in chars {
                line.push(ch, st);
            }
            out.push(line);
        }
        out
    }

    /// The left margin of a log line — its bar or dot — and the text after it.
    fn split_margin(&self) -> (Margin, Body) {
        let mut margin: Vec<(Style, String)> = Vec::new();
        let mut body: Vec<(Style, char)> = Vec::new();
        let mut in_margin = true;
        for (st, text) in &self.parts {
            let mut run = String::new();
            for ch in text.chars() {
                if in_margin && margin_char(ch) {
                    run.push(ch);
                } else {
                    in_margin = false;
                    if !run.is_empty() {
                        margin.push((st.clone(), std::mem::take(&mut run)));
                    }
                    body.push((st.clone(), ch));
                }
            }
            if !run.is_empty() {
                margin.push((st.clone(), run));
            }
        }
        (margin, body)
    }

    /// The row with cells start..end shown reversed (a selection), or in `mark` (a match).
    pub fn highlight(&self, start: usize, end: usize, mark: &Style) -> Line {
        let mut out = Line::new();
        let mut col = 0;
        for (st, text) in &self.parts {
            for ch in text.chars() {
                let w = style::char_width(ch);
                let mut style = st.clone();
                if start <= col && col < end {
                    style.bold |= mark.bold;
                    style.underline |= mark.underline;
                    style.reverse |= mark.reverse;
                    if let Some(fg) = &mark.fg {
                        style.fg = Some(fg.clone());
                    }
                    if let Some(bg) = &mark.bg {
                        style.bg = Some(bg.clone());
                    }
                }
                out.push(ch, style);
                col += w;
            }
        }
        out
    }
}

/// The user's status line as one row: ANSI colours kept, control sequences removed, clipped to the width.
fn status_line_row(text: &str, width: usize) -> Line {
    let last = text.rsplit('\r').next().unwrap_or(text);
    let parsed = parse_ansi(last);
    let mut out = Line::new();
    let mut left = width;
    for (st, part) in parsed.parts {
        if left == 0 {
            break;
        }
        let shown = if style::width(&part) > left {
            style::cells(&part, 0, left)
        } else {
            part.clone()
        };
        left = left.saturating_sub(style::width(&shown));
        out.add(&shown, st);
    }
    out
}

/// What a log line's ANSI escapes say, as styled fragments; implemented by the `vte` state machine in `ansi`.
pub fn parse_ansi(line: &str) -> Line {
    ansi::parse_line(line)
}

/// Operating system commands and the other terminal controls carry no text; see `ansi::strip_sequences`.
fn strip_osc(text: &str) -> String {
    ansi::strip_sequences(text)
}

/// `text` in lines of at most `width` cells, broken at spaces where there are some: a command the person is
/// asked about has to be readable to its end, however narrow the window.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let mut word = word.to_string();
        while style::width(&word) > width {
            // a word longer than the line is cut where the line ends
            let room = width
                .saturating_sub(style::width(&line))
                .saturating_sub(if line.is_empty() { 0 } else { 1 });
            let head = if room > 0 {
                style::cells(&word, 0, room)
            } else {
                String::new()
            };
            if head.is_empty() && !line.is_empty() {
                // nothing of this word fits beside what is already on the line: start a new one with it
                lines.push(std::mem::take(&mut line));
                continue;
            }
            // a character wider than the whole line is all there is room for: it gets a row of its own
            let head = if head.is_empty() {
                word.chars().take(1).collect::<String>()
            } else {
                head
            };
            let mut joined = line.clone();
            if !line.is_empty() && !head.is_empty() {
                joined.push(' ');
            }
            joined.push_str(&head);
            lines.push(joined);
            line = String::new();
            word = word[head.len()..].to_string();
        }
        if !line.is_empty() && style::width(&line) + 1 + style::width(&word) > width {
            lines.push(std::mem::take(&mut line));
            line = word;
        } else if line.is_empty() {
            line = word;
        } else {
            line = format!("{line} {word}");
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

pub fn duration(seconds: f64) -> String {
    let s = seconds as i64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

// ---- the log above the input ---------------------------------------------------------------------------------- //

/// A place in the log: (line, cell in the line).
pub type Pos = (usize, usize);

/// Everything the session prints, for the full screen: the pane above the input shows the newest lines, or earlier
/// ones while scrolled back (wheel, PgUp/PgDn). Dragging over it selects text, copied when the button is released.
/// The scrollbar's thumb for a log of `total` rows shown `shown` rows at a time, scrolled back `offset` rows:
/// (first row of the thumb, how many rows it is). At least one row, never outside the pane; nothing when all fits.
pub fn thumb(total: usize, shown: usize, offset: usize) -> (usize, usize) {
    if shown == 0 || total <= shown {
        return (0, 0);
    }
    let len = (shown * shown / total).max(1);
    let most = total - shown;
    let at = (most.saturating_sub(offset.min(most)) * (shown - len) / most.max(1)).min(shown - len);
    (at, len)
}

/// The offset whose drawn thumb sits exactly at `at`. `thumb` floors, so the old inverse (also flooring) put the
/// thumb a row behind the pointer part of the way back, which read as the bar floating while it was dragged.
fn offset_for_thumb(total: usize, shown: usize, at: usize) -> usize {
    if shown == 0 || total <= shown {
        return 0;
    }
    let len = (shown * shown / total).max(1);
    let track = shown.saturating_sub(len);
    let most = total - shown;
    if track == 0 || most == 0 {
        return 0;
    }
    let at = at.min(track);
    // thumb(offset).0 = ((most - offset) * track) / most; rounding up here lands on `at`, not below it.
    most.saturating_sub((at * most).div_ceil(track))
}

/// The characters a log line's left margin is made of: the bar, the dot, the corner and their spaces.
fn margin_char(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '│' | '├' | '╰' | '─' | '●' | '›' | '✓' | '✗' | '▌' | '·' | '┆'
    )
}

/// A mark that may not begin a line in Chinese or Japanese: closing punctuation, closing brackets, and the
/// small kana and connectors that hang off the character before them.
fn closes(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '）'
            | '〕'
            | '〉'
            | '》'
            | '」'
            | '』'
            | '】'
            | '｝'
            | '”'
            | '’'
            | '…'
            | '·'
            | '—'
            | '～'
            | '％'
            | '‰'
            | '℃'
            | 'ー'
            | 'ぁ'
            | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'っ'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'ゎ'
            | 'ァ'
            | 'ィ'
            | 'ゥ'
            | 'ェ'
            | 'ォ'
            | 'ッ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ヮ'
    )
}

/// One logical source line rendered as rows at `width`. The raw source is kept when it fits, so widening can
/// restore it byte for byte; only a line wider than the pane is split, with each run's style carried over.
fn rendered_source(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let line = parse_ansi(text);
    if line.width() <= width {
        return vec![text.to_string()];
    }
    let rows = line.wrap_cells(width);
    if rows.is_empty() {
        vec![String::new()]
    } else {
        rows.into_iter().map(|row| row.ansi()).collect()
    }
}

pub struct ScreenLog {
    pub lines: Vec<String>,
    /// The logical source line each rendered row came from. `lines` is a wrapping of `sources`; this is how a
    /// resize, a mark or a selection finds the text again.
    row_source: Vec<usize>,
    /// The text as printed, before wrapping: one entry per logical line.
    pub sources: Vec<String>,
    /// Lines scrolled back from the newest.
    pub offset: usize,
    /// The most lines `count()` has held: the scrollbar is measured from this, so a line still being written
    /// cannot move the thumb.
    pub total: usize,
    pub page: usize,
    /// The log line at the pane's first row, as last drawn.
    pub top: usize,
    pub height: usize,
    /// Of the pane, as last drawn.
    pub width: usize,
    /// (where the drag started, where it is)
    pub sel: Option<(Pos, Pos)>,
    /// Ctrl-F: what is searched for, marked wherever it is shown.
    pub query: String,
    /// The match moved to last.
    pub found: Option<Pos>,
    /// Search marks as (rendered row, start cell, end cell, the match's starting position).
    search_marks: Vec<(usize, usize, usize, Pos)>,
    marks_dirty: bool,
    /// The logical source lines your messages start on (not rendered rows).
    pub marks: Vec<usize>,
    pressed: (Instant, Pos),
    copied: Option<String>,
    /// Something drew over the screen without going through the row cache (a picker, the editor):
    /// the next frame must paint every row, not just the ones whose bytes changed.
    pub(crate) repaint: bool,
}

impl ScreenLog {
    pub fn new() -> ScreenLog {
        ScreenLog {
            lines: vec![String::new()],
            row_source: vec![0],
            sources: vec![String::new()],
            offset: 0,
            total: 0,
            page: 10,
            top: 0,
            height: 0,
            width: 0,
            sel: None,
            query: String::new(),
            found: None,
            search_marks: Vec::new(),
            marks_dirty: false,
            marks: Vec::new(),
            pressed: (Instant::now(), (usize::MAX, usize::MAX)),
            copied: None,
            repaint: false,
        }
    }

    /// What a drag released, for the terminal to copy; taken once.
    pub fn take_copied(&mut self) -> Option<String> {
        self.copied.take()
    }

    /// Rebuild the rendered rows from `sources` at a new width, in both directions. The unwrapped text is
    /// authoritative, so widening restores a line that narrowing had split.
    pub fn rewrap(&mut self, width: usize) {
        let width = width.max(1);
        if width == self.width {
            return;
        }
        let old_sel = self
            .sel
            .map(|(a, b)| (self.logical_pos(a), self.logical_pos(b)));
        let old_found = self.found.map(|p| self.logical_pos(p));
        self.lines.clear();
        self.row_source.clear();
        if self.sources.is_empty() {
            self.sources.push(String::new());
        }
        for (source, text) in self.sources.iter().enumerate() {
            for row in rendered_source(text, width) {
                self.lines.push(row);
                self.row_source.push(source);
            }
        }
        self.width = width;
        self.total = self.total.max(self.count());
        self.sel = old_sel.and_then(|(a, b)| Some((self.rendered_pos(a)?, self.rendered_pos(b)?)));
        self.found = old_found.and_then(|p| self.rendered_pos(p));
        if !self.query.is_empty() {
            let query = self.query.clone();
            self.compute_marks(&query);
        }
    }

    pub fn write(&mut self, text: &str) {
        if self.sources.is_empty() {
            self.sources.push(String::new());
            self.lines.push(String::new());
            self.row_source.push(0);
        }
        let parts: Vec<&str> = text.split('\n').collect();
        let first_source = self.sources.len() - 1;
        if let Some(first) = parts.first() {
            self.sources[first_source].push_str(first);
        }
        for part in &parts[1..] {
            self.sources.push(part.to_string());
        }
        // The changed source is the last one, so its old rows are the suffix of the rendered rows.
        while self.row_source.last() == Some(&first_source) {
            self.lines.pop();
            self.row_source.pop();
        }
        for source in first_source..self.sources.len() {
            for row in rendered_source(&self.sources[source], self.width) {
                self.lines.push(row);
                self.row_source.push(source);
            }
        }
        if self.offset > 0 {
            // reading earlier output: keep it where it is
            self.offset += parts.len() - 1;
        }
        self.total = self.total.max(self.count());
        if !self.query.is_empty() {
            self.marks_dirty = true;
        }
    }

    /// The logical line the next print starts on.
    pub fn mark(&self) -> usize {
        self.sources.len() - 1
    }

    /// The first rendered row of a logical source line.
    fn row_start(&self, source: usize) -> Option<usize> {
        self.row_source.iter().position(|s| *s == source)
    }

    /// A rendered (row, cell) position as (logical line, cell): what survives a re-wrap.
    fn logical_pos(&self, (row, col): Pos) -> (usize, usize) {
        let source = self
            .row_source
            .get(row)
            .copied()
            .unwrap_or(self.sources.len().saturating_sub(1));
        let mut start = 0;
        for previous in 0..row.min(self.lines.len()) {
            if self.row_source.get(previous) == Some(&source) {
                start += parse_ansi(&self.lines[previous]).width();
            }
        }
        (source, start + col)
    }

    /// The rendered (row, cell) position of a (logical line, cell) after a re-wrap.
    fn rendered_pos(&self, (source, cell): (usize, usize)) -> Option<Pos> {
        let mut row = self.row_start(source)?;
        let mut left = cell;
        loop {
            let width = parse_ansi(&self.lines[row]).width();
            let ends = row + 1 >= self.lines.len() || self.row_source[row + 1] != source;
            if left <= width || ends {
                return Some((row, left.min(width)));
            }
            left -= width;
            row += 1;
        }
    }

    pub fn scroll(&mut self, lines: isize) {
        self.offset = (self.offset as isize + lines).max(0) as usize;
    }

    /// The lines there are to show: a last line still empty is where the next print goes, not a line.
    fn count(&self) -> usize {
        if self.lines.last().is_some_and(|l| l.is_empty()) {
            self.lines.len() - 1
        } else {
            self.lines.len()
        }
    }

    /// How much the last line holds, so a writer still appending to it is noticed before it is finished.
    pub fn last_len(&self) -> usize {
        self.lines.last().map_or(0, |l| l.len())
    }

    pub fn plain(&self, n: usize) -> String {
        self.lines
            .get(n)
            .map(|line| parse_ansi(line).text())
            .unwrap_or_default()
    }

    /// Scroll so that log line `line` is on the pane's row `row` (as far as the log goes).
    pub fn show_line(&mut self, line: usize, row: usize) {
        let height = if self.height > 0 { self.height } else { 20 };
        self.offset = (self.count() as isize - (line as isize - row as isize) - height as isize)
            .max(0) as usize;
    }

    pub fn bottom(&mut self) {
        self.offset = 0;
    }

    pub fn end_search(&mut self) {
        self.query.clear();
        self.found = None;
        self.search_marks.clear();
        self.marks_dirty = false;
    }

    fn ordered(&self) -> Option<(Pos, Pos)> {
        let sel = self.sel?;
        if sel.0 == sel.1 {
            return None;
        }
        Some((sel.0.min(sel.1), sel.0.max(sel.1)))
    }

    /// The pane's lines, as drawn for a pane `height` rows tall, with the search and the selection marked.
    pub fn view(&mut self, height: usize, p: &Palette) -> Vec<Line> {
        let count = self.count();
        self.page = height.saturating_sub(2).max(1);
        self.height = height;
        self.offset = self.offset.min(count.saturating_sub(height));
        let end = count - self.offset;
        self.top = end.saturating_sub(height);
        let top = self.top;
        let sel = self.ordered();
        let query = self.query.to_lowercase();
        let found = self.found;
        if self.marks_dirty && !self.query.is_empty() {
            let query = self.query.clone();
            self.compute_marks(&query);
        }
        let mut out = Vec::with_capacity(end.saturating_sub(top));
        for (offset, line) in self.lines[top..end].iter().enumerate() {
            let n = top + offset;
            // Borrow the line: a clone here copied every visible row on every frame, scrolls included.
            let mut frags = parse_ansi(line);
            if !query.is_empty() {
                let row_hits: Vec<(usize, usize, Pos)> = self
                    .search_marks
                    .iter()
                    .filter(|(r, _, _, _)| *r == n)
                    .map(|(_, start, end, origin)| (*start, end.saturating_sub(*start), *origin))
                    .collect();
                for (col, width, origin) in row_hits {
                    let current = found == Some(origin);
                    let mark = if current {
                        Style {
                            fg: Some(p.band.to_string()),
                            bg: Some(p.accent.to_string()),
                            bold: true,
                            ..Style::default()
                        }
                    } else {
                        Style {
                            fg: Some(p.warn.to_string()),
                            bg: Some(p.band.to_string()),
                            underline: true,
                            ..Style::default()
                        }
                    };
                    frags = frags.highlight(col, col + width, &mark);
                }
            }
            if let Some(sel) = sel
                && sel.0.0 <= n
                && n <= sel.1.0
            {
                let from = if n == sel.0.0 { sel.0.1 } else { 0 };
                let to = if n == sel.1.0 { sel.1.1 } else { usize::MAX };
                frags = frags.highlight(
                    from,
                    to,
                    &Style {
                        reverse: true,
                        ..Style::default()
                    },
                );
            }
            out.push(frags);
        }
        if self.offset > 0
            && let Some(last) = out.last_mut()
        {
            let mut line = Line::new();
            line.add(
                &format!(
                    "  \u{2193} {} newer lines \u{b7} scroll down, PgDn or End",
                    self.offset
                ),
                Style::fg(p.dim),
            );
            *last = line;
        }
        out
    }

    /// Every occurrence of `query` in the log as starting positions, with the per-row highlight marks filled in.
    /// Rows belonging to one logical source line are searched together, so a phrase split by a soft wrap is found;
    /// the repeated margin on wrapped continuation rows is not part of the searched text.
    fn compute_marks(&mut self, query: &str) -> Vec<Pos> {
        let q = query.to_lowercase();
        self.search_marks.clear();
        self.marks_dirty = false;
        if q.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<Pos> = Vec::new();
        let mut marks: Vec<(usize, usize, usize, Pos)> = Vec::new();
        let count = self.count();
        let mut row = 0usize;
        while row < count {
            let source = self.row_source.get(row).copied().unwrap_or(row);
            let first_row = row;
            while row < count && self.row_source.get(row).copied().unwrap_or(row) == source {
                row += 1;
            }
            let last_row = row;
            let margin = if last_row - first_row > 1 {
                let src = self.sources.get(source).cloned().unwrap_or_default();
                let line = parse_ansi(&src);
                let (m, _) = line.split_margin();
                m.iter().map(|(_, text)| style::width(text)).sum()
            } else {
                0
            };
            let mut text = String::new();
            let mut map: Vec<(usize, usize)> = Vec::new();
            for r in first_row..last_row {
                let plain = self.plain(r);
                let mut col = 0usize;
                for ch in plain.chars() {
                    let w = style::char_width(ch);
                    if r > first_row && col < margin {
                        col += w;
                        continue;
                    }
                    map.push((r, col));
                    text.push(ch);
                    col += w;
                }
            }
            let lower = text.to_lowercase();
            let mut at = lower.find(&q);
            while let Some(start) = at {
                let end = start + q.len();
                let ci_start = lower[..start].chars().count();
                let ci_end = lower[..end].chars().count();
                if ci_start < map.len() {
                    let (sr, sc) = map[ci_start];
                    let (er, ec) = if ci_end < map.len() {
                        map[ci_end]
                    } else if let Some(&(lr, lc)) = map.last() {
                        let w = text.chars().last().map_or(0, style::char_width);
                        (lr, lc + w)
                    } else {
                        (sr, sc)
                    };
                    let start_pos = (sr, sc);
                    hits.push(start_pos);
                    for r in sr..=er {
                        let from = if r == sr {
                            sc
                        } else if r == first_row {
                            0
                        } else {
                            margin
                        };
                        let to = if r == er {
                            ec
                        } else {
                            style::width(&self.plain(r))
                        };
                        if to > from {
                            marks.push((r, from, to, start_pos));
                        }
                    }
                }
                at = lower[end..].find(&q).map(|i| i + end);
            }
        }
        marks.sort_unstable_by_key(|m| (m.0, m.1));
        self.search_marks = marks;
        hits
    }

    /// Mark `query` everywhere and scroll to a match: the one moved to last while it still matches (as more is
    /// typed), else the nearest above it (`step` -1) or below it (+1). From the newest output at first; at either
    /// end it goes round. Returns (which match, how many).
    pub fn search(&mut self, query: &str, step: i32) -> (usize, usize) {
        self.query = query.to_string();
        let positions = self.compute_marks(query);
        if positions.is_empty() {
            self.found = None;
            return (0, 0);
        }
        let here = self.found.unwrap_or((self.count(), 0));
        let pick = if step == 0 && positions.contains(&here) {
            positions.iter().position(|h| *h == here).unwrap_or(0)
        } else if step <= 0 {
            positions
                .iter()
                .rposition(|h| *h < here)
                .unwrap_or(positions.len() - 1)
        } else {
            positions.iter().position(|h| *h > here).unwrap_or(0)
        };
        self.found = Some(positions[pick]);
        let height = if self.height > 0 { self.height } else { 20 };
        self.show_line(positions[pick].0, (height / 2).saturating_sub(1));
        (pick + 1, positions.len())
    }

    /// Scroll to the start of your message before (`step` -1) or after (+1) the one at the top of the pane; past
    /// the last one, to the newest output. False when there is none that way.
    pub fn scroll_to_mark(&mut self, step: i32) -> bool {
        let mut marks: Vec<usize> = self
            .marks
            .iter()
            .filter_map(|source| self.row_start(*source))
            .collect();
        marks.sort_unstable();
        let top = self.top;
        let ahead: Vec<usize> = if step < 0 {
            marks.iter().copied().filter(|m| *m < top).collect()
        } else {
            marks.iter().copied().filter(|m| *m > top).collect()
        };
        if ahead.is_empty() {
            if step > 0 && self.offset > 0 {
                self.bottom();
                return true;
            }
            return false;
        }
        self.show_line(
            if step < 0 {
                ahead[ahead.len() - 1]
            } else {
                ahead[0]
            },
            0,
        );
        true
    }

    pub fn press(&mut self, row: usize, col: usize) {
        let at = (self.top + row, col);
        if at.0 >= self.count() {
            // A row the log does not reach — cleared space above the input on a short log: nothing to select.
            self.sel = None;
            return;
        }
        let last = self.pressed;
        self.pressed = (Instant::now(), at);
        self.sel = Some((at, at));
        if last.1 == at
            && at.0 < self.lines.len()
            && self.pressed.0.duration_since(last.0) < Duration::from_millis(400)
        {
            let text = self.plain(at.0); // a double click: the word under it
            let mut start = 0;
            let mut word = String::new();
            for (i, ch) in text.char_indices() {
                if is_word_char(ch) {
                    word.push(ch);
                } else {
                    if let Some(sel) = word_span(&text, start, &word, at.0, col) {
                        self.sel = Some(sel);
                        return;
                    }
                    word.clear();
                    start = i + ch.len_utf8();
                }
            }
            if let Some(sel) = word_span(&text, start, &word, at.0, col) {
                self.sel = Some(sel);
            }
        }
    }

    pub fn drag(&mut self, row: usize, col: usize) {
        let Some(sel) = self.sel else { return };
        if row == 0 && self.top > 0 {
            // at an edge, the log scrolls under the drag
            self.offset += 1;
        } else if self.height > 0 && row + 1 >= self.height && self.offset > 0 {
            self.offset -= 1;
        }
        let row = if self.height > 0 {
            row.min(self.height - 1)
        } else {
            row
        };
        self.sel = Some((sel.0, (self.top + row, col)));
    }

    pub fn release(&mut self) {
        let text = self.selected();
        if !text.is_empty() {
            self.copied = Some(text);
        } else {
            self.sel = None;
        }
    }

    pub fn selected(&self) -> String {
        let Some(sel) = self.ordered() else {
            return String::new();
        };
        // A soft wrap is one source line drawn on two rows: copying it must give the text as it was written,
        // not one line per row of the pane (upstream's "copy a mouse selection as the text was written").
        let mut drawn: Vec<(String, usize)> = Vec::new();
        for n in sel.0.0..=sel.1.0.min(self.lines.len().saturating_sub(1)) {
            let text = self.plain(n);
            let gutter = GUTTER
                .iter()
                .find(|g| text.starts_with(*g))
                .map_or(0, |g| style::width(g));
            let start = (if n == sel.0.0 { sel.0.1 } else { 0 }).max(gutter);
            let end = if n == sel.1.0 { sel.1.1 } else { usize::MAX };
            let source = self.row_source.get(n).copied().unwrap_or(n);
            drawn.push((style::cells(&text, start, end).to_string(), source));
        }
        let mut out: Vec<String> = Vec::new();
        for (i, (piece, source)) in drawn.iter().enumerate() {
            // Only the last row of a source line loses its trailing space; inside one it may be the word break.
            let continues = drawn.get(i + 1).is_some_and(|(_, next)| next == source);
            let piece = if continues {
                piece.clone()
            } else {
                piece.trim_end().to_string()
            };
            let joined = drawn
                .get(i.wrapping_sub(1))
                .is_some_and(|(_, before)| i > 0 && before == source);
            match out.last_mut() {
                Some(line) if joined => line.push_str(&piece),
                _ => out.push(piece),
            }
        }
        if out.len() > 1 {
            // textwrap.dedent: the common leading whitespace goes
            let indent = out
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.len() - l.trim_start().len())
                .min()
                .unwrap_or(0);
            out.iter()
                .map(|l| l.get(indent..).unwrap_or(l).to_string())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            out.join("\n")
        }
    }
}

/// The word starting at byte `start` of `text`, when `col` is inside it: (from, to) in cells.
fn word_span(text: &str, start: usize, word: &str, line: usize, col: usize) -> Option<(Pos, Pos)> {
    let from = style::width(&text[..start]);
    let to = from + style::width(word);
    (!word.is_empty() && from <= col && col < to).then_some(((line, from), (line, to)))
}

/// `[\w./~:@%+=-]+`: what a double click selects.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '/' | '~' | ':' | '@' | '%' | '+' | '=' | '-')
}

/// Whether this session runs over SSH: the clipboard there is the remote host's, not the one the person copied
/// from, and only the terminal's own paste reaches this process with the right text.
fn ssh_session() -> bool {
    ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
}

// ---- pastes the console types as keys ------------------------------------------------------------------------- //

/// How fast consecutive characters must arrive to be one machine burst: nobody presses two keys 20 ms apart.
const PASTE_BURST_GAP: Duration = Duration::from_millis(20);
/// How long a burst is quiet before it is finished: the console hands one paste over in several batches.
const PASTE_SETTLE: Duration = Duration::from_millis(400);
/// A paste long enough to hide behind a placeholder: the same measure the session folds by, so a burst is
/// folded into the box as soon as it is certainly going to be folded.
const PASTE_FOLD_LINES: usize = 12;
const PASTE_FOLD_CHARS: usize = 1200;
/// The most one paste may carry. Past this the console is typing something no message could send, and holding
/// it would only cost memory.
const PASTE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// How long after a paste ended an Enter is still taken as its trailing newline: only the batch that follows
/// the last character of a paste can carry it, and a person who pastes and then presses Enter wants to send.
const PASTE_ENTER_CARRY: Duration = Duration::from_millis(80);
/// How soon after a run's last character its newline can arrive and still be the paste's own. A console hands a
/// pasted line break over with the line; a person's Enter comes after a pause, however fast they type — this is
/// what tells a typed block apart from the word an input method just committed.
const PASTE_LINE_GAP: Duration = Duration::from_millis(40);

/// A run of characters that arrived faster than a person types.
///
/// The Windows console hands a paste to the program as key events, one character each, with a line break
/// arriving as Enter and the carriage return before it as Ctrl-J. Read as keys, every line of a paste would
/// send the message, and a terminal's worth of output would arrive as a hundred messages. So a burst is
/// collected as one paste: its characters are put behind a placeholder, no Enter inside it sends, and the text
/// reaches the model whole when the message does.
struct PasteRun {
    /// Everything the run has typed, whether or not the input still holds it verbatim.
    text: String,
    /// Bytes of `text` the input holds verbatim, before the run is folded.
    inserted: usize,
    /// Where in the input that verbatim text began. The cursor is not a substitute: the person can move it
    /// while a paste is still arriving, and then the run's text is no longer in front of it.
    start: Option<usize>,
    /// What the run actually put into the input, as the input holds it (tabs widened, control bytes dropped).
    /// A paste is only taken out when the input still holds exactly this.
    shown: String,
    last_at: Instant,
    /// Two characters arrived within `PASTE_BURST_GAP`: nobody types this fast.
    burst: bool,
    /// Whether *this* character came on the heels of the last one. `burst` stays true for the rest of a run, so it
    /// cannot tell "still arriving" from "the person has started typing again"; this can.
    tight: bool,
    /// When the run began, for the rate at which its characters arrive.
    started: Instant,
    /// The placeholder the run was folded into, once it was long enough.
    fold: Option<usize>,
    /// The run reached the size no message could carry: the rest is dropped, and said once.
    full: bool,
}

impl PasteRun {
    fn new() -> PasteRun {
        PasteRun {
            text: String::new(),
            inserted: 0,
            start: None,
            shown: String::new(),
            last_at: Instant::now(),
            burst: false,
            tight: false,
            started: Instant::now(),
            fold: None,
            full: false,
        }
    }

    fn active(&self) -> bool {
        !self.text.is_empty()
    }

    fn push_char(&mut self, c: char, now: Instant) {
        if self.text.is_empty() {
            // A new run: its clock starts with this character, not when the input area was built, and one
            // character alone is never a burst (there is nothing to compare it with).
            self.started = now;
            self.last_at = now;
            self.text.push(c);
            return;
        }
        self.tight = now.duration_since(self.last_at) <= PASTE_BURST_GAP;
        if self.tight {
            self.burst = true;
        }
        self.text.push(c);
        self.last_at = now;
    }

    fn feed(&mut self, text: &str, now: Instant) {
        if self.text.is_empty() {
            self.started = now;
            self.last_at = now;
            self.text.push_str(text);
            return;
        }
        self.tight = now.duration_since(self.last_at) <= PASTE_BURST_GAP;
        if self.tight {
            self.burst = true;
        }
        self.text.push_str(text);
        self.last_at = now;
    }

    /// Whether it is already certainly a paste the session will fold: the same measure it folds by (a trailing
    /// newline starts no line of its own), so folding early and folding at the end agree.
    fn is_paste(&self) -> bool {
        self.burst && self.is_block()
    }

    /// Whether the run has grown past what the input shows as text: more than twelve lines or twelve hundred
    /// characters, however the characters arrived. Size alone says a block is a block, whatever its speed.
    fn is_block(&self) -> bool {
        self.text.chars().count() > PASTE_FOLD_CHARS || paste_lines(&self.text) > PASTE_FOLD_LINES
    }

    fn clear(&mut self) {
        let last = self.last_at;
        *self = PasteRun {
            text: String::new(),
            inserted: 0,
            start: None,
            shown: String::new(),
            last_at: last,
            burst: false,
            tight: false,
            started: Instant::now(),
            fold: None,
            full: false,
        };
    }
}

/// Lines in pasted text as an editor counts them: a newline at the end starts no line of its own.
fn paste_lines(text: &str) -> usize {
    // A console hands a pasted line break over as a carriage return as often as a line feed, and Windows hands a
    // paste over with CR: counted here as one break, so a block pasted with CR newlines still folds by its lines.
    // (CR LF is one break, not two.) A break at the very end starts no line of its own.
    let mut lines = 1;
    let mut after_cr = false;
    for c in text.trim_end_matches(['\r', '\n']).chars() {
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

/// The slot number of a `[Pasted text #N +L lines]` token.
fn paste_slot(token: &str) -> Option<usize> {
    let rest = token.trim_start().strip_prefix("[Pasted text #")?;
    rest.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}
// ---- the input buffer ----------------------------------------------------------------------------------------- //

/// What pasted text and images stand for in the input until it is sent: removed whole, never in part.
fn placeholders(text: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'[' {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        if let Some(len) = pasted_placeholder(rest)
            .or_else(|| image_placeholder(rest))
            .or_else(|| file_placeholder(rest))
        {
            found.push((i, i + len));
            i += len;
        } else {
            i += 1;
        }
    }
    found
}

/// `[Pasted text #N +M lines]`
fn pasted_placeholder(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("[Pasted text #")?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &rest[digits..];
    // `+N lines` for a block, `N characters` for one long line.
    let (rest, unit) = match rest.strip_prefix(" +") {
        Some(rest) => (rest, " lines]"),
        None => (rest.strip_prefix(' ')?, " characters]"),
    };
    let count = rest.chars().take_while(char::is_ascii_digit).count();
    if count == 0 {
        return None;
    }
    let rest = rest[count..].strip_prefix(unit)?;
    Some(text.len() - rest.len())
}

/// `[File #N name]`
fn file_placeholder(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("[File #")?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = rest[digits..].strip_prefix(' ')?;
    let close = rest.find(']')?;
    Some(text.len() - rest.len() + close + 1)
}

/// `[Image #N]`
fn image_placeholder(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("[Image #")?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = rest[digits..].strip_prefix(']')?;
    Some(text.len() - rest.len())
}

/// Watches characters inserted one by one for a terminal clipboard packet (`]5522;…`). The packet's opening is
/// buffered until it matches or cannot; once it does, the rest is dropped to BEL, ESC\, a line break, or 8192
/// characters. This is separate from `on_paste` because some consoles type the packet as key presses.
struct PacketWatch {
    /// `]`/`】` and the digits seen so far, still unseen in the input.
    candidate: String,
    /// Characters dropped since the opening matched; the bound keeps a stray `]12;` from eating a session.
    swallow: Option<usize>,
    /// An ESC ended the packet; a following `\` (the rest of ST) is dropped too.
    after_esc: bool,
}

enum PacketFeed {
    /// A packet that ended here: its text goes into the input whole.
    Insert(String),
    /// One ordinary character, which a paste of kilobytes repeats a hundred thousand times: no allocation.
    Char(char),
    Ignored,
    Nothing,
}

impl PacketWatch {
    fn new() -> PacketWatch {
        PacketWatch {
            candidate: String::new(),
            swallow: None,
            after_esc: false,
        }
    }

    fn active(&self) -> bool {
        self.swallow.is_some()
    }

    fn candidate_pending(&self) -> bool {
        !self.candidate.is_empty()
    }

    fn abort(&mut self, at_escape: bool) {
        self.candidate.clear();
        self.swallow = None;
        self.after_esc = at_escape;
    }

    /// Backspace in a candidate removes its last character; in a packet it ends the swallow. True when consumed.
    fn backspace(&mut self) -> bool {
        if self.swallow.is_some() {
            self.abort(false);
            true
        } else {
            self.candidate.pop().is_some()
        }
    }

    /// Put a half-typed `]` or `】` back into the input, for a key that is not a character.
    fn flush(&mut self, buffer: &mut InputBuffer) {
        if !self.candidate.is_empty() {
            let text = std::mem::take(&mut self.candidate);
            buffer.insert(&text);
        }
    }

    fn feed(&mut self, c: char) -> PacketFeed {
        if self.after_esc {
            self.after_esc = false;
            if c == '\\' {
                return PacketFeed::Nothing;
            }
        }
        if let Some(seen) = self.swallow {
            if c == '\u{7}' || c == '\n' || c == '\r' {
                self.swallow = None;
                return PacketFeed::Nothing;
            }
            if c == '\u{1b}' {
                self.swallow = None;
                self.after_esc = true;
                return PacketFeed::Nothing;
            }
            let seen = seen + 1;
            self.swallow = (seen <= 8192).then_some(seen);
            return PacketFeed::Nothing;
        }
        if !self.candidate.is_empty() {
            let digits = self
                .candidate
                .chars()
                .skip(1)
                .filter(|c| c.is_ascii_digit())
                .count();
            if c.is_ascii_digit() && self.candidate.chars().count() < 64 {
                self.candidate.push(c);
                return PacketFeed::Nothing;
            }
            if digits >= 2 && (c == ';' || c == '；') {
                self.candidate.clear();
                self.swallow = Some(0);
                return PacketFeed::Ignored;
            }
            let mut out = std::mem::take(&mut self.candidate);
            if c == ']' || c == '】' {
                self.candidate.push(c);
            } else {
                out.push(c);
            }
            return PacketFeed::Insert(out);
        }
        if c == ']' || c == '】' {
            self.candidate.push(c);
            PacketFeed::Nothing
        } else {
            PacketFeed::Char(c)
        }
    }
}

/// The text being typed, with a cursor: prompt_toolkit's Buffer, as far as this screen uses it. Collapsed pastes
/// and images are single editable units, and history is walked newest first.
pub struct InputBuffer {
    pub text: String,
    /// A byte offset into `text`.
    pub cursor: usize,
    /// Newest first.
    history: Vec<String>,
    /// Where in `history` the up/down keys are; `None` is the text as typed.
    at: Option<usize>,
    /// The text as typed, before the first walk into the history.
    typed: String,
    /// The display column Up/Down are moving along, kept while passing through shorter lines.
    goal: Option<usize>,
}

impl InputBuffer {
    pub fn new() -> InputBuffer {
        InputBuffer {
            text: String::new(),
            cursor: 0,
            history: Vec::new(),
            at: None,
            typed: String::new(),
            goal: None,
        }
    }

    pub fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
    }

    pub fn strings(&self) -> &[String] {
        &self.history
    }

    pub fn append_history(&mut self, text: &str) {
        self.history.insert(0, text.to_string());
    }

    pub fn reset(&mut self, prefill: &str) {
        self.text = sanitize(prefill);
        self.cursor = self.text.len();
        self.at = None;
        self.typed.clear();
        self.goal = None;
    }

    /// Known complete input (history, an editor or a returned message): not a partial token edit.
    pub fn restore(&mut self, text: &str, cursor: usize) {
        self.text = sanitize(text);
        let mut at = cursor.min(self.text.len());
        while at > 0 && !self.text.is_char_boundary(at) {
            at -= 1;
        }
        self.cursor = at;
        self.goal = None;
    }

    /// The span an edit from `start` to `end` touches, grown to whole placeholders.
    fn span(&self, start: usize, end: usize) -> (usize, usize) {
        let (mut start, mut end) = (start, end);
        for (from, to) in placeholders(&self.text) {
            if start == end && from < start && start < to {
                return (to, to);
            }
            if start < to && end > from {
                start = start.min(from);
                end = end.max(to);
            }
        }
        (start, end)
    }

    /// One character, as typing sends them: the same rules as `insert`, without building a string.
    pub fn insert_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        let text = c.encode_utf8(&mut buf);
        let text = match c {
            '\t' => "    ",
            '\n' => text,
            n if (n as u32) < 0x20 || n == '\u{7f}' => return,
            _ => text,
        };
        self.insert(text);
    }

    pub fn insert(&mut self, data: &str) {
        let data = sanitize(data);
        let (at, _) = self.span(self.cursor, self.cursor);
        self.cursor = at;
        self.text.insert_str(at, &data);
        self.cursor = at + data.len();
        self.at = None;
        self.goal = None;
    }

    /// The character before the cursor, as a char with its byte length; `None` at the start.
    fn before(&self) -> Option<(usize, char)> {
        self.text[..self.cursor]
            .chars()
            .next_back()
            .map(|c| (c.len_utf8(), c))
    }

    /// The character after the cursor, as a char with its byte length; `None` at the end.
    fn after(&self) -> Option<(usize, char)> {
        self.text[self.cursor..]
            .chars()
            .next()
            .map(|c| (c.len_utf8(), c))
    }

    /// Delete `count` characters before the cursor, taking a placeholder it touches out whole. What was deleted.
    pub fn delete_before(&mut self, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let mut start = self.cursor;
        for _ in 0..count {
            match self.before() {
                Some((len, _)) => start -= len,
                None => break,
            }
        }
        let (start, end) = self.span(start, self.cursor);
        let deleted = self.text[start..end].to_string();
        self.text.replace_range(start..end, "");
        self.cursor = start;
        self.at = None;
        self.goal = None;
        deleted
    }

    /// Delete `count` characters after the cursor, taking a placeholder it touches out whole. What was deleted.
    pub fn delete(&mut self, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let mut end = self.cursor;
        for _ in 0..count {
            match self.after() {
                Some((len, _)) => end += len,
                None => break,
            }
        }
        let (start, end) = self.span(self.cursor, end);
        let deleted = self.text[start..end].to_string();
        self.text.replace_range(start..end, "");
        self.cursor = start;
        self.at = None;
        self.goal = None;
        deleted
    }

    /// The span Backspace (`before` the cursor) or Delete would cut when it touches a placeholder.
    pub fn placeholder_cut(&self, before: bool) -> Option<(usize, usize)> {
        placeholders(&self.text).into_iter().find(|(from, to)| {
            if before {
                *from < self.cursor && self.cursor <= *to
            } else {
                *from <= self.cursor && self.cursor < *to
            }
        })
    }

    pub fn left(&mut self) {
        if let Some((len, _)) = self.before() {
            self.cursor -= len;
        }
        self.goal = None;
    }

    pub fn right(&mut self) {
        if let Some((len, _)) = self.after() {
            self.cursor += len;
        }
        self.goal = None;
    }

    /// To the start of the line (Home).
    pub fn line_start(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        self.goal = None;
    }

    /// To the end of the line (End).
    pub fn line_end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i);
        self.goal = None;
    }

    pub fn word_left(&mut self) {
        let head = &self.text[..self.cursor];
        let trimmed = head.trim_end();
        self.cursor = trimmed
            .rfind(|c: char| c.is_whitespace())
            .map_or(0, |i| i + 1);
        self.goal = None;
    }

    pub fn word_right(&mut self) {
        let tail = &self.text[self.cursor..];
        let skip = tail.len() - tail.trim_start().len();
        let rest = &tail[skip..];
        let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor += skip + word;
        self.goal = None;
    }

    /// ↑: the row above on the screen, soft wraps included, at the same display column. False at the first row,
    /// where the caller walks the history (as prompt_toolkit's auto_up does).
    pub fn up(&mut self, width: usize) -> bool {
        self.vertical(-1, width)
    }

    /// ↓: the row below on the screen, soft wraps included, at the same display column. False at the last row,
    /// where the caller walks the history (auto_down).
    pub fn down(&mut self, width: usize) -> bool {
        self.vertical(1, width)
    }

    fn vertical(&mut self, step: isize, width: usize) -> bool {
        let (rows, row, col) = wrap_input(&self.text, width, self.cursor);
        let goal = self.goal.unwrap_or(col);
        let target = row as isize + step;
        if target < 0 || target as usize >= rows.len() {
            return false;
        }
        let (start, end) = rows[target as usize];
        // The first two cells of every row are the prompt; the goal is measured on the screen.
        let line = &self.text[start..end];
        self.cursor = start + style::offset_at(line, goal.saturating_sub(2));
        self.goal = Some(goal);
        true
    }

    pub fn history_up(&mut self) {
        self.history_step(1, &keep_all);
        self.goal = None;
    }

    pub fn history_down(&mut self) {
        self.history_step(-1, &keep_all);
        self.goal = None;
    }

    /// The wheel's history: what the person wrote, never the `/command` between them.
    ///
    /// A wheel notch is a glance back, and a command name is not what a glance is looking for — the wheel used to
    /// stop on `/model`, `/help` and the rest, which is what made scrolling the input look broken.
    pub fn history_wheel(&mut self, older: isize) {
        self.history_step(older, &keep_message);
        self.goal = None;
    }

    fn history_step(&mut self, older: isize, keep: &dyn Fn(&str) -> bool) {
        if self.history.is_empty() {
            return;
        }
        if self.at.is_none() {
            self.typed = self.text.clone();
        }
        let last = self.history.len() as isize - 1;
        let step = older.signum();
        let mut at = match self.at {
            None if step > 0 => -1,
            None => return,
            Some(at) => at as isize,
        };
        // One kept entry at a time; -1 is the draft being written, which a walk down always comes back to.
        loop {
            at += step;
            if at < -1 || at > last {
                return; // at the end of what this walk may show: the input stays as it is
            }
            if at == -1 || keep(&self.history[at as usize]) {
                break;
            }
        }
        self.at = if at < 0 { None } else { Some(at as usize) };
        let text = match self.at {
            Some(i) => self.history[i].clone(),
            None => self.typed.clone(),
        };
        self.text = sanitize(&text);
        self.cursor = self.text.len();
        self.goal = None;
    }
}

/// The byte where the character holding `at` begins: slicing at a byte inside a character would panic.
fn char_start(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Every entry of the history: the walk ↑ and ↓ make.
fn keep_all(_: &str) -> bool {
    true
}

/// The entries the wheel walks: what the person wrote, never a `/command` or a blank line.
fn keep_message(entry: &str) -> bool {
    let trimmed = entry.trim_start();
    !trimmed.is_empty() && !trimmed.starts_with('/')
}

/// Typed and pasted text as the editor keeps it: a tab becomes four spaces and other control characters are
/// dropped, so the drawn width and the cursor column agree with what the terminal does with them.
fn sanitize(data: &str) -> String {
    let mut out = String::with_capacity(data.len());
    for ch in data.chars() {
        match ch as u32 {
            10 => out.push(char::from(10)),
            9 => out.push_str("    "),
            n if n < 0x20 || n == 0x7f => {}
            _ => out.push(ch),
        }
    }
    out
}

// ---- the input area ------------------------------------------------------------------------------------------- //

/// What `read()` returns when it is not a message: Ctrl-R (search what was sent), Alt-P (the model picker), or
/// Ctrl-D (quit).
pub enum Read {
    Text(String),
    History,
    Model,
    Rewind,
    Queue,
    Quit,
}

/// One row of the `/` or `@` menu: (text to insert, label, description).
pub type MenuRow = (String, String, String);

/// `/` completion: commands whose name starts with what was typed, then the rest that contain it, each name once.
fn slash_menu(commands: &[(String, String)], before: &str) -> Vec<MenuRow> {
    let query = &before[1..];
    let mut rows: Vec<MenuRow> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (command, about) in commands {
        if command.starts_with(before) && seen.insert(command.as_str()) {
            rows.push((command.clone(), command.clone(), about.clone()));
        }
    }
    if query.is_empty() {
        return rows;
    }
    for (command, about) in commands {
        if !seen.contains(command.as_str()) && command[1..].contains(query) {
            rows.push((command.clone(), command.clone(), about.clone()));
        }
    }
    rows
}

/// The byte ranges of the rows `text` is drawn on (a two-cell prefix on every row), and where `cursor` sits among
/// them: (rows, row index, display column). Layout and cursor are computed together, so the cursor cannot drift
/// from what is drawn — an earlier version counted the two independently and jumped a row at a soft wrap.
fn wrap_input(text: &str, width: usize, cursor: usize) -> (Vec<(usize, usize)>, usize, usize) {
    let width = width.max(8);
    let room = width.saturating_sub(2).max(1);
    let mut rows: Vec<(usize, usize)> = Vec::new();
    let mut offset = 0;
    for line in text.split('\n') {
        let start = offset;
        let end = start + line.len();
        offset = end + 1;
        let mut at = start;
        loop {
            if at == end {
                // An empty logical line still takes a row (and the cursor can sit on it).
                if at == start {
                    rows.push((at, at));
                }
                break;
            }
            let rest = &text[at..end];
            let len = if style::width(rest) > room {
                safe_cut(rest, room)
            } else {
                rest.len()
            };
            rows.push((at, at + len));
            at += len;
        }
    }
    if rows.is_empty() {
        rows.push((0, 0));
    }
    // The row the cursor is on. At a soft wrap the cursor belongs to the next row; at a hard line end it stays.
    let mut row = rows.len() - 1;
    for (i, (_, end)) in rows.iter().enumerate() {
        if cursor <= *end {
            if cursor == *end && i + 1 < rows.len() && rows[i + 1].0 == *end {
                continue;
            }
            row = i;
            break;
        }
    }
    let start = rows[row].0;
    let mut col = 2 + style::width(&text[start..cursor.min(text.len())]);
    if col >= width {
        col = width - 1;
    }
    (rows, row, col)
}

/// The first row of the input window: the cursor's row is the last visible one when the text is long.
fn window_start(cursor_row: usize, visible: usize) -> usize {
    cursor_row.saturating_sub(visible.saturating_sub(1))
}

/// As many bytes of `text` as fit in `room` cells, never cutting a placeholder in half.
fn safe_cut(text: &str, room: usize) -> usize {
    let head = style::cells(text, 0, room);
    let mut len = head.len();
    // Only the cut can split a placeholder, and a placeholder is short: scan a window around it instead of
    // the whole rest of the line, which made every chunk rescan the tail (quadratic on a long paste).
    let mut upto = (len + 128).min(text.len());
    while upto < text.len() && !text.is_char_boundary(upto) {
        upto += 1;
    }
    for (from, to) in placeholders(&text[..upto]) {
        if from < len && len < to {
            len = from;
        }
    }
    if len == 0 {
        // A wide character wider than the whole row: let it through, `put` cuts it.
        return text.chars().next().map(char::len_utf8).unwrap_or(0);
    }
    len
}

/// The bottom of the screen: the input between two rules, and under it the menu, the shortcut list or the footer.
/// One of these is read at a time; `read()` returns the text when Enter sends it.
pub struct InputArea<'a> {
    pub host: &'a mut dyn Host,
    /// `/command` -> what it does.
    pub commands: Vec<(String, String)>,
    pub files: FileIndex,
    /// Commands that take an argument: Enter puts them in the input with a space instead of running them.
    pub needs_arg: Vec<String>,
    /// `/name` of each skill, offered in the middle of a message as well as at its start.
    pub skills: Vec<String>,
    pub history: crate::inputs::ProjectHistory,
    pub log: ScreenLog,
    pub buffer: InputBuffer,
    /// The `]5522;` clipboard packet, if the terminal is typing one into the input.
    packet: PacketWatch,
    /// A paste the console is typing at us one key at a time, and the placeholder it was folded into.
    paste: PasteRun,
    /// The slot of the last folded paste, and when it was finished.
    last_fold: Option<(usize, Instant)>,
    /// When a multi-line paste ended: an Enter arriving right after it is its trailing newline, not a send.
    enter_carry: Option<Instant>,
    /// Ctrl-F's query.
    pub find: String,
    /// Ctrl-F: "typing" the query, or "moving" between its matches.
    pub finding: Option<&'static str>,
    /// (which match, how many)
    pub found: (usize, usize),
    /// What was in the input when Ctrl-R or Alt-P left it.
    pub left: String,
    pub menu: Vec<MenuRow>,
    pub menu_at: usize,
    pub menu_closed: bool,
    pub help: bool,
    pub help_page: usize,
    pub flash_text: String,
    pub flash_until: Option<Instant>,
    last_esc: Option<Instant>,
    /// The context edit being animated.
    pub slam: Option<meter::Slam>,
    /// Where the footer's bar is: (column, cells).
    pub bar_origin: (usize, usize),
    pub bar_kind: Kind,
    pub width: usize,
    pub height: usize,
    /// The scrollbar as last drawn: (width, first row, rows long, pane rows, palette). An unchanged bar is
    /// not written again, so a still bar cannot flicker.
    bar_drawn: Option<(usize, usize, usize, usize, usize)>,
    /// Where the scrollbar is being dragged, if it is: the row inside the thumb the pointer took hold of.
    bar_grab: Option<usize>,
    /// A drag inside the box: the byte the press landed on and the byte the pointer is at now. Selecting here is
    /// how a person takes a sentence back out of the input without leaving the interface.
    sel: Option<(usize, usize)>,
    /// Where the box was drawn, as (first screen row, first row of its text, rows shown). `None` before the first
    /// frame.
    input_drawn: Option<(usize, usize, usize)>,
    /// Watches for the terminal's OSC 11 background reply without letting it reach the input.
    probe: theme_probe::Probe,
    /// OSC 7501 program status, OSC 9;4 progress and the tab title while a turn runs.
    terminal_status: program_status::TerminalStatus,
    /// The bytes each screen row was last painted with, so an unchanged row is not written again.
    row_cache: Vec<Vec<u8>>,
    /// Paint every row on the next frame: first frame, resize, Ctrl-L, or a scrollbar appearing or going.
    full_paint: bool,
    /// The status-line text last drawn above the footer, so a changed line wakes the loop.
    status_shown: Option<String>,
    /// What the key that ended the read returned.
    done: Option<Read>,
}

impl<'a> InputArea<'a> {
    pub fn new(
        host: &'a mut dyn Host,
        commands: Vec<(String, String)>,
        files: FileIndex,
        history: crate::inputs::ProjectHistory,
        log: ScreenLog,
    ) -> InputArea<'a> {
        let mut buffer = InputBuffer::new();
        buffer.set_history(history.strings());
        InputArea {
            host,
            commands,
            files,
            needs_arg: vec!["/rename".into()],
            skills: Vec::new(),
            history,
            log,
            buffer,
            packet: PacketWatch::new(),
            paste: PasteRun::new(),
            last_fold: None,
            enter_carry: None,
            find: String::new(),
            finding: None,
            found: (0, 0),
            left: String::new(),
            menu: Vec::new(),
            menu_at: 0,
            menu_closed: false,
            help: false,
            help_page: 0,
            flash_text: String::new(),
            flash_until: None,
            last_esc: None,
            slam: None,
            bar_origin: (0, 12),
            bar_kind: Kind::Wide,
            width: 80,
            height: 24,
            bar_grab: None,
            sel: None,
            input_drawn: None,
            bar_drawn: None,
            probe: theme_probe::Probe::default(),
            terminal_status: program_status::TerminalStatus::new(),
            row_cache: Vec::new(),
            full_paint: true,
            status_shown: None,
            done: None,
        }
    }

    pub fn flash(&mut self, text: &str, seconds: f64) {
        self.flash_text = text.to_string();
        self.flash_until = Some(Instant::now() + Duration::from_secs_f64(seconds));
    }

    /// One dim line in the log, for something the key did rather than the model.
    fn notice(&mut self, text: &str) {
        self.log.write(&format!("\x1b[2m {text}\x1b[0m\n"));
    }

    /// The character path of the key handler: a packet is swallowed rather than typed, and a burst of
    /// characters is collected as the paste it is.
    fn type_char(&mut self, c: char) {
        match self.packet.feed(c) {
            PacketFeed::Insert(text) => self.type_text(&text),
            PacketFeed::Char(c) => self.type_char_at(c),
            PacketFeed::Ignored => self.notice("Ignored a terminal clipboard packet"),
            PacketFeed::Nothing => {}
        }
    }

    /// One character into the input, on the same path as `type_text` without the string it would build.
    fn type_char_at(&mut self, c: char) {
        let now = Instant::now();
        if self.paste.active() && now.duration_since(self.paste.last_at) > PASTE_SETTLE {
            self.finish_paste(now);
        }
        self.paste.push_char(c, now);
        self.hold_or_type(c);
    }

    /// Text into the input, watching whether it is part of a paste the console is typing as keys.
    fn type_text(&mut self, text: &str) {
        let now = Instant::now();
        if self.paste.active() && now.duration_since(self.paste.last_at) > PASTE_SETTLE {
            self.finish_paste(now);
        }
        self.paste.feed(text, now);
        for c in text.chars() {
            self.hold_or_type(c);
        }
    }

    /// What one character does: a person's key goes into the input at once; the characters of a paste are held
    /// in memory and the input is left alone, so a paste never flashes as raw text on its way to one token.
    fn hold_or_type(&mut self, c: char) {
        if self.paste.burst {
            // Long enough to fold: the token goes in at once and the text grows behind it, so a paste never
            // shows as a wall of text and never waits for its end to be told apart.
            if self.paste.fold.is_none() && self.paste.is_paste() {
                self.hide_shown();
                let text = self.paste.text.clone();
                let out = self.host.on_paste(&mut self.log, &text);
                if let Some(n) = paste_slot(&out) {
                    let at = self.buffer.cursor;
                    self.insert_at(at, &out);
                    self.paste.start = Some(at);
                    self.paste.fold = Some(n);
                }
                return;
            }
            // A folded run stays behind its token while its characters keep arriving together. A key that comes
            // after a pause is the person typing again: the token's text is already safe, so the run ends here
            // and this character lands after the token — before, it was folded into a body nobody could see.
            if self.paste.fold.is_some() {
                if self.paste.tight {
                    self.hide_shown();
                    return;
                }
                self.settle_paste(Instant::now());
            }
        } else if self.paste.fold.is_some() {
            // A run handed over slowly that has already folded (a loaded console, a proxy): its characters join
            // the body behind the token, so no line of it walks into the box.
            return;
        } else if self.paste.is_block() {
            // A block a console hands over slower than a burst is folded the moment it crosses the rule — twelve
            // lines or twelve hundred characters — not at its end. Before, every line of a big paste walked into
            // the box one key at a time and only folded once the whole thing had arrived.
            self.hide_shown();
            let text = self.paste.text.clone();
            let out = self.host.on_paste(&mut self.log, &text);
            if let Some(n) = paste_slot(&out) {
                let at = self.buffer.cursor;
                self.insert_at(at, &out);
                self.paste.start = Some(at);
                self.paste.fold = Some(n);
            }
            return;
        }
        if self.paste.text.len() > PASTE_MAX_BYTES && !self.paste.full {
            self.paste.full = true;
            self.flash("Paste too large to keep; the first 8 MB is kept", 3.0);
            return;
        }
        if self.paste.text.len() == c.len_utf8() {
            self.paste.start = Some(self.buffer.cursor);
        }
        let before = self.buffer.text.len();
        self.buffer.insert_char(c);
        self.note_inserted(before);
    }

    /// The characters this run already put in the input, taken back out: a burst is written once, at its end.
    fn hide_shown(&mut self) {
        if self.paste.inserted == 0 {
            return;
        }
        if self.take_run_text().is_none() {
            self.paste.clear();
        }
    }

    /// What the last insert put into the input, recorded as the input holds it.
    fn note_inserted(&mut self, before: usize) {
        let after = self.buffer.text.len();
        if after > before {
            // Where the text actually went: `insert` moves past a placeholder at the cursor.
            let at = self.buffer.cursor - (after - before);
            if self.paste.inserted == 0 {
                self.paste.start = Some(at);
            }
            self.paste
                .shown
                .push_str(&self.buffer.text[at..self.buffer.cursor]);
        }
        self.paste.inserted += after - before;
    }

    /// The place the run's text ends in the input, when the input still holds exactly what the run wrote.
    fn run_end(&self) -> Option<usize> {
        let start = self.paste.start?;
        let end = start + self.paste.inserted;
        (self.paste.inserted > 0
            && end <= self.buffer.text.len()
            && self.buffer.text.is_char_boundary(start)
            && self.buffer.text.is_char_boundary(end)
            && self.buffer.text.get(start..end) == Some(self.paste.shown.as_str()))
        .then_some(end)
    }

    /// The run's text out of the input, when the input still holds exactly that where it was written. `None`
    /// when the person edited around it: the input is left as it is rather than cut at a guessed spot.
    fn take_run_text(&mut self) -> Option<String> {
        let start = self.paste.start?;
        let end = self.run_end()?;
        let taken = self.buffer.text[start..end].to_string();
        let mut left = self.buffer.text.clone();
        left.replace_range(start..end, "");
        let cursor = if self.buffer.cursor >= end {
            self.buffer.cursor - (end - start)
        } else {
            start.min(left.len())
        };
        self.buffer.restore(&left, cursor);
        self.paste.inserted = 0;
        self.paste.shown.clear();
        Some(taken)
    }

    /// The line break of a paste: into the paste's body, never into a send.
    fn paste_newline(&mut self, now: Instant) {
        if self.paste.active() {
            self.paste.push_char('\n', now);
            if !self.paste.burst && self.paste.fold.is_none() {
                // A person's Enter, inside a run of their own typing: counted
                // with the characters, or the run no longer matches the input.
                let before = self.buffer.text.len();
                self.buffer.insert("\n");
                self.note_inserted(before);
            }
        } else {
            // The trailing newline of a paste that had already settled: taken, not sent.
            self.enter_carry = None;
        }
    }

    /// The paste key: search takes the clipboard as a query, the input as a message.
    fn paste_key(&mut self) {
        if self.finding.is_some() {
            if let crate::platform::Clipboard::Text(text) = crate::platform::read_clipboard() {
                let text = text.replace('\n', " ");
                self.find.push_str(&text);
                self.find_changed();
            }
            return;
        }
        self.paste_clipboard();
    }

    /// Ctrl-V and its spellings: what the clipboard holds, as the input takes it. An image or a set of files
    /// becomes an attachment; text is one paste, folded by the session's measure. Under SSH the clipboard is the
    /// remote machine's, not the one the person copied from, so the terminal's own paste is left to do it.
    fn paste_clipboard(&mut self) {
        use crate::platform::Clipboard;
        if ssh_session() {
            self.flash(
                "Paste with the terminal's own key (usually Ctrl+Shift+V)",
                2.5,
            );
            return;
        }
        let text = match crate::platform::read_clipboard() {
            Clipboard::Files(paths) => paths
                .iter()
                .map(|path| crate::inputs::quote_path(path))
                .collect::<Vec<_>>()
                .join("\n"),
            Clipboard::Text(text) => text,
            Clipboard::None => {
                if let Some(token) = self.host.paste_image(&mut self.log) {
                    if !token.is_empty() {
                        self.buffer.insert(&token);
                        self.text_changed();
                    }
                    return;
                }
                self.flash(
                    &format!(
                        "Nothing on the clipboard ({} copies the selection)",
                        if cfg!(target_os = "macos") {
                            "Cmd+C"
                        } else {
                            "Ctrl+Shift+C"
                        }
                    ),
                    2.0,
                );
                return;
            }
        };
        self.reset_paste();
        let out = self.host.on_paste(&mut self.log, &text);
        self.buffer.insert(&out);
        self.text_changed();
    }

    /// Text put into the input at `at`, with a space in front when it would otherwise run into a word: a
    /// placeholder must not look like the end of the word before it.
    fn insert_at(&mut self, at: usize, out: &str) {
        let at = at.min(self.buffer.text.len()).min(self.buffer.text.len());
        let at = if self.buffer.text.is_char_boundary(at) {
            at
        } else {
            self.buffer.text.len()
        };
        let mut piece = out.to_string();
        // Only a token needs the space: text put back where it came from belongs to the word it was cut from.
        let token =
            paste_slot(out).is_some() || out.starts_with("[Image #") || out.starts_with("[File #");
        let runs_on = at > 0 && !self.buffer.text[..at].ends_with(char::is_whitespace);
        if token && runs_on && !piece.starts_with(char::is_whitespace) {
            piece.insert(0, ' ');
        }
        let whole = self.buffer.text.clone();
        self.buffer.restore(&whole, at);
        self.buffer.insert(&piece);
    }

    /// The placeholder for slot `n`, rewritten from the body it ended with: its lines, or its characters when
    /// it is one long line.
    fn rewrite_placeholder(&mut self, n: usize, body: &str) -> bool {
        let text = self.buffer.text.clone();
        let prefix = format!("[Pasted text #{n} ");
        let Some(at) = text.find(&prefix) else {
            return false;
        };
        let Some(len) = pasted_placeholder(&text[at..]) else {
            return false;
        };
        let fresh = host::pasted_token(n, body);
        if text[at..at + len] == fresh {
            return false;
        }
        let cursor = self.buffer.cursor;
        let cursor = if cursor > at + len {
            cursor + fresh.len() - len
        } else {
            cursor
        };
        let new = format!("{}{}{}", &text[..at], fresh, &text[at + len..]);
        self.buffer.restore(&new, cursor);
        true
    }

    /// A run that has gone quiet: a paste is written now, whole; typing has already been written.
    fn finish_paste(&mut self, now: Instant) -> bool {
        if now.duration_since(self.paste.last_at) < PASTE_SETTLE {
            return false; // more of it is still on its way
        }
        let changed = self.settle_paste(now);
        if changed {
            klog(&format!(
                "SETTLE box_len={} box={} run_text_len={}",
                self.buffer.text.len(),
                preview(&self.buffer.text),
                self.paste.text.len()
            ));
        }
        changed
    }

    /// The run is over: written out, folded, or left where the person put it. `finish_paste` waits for the run to
    /// go quiet; a key that proves the person is typing again calls this at once.
    fn settle_paste(&mut self, now: Instant) -> bool {
        if !self.paste.active() {
            return false;
        }
        let mut changed = false;
        // A console that hands a paste over slowly is past its keep-alive speed, not a person typing a
        // block: a run that grew into a block is folded however it arrived.
        let block = paste_lines(&self.paste.text) > PASTE_FOLD_LINES
            || self.paste.text.chars().count() > PASTE_FOLD_CHARS;
        if self.paste.burst || block {
            let text = std::mem::take(&mut self.paste.text);
            if let Some(n) = self.paste.fold {
                self.host.set_paste(n, &text);
                changed = self.rewrite_placeholder(n, &text);
                // A folded paste is one unit in the input: the newline that ended it may still be on its way,
                // and taking it costs a second press while leaving it sends half a message.
                self.enter_carry = Some(now);
                self.paste.clear();
                return changed;
            }
            let start = self
                .paste
                .start
                .unwrap_or(self.buffer.cursor)
                .min(self.buffer.text.len());
            // What a slow console — or the echo above — already wrote into the input goes back out. When the
            // person edited around the run while it arrived, their text stays exactly where they left it and the
            // run is not written a second time.
            if self.paste.inserted > 0 && self.take_run_text().is_none() {
                self.paste.clear();
                return changed;
            }
            let out = self.host.on_paste(&mut self.log, &text);
            self.insert_at(start, &out);
            if text.contains('\n') {
                self.enter_carry = Some(now);
            }
            changed = true;
        }
        self.paste.clear();
        changed
    }

    /// Whether this Enter belongs to a paste rather than to the person.
    ///
    /// Only a run that has already folded into a placeholder, or one long enough that its text could be nothing
    /// but a paste, takes the Enter as its own line break. Speed alone is not enough: an input method commits a
    /// word at machine speed too, and taking that Enter away is what made a Chinese sentence impossible to send.
    fn paste_takes_enter(&mut self, now: Instant) -> bool {
        if self.paste.active() {
            // A folded run, or one already grown into a block, is a paste whatever speed it arrived at: its line
            // break is a new line of the text, never a send. (A slow block would otherwise submit half a message
            // the moment an Enter landed mid-paste.)
            if self.paste.fold.is_some() || self.paste.is_block() {
                return true;
            }
            if self.paste.burst {
                // The console types a pasted line break right after the line; a person pauses before pressing Enter.
                let on_its_heels = now.duration_since(self.paste.last_at) <= PASTE_LINE_GAP;
                if on_its_heels {
                    return true;
                }
            }
        }
        // A console may hand over the newline that ended a paste in a batch of its own, after the text settled.
        // One Enter only: the next one is the person's, even if it comes soon.
        self.enter_carry
            .take()
            .is_some_and(|at| now.duration_since(at) <= PASTE_ENTER_CARRY)
    }

    fn abort_packet(&mut self, at_escape: bool) {
        self.packet.abort(at_escape);
    }

    /// A session switch must not inherit a half-seen packet from the old one.
    fn reset_packet(&mut self) {
        self.packet = PacketWatch::new();
    }

    /// A session switch must not inherit a half-collected paste from the old one.
    fn reset_paste(&mut self) {
        self.paste.clear();
        self.last_fold = None;
        self.enter_carry = None;
    }

    fn flashing(&self) -> bool {
        self.flash_until.is_some_and(|until| Instant::now() < until)
    }

    fn shell_mode(&self) -> bool {
        self.buffer.text.starts_with('!')
    }

    fn text_changed(&mut self) {
        // Typing is a new action: an earlier Ctrl-C or Esc must not count as the first half of a double press,
        // and a selection of the old text means nothing against the new.
        self.last_esc = None;
        self.sel = None;
        self.menu_closed = false;
        self.help = false;
        let before = self.buffer.text[..self.buffer.cursor].to_string();
        self.menu = self.suggest(&before);
        self.menu_at = 0;
    }

    /// The commands or files that match what is typed before the cursor.
    fn suggest(&mut self, before: &str) -> Vec<MenuRow> {
        if before.starts_with('/') && !before.contains(' ') && !before.contains('\n') {
            return slash_menu(&self.commands, before);
        }
        let word = match before.chars().last() {
            Some(last) if !last.is_whitespace() => {
                before.split_whitespace().next_back().unwrap_or("")
            }
            _ => "",
        };
        if word.starts_with('/') && before.len() > word.len() && !before.starts_with('!') {
            let visible = crate::usercommands::prose(before);
            if !visible.ends_with(word) {
                return Vec::new();
            }
            // In the middle of a message only skills complete, and one already named is not offered again.
            let prefix = &visible[..visible.len() - word.len()];
            let named: HashSet<String> = crate::usercommands::inline_names(prefix)
                .into_iter()
                .map(|n| format!("/{n}"))
                .collect();
            let lower = word.to_lowercase();
            let mut starts: Vec<MenuRow> = Vec::new();
            let mut inside: Vec<MenuRow> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for c in &self.skills {
                if named.contains(c) || !seen.insert(c.clone()) {
                    continue;
                }
                let about = self
                    .commands
                    .iter()
                    .find(|(name, _)| name == c)
                    .map(|(_, about)| about.clone())
                    .unwrap_or_default();
                if c.starts_with(&lower) {
                    starts.push((c.clone(), c.clone(), about));
                } else if lower.len() > 1 && c[1..].contains(&lower[1..]) {
                    inside.push((c.clone(), c.clone(), about));
                }
            }
            starts.extend(inside);
            return starts;
        }
        if let Some(rest) = word.strip_prefix('@') {
            // a folder goes in without the space after it, and the menu stays open on what is inside it
            return self
                .files
                .matches(rest, 30)
                .into_iter()
                .map(|p| {
                    let folder = p.ends_with('/');
                    (
                        format!("@{p}{}", if folder { "" } else { " " }),
                        p.clone(),
                        if folder {
                            "folder".to_string()
                        } else {
                            String::new()
                        },
                    )
                })
                .collect();
        }
        Vec::new()
    }

    fn menu_visible(&self) -> bool {
        !self.menu.is_empty() && !self.menu_closed
    }

    /// Take the marked row: it replaces the token typed. Whether the menu closes after it.
    fn accept_menu(&mut self) -> bool {
        let insert = self.menu[self.menu_at].0.clone();
        let before = self.buffer.text[..self.buffer.cursor].to_string();
        let token = before
            .split_whitespace()
            .next_back()
            .unwrap_or("")
            .to_string();
        self.buffer.delete_before(token.len());
        self.buffer.insert(&insert);
        self.menu_closed = !insert.ends_with('/');
        let before = self.buffer.text[..self.buffer.cursor].to_string();
        self.menu = self.suggest(&before);
        self.menu_at = 0;
        self.menu_closed = !insert.ends_with('/');
        !insert.ends_with('/')
    }

    /// What is sent: the text, kept in the history unless it repeats the last entry.
    fn submit(&mut self) -> Read {
        self.last_esc = None;
        let text = self.buffer.text.clone();
        if !text.trim().is_empty() {
            let kept = self.host.for_history(&text);
            if !kept.trim().is_empty() && self.buffer.strings().first() != Some(&kept) {
                self.history.append(&kept);
                self.buffer.append_history(&kept);
            }
        }
        // The message is taken out of the box the moment it is handed over: sending it must leave the input empty,
        // not keep the text there until the next prompt happens to reset it. A path that cannot send (unsigned in,
        // queued, an image mid-turn) sets `prefill` and puts it back on the next prompt, so nothing is lost by
        // clearing here; the paste carry goes too, so a paste's tail cannot land in a box that was just emptied.
        klog(&format!(
            "SUBMIT bytes={} text={}",
            text.len(),
            preview(&text)
        ));
        self.buffer.reset("");
        self.reset_paste();
        Read::Text(text)
    }

    /// Esc Esc or Ctrl-C on what is typed: cleared, not lost; ↑ brings it back, as it does a sent message.
    /// Ctrl-C: stop the turn or clear what is typed, and quit on a second press within two seconds.
    /// Ctrl-C: stops a running turn, as FreeHand's does; with nothing running it clears what is typed. It never
    /// ends the program - Ctrl-D and `/quit` do that - because a terminal that passes Ctrl-C through is often
    /// the person reaching for copy, and quitting on a second press cost them the session.
    fn ctrl_c(&mut self) {
        if self.host.busy() {
            if let Some(note) = self.host.interrupt() {
                self.notice(&note);
            }
            return;
        }
        if self.buffer.text.is_empty() {
            self.flash("Nothing to clear · Ctrl-D quits", 1.5);
        } else {
            self.clear_input();
            self.flash("Cleared · ↑ brings it back", 2.0);
        }
    }

    fn clear_input(&mut self) {
        let text = self.buffer.text.clone();
        if !text.is_empty() {
            self.history.append(&text);
            self.buffer.append_history(&text);
        }
        self.buffer.reset("");
        self.paste.clear();
        self.last_fold = None;
        self.enter_carry = None;
        // What a stopped turn had put back in the input is part of what is being cleared.
        self.host.clear_prefill();
        self.flash("Cleared · ↑ brings it back", 2.0);
        self.text_changed();
    }

    /// Put `text` in the input, before whatever is being typed there.
    fn start_find(&mut self) {
        self.finding = Some("typing");
        self.find.clear();
        self.found = (0, 0);
    }

    fn find_changed(&mut self) {
        if self.finding.is_some() {
            self.finding = Some("typing");
            self.found = self.log.search(&self.find.clone(), 0);
        }
    }

    fn end_find(&mut self) {
        self.finding = None;
        self.log.end_search();
    }

    /// Animate the context bar from `before` to `after` (shares of the window).
    pub fn play_slam(&mut self, before: f64, after: f64, note: &str, by_model: bool) {
        self.slam = Some(meter::Slam::new(before, after, note, by_model));
    }
}

impl<'a> InputArea<'a> {
    /// Read one message: draws the screen, takes the keys, and returns what ended it. The host's turn runs in a
    /// thread of its own meanwhile, so what it prints goes to the log while this waits.
    /// Ask the terminal for its background (OSC 11) when the theme is `auto`, before drawing, so the first frame
    /// already has the right palette. Any keys typed while the reply is awaited stay queued in the probe.
    fn probe_theme_now(&mut self) {
        if !self.host.take_theme_probe() {
            return;
        }
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return;
        }
        let mut out = std::io::stdout().lock();
        if out
            .write_all(theme_probe::QUERY)
            .and_then(|_| out.flush())
            .is_err()
        {
            return;
        }
        self.probe.arm();
        let deadline = Instant::now() + Duration::from_millis(220);
        while self.probe.waiting() && Instant::now() < deadline {
            self.probe.tick();
            if !self.probe.waiting() {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if event::poll(left.min(Duration::from_millis(20))).unwrap_or(false)
                && let Ok(ev) = event::read()
            {
                self.probe.feed(ev);
            }
        }
        self.probe.tick();
        if let Some(light) = self.probe.take_detected() {
            self.host.report_terminal_theme(light);
        }
    }

    /// Draw and answer one model question while the turn waits. Options become a picker and free text is always
    /// accepted; Esc skips the whole request.
    fn ask_pending_question(&mut self, question: &serde_json::Value) {
        let p = self.host.palette();
        let key = question["request_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let items = question["questions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let blocked = items
            .first()
            .and_then(|item| item["title"].as_str())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("Question")
            .to_string();
        self.terminal_status.set(
            program_status::ProgramState::Blocked(program_status::BlockedKind::Question),
            Some(blocked),
        );
        let mut answers: Vec<String> = Vec::new();
        let mut skipped = false;
        for item in &items {
            let title = item["title"].as_str().unwrap_or_default().to_string();
            let options = item["options"].as_array().cloned().unwrap_or_default();
            let choice = if options.is_empty() {
                ask(
                    &mut self.log,
                    p,
                    &title,
                    "Your answer (Esc skips all questions)",
                    "",
                    false,
                )
            } else {
                let rows: Vec<(String, String)> = options
                    .iter()
                    .map(|o| (o.as_str().unwrap_or_default().to_string(), String::new()))
                    .collect();
                let q = Question {
                    title: &title,
                    subtitle: "Choose one, or type your own answer · Esc skips all questions",
                    rows: &rows,
                    typed: Some(("Use “{}”", "your answer")),
                    keys: "",
                };
                match select(&mut self.log, p, &q, 0, true) {
                    Pick::Row(i) => Some(rows[i].0.clone()),
                    Pick::Typed(text) => Some(text),
                    Pick::None => None,
                }
            };
            match choice {
                Some(answer) if !answer.trim().is_empty() => answers.push(answer),
                _ => {
                    skipped = true;
                    break;
                }
            }
        }
        let submitted = if skipped { None } else { Some(answers.clone()) };
        match self.host.answer_question(&key, submitted) {
            Ok(_) => {
                if skipped {
                    self.log.write(
                        "[2m ? skipped the model's questions[0m
",
                    );
                } else {
                    for (item, answer) in items.iter().zip(answers.iter()) {
                        let title = item["title"].as_str().unwrap_or_default();
                        let line = format!(
                            "[2m ? {title}[0m
[2m   → {answer}[0m
"
                        );
                        self.log.write(&line);
                    }
                }
            }
            Err(e) => {
                self.flash(&format!("Could not send the answer: {e}"), 3.0);
            }
        }
        self.full_paint = true;
        self.bar_drawn = None;
    }

    /// Tell the terminal what is happening: working while a turn runs, then done or error once it ends.
    fn refresh_program_status(&mut self) {
        if let Some((ok, text)) = self.host.take_program_outcome() {
            if ok {
                self.terminal_status
                    .set(program_status::ProgramState::Done, self.host.program_title());
            } else {
                let first = text.lines().next().unwrap_or("Error").trim().to_string();
                let message = if first.is_empty() { "Error".to_string() } else { first };
                self.terminal_status
                    .set(program_status::ProgramState::Error, Some(message));
            }
        } else if self.host.busy() {
            self.terminal_status
                .set(program_status::ProgramState::Working, self.host.program_title());
        }
    }

    pub fn read(&mut self, prefill: &str) -> Read {
        klog(&format!(
            "READ prefill_bytes={} prefill={}",
            prefill.len(),
            preview(prefill)
        ));
        self.buffer.reset(prefill);
        self.skills = self.host.skill_commands();
        // A new message starts with nothing carried over from the last one: no half-seen run, no paste's newline.
        self.reset_paste();
        self.menu_closed = false;
        self.help = false;
        self.text_changed();
        if self.finding.is_some() {
            self.end_find();
        }
        self.log.offset = 0; // back to the newest output
        self.probe_theme_now();
        self.status_shown = self.host.status_line_text();
        if let Some(why) = draw_guarded(&mut || self.draw()) {
            self.flash(&format!("a frame could not be drawn: {why}"), 6.0);
        }
        let mut drawn = (self.log.count(), self.log.last_len());
        let mut power_busy: Option<bool> = None;
        loop {
            if let Some(done) = self.done.take() {
                return done;
            }
            // The turn's thread only queues what it prints; this is where that reaches the log, and so the screen.
            // It must run on EVERY pass, before the redraw is decided: without it the reply sits in the queue until
            // the next message is sent, while the activity line keeps moving. Do not move it below the fingerprint.
            self.host.drain(&mut self.log);
            self.refresh_program_status();
            if let Some(question) = self.host.pending_question() {
                self.ask_pending_question(&question);
                if self.host.busy() {
                    self.terminal_status
                        .set(program_status::ProgramState::Working, self.host.program_title());
                } else {
                    self.refresh_program_status();
                }
            }
            // A queued message the model's last step never took goes back into the input, where it can be seen.
            let mut returned = false;
            if let Some(text) = self.host.take_unsent() {
                if self.done.is_none() {
                    let draft = self.buffer.text.clone();
                    if !draft.trim().is_empty() {
                        self.host.set_prefill(draft);
                    }
                    klog(&format!(
                        "FOLLOWUP bytes={} text={}",
                        text.len(),
                        preview(&text)
                    ));
                    self.done = Some(Read::Text(text));
                }
                returned = true;
            }
            if let Some((before, after, note, by_model)) = self.host.take_slam() {
                self.play_slam(before, after, &note, by_model);
                returned = true;
            }
            // How long to wait for a key. `event::poll` returns the moment a key arrives, so this is only how
            // often the screen is looked at when nothing is being typed — and a half second there is felt as the
            // terminal hanging. The animation still needs its frames; everything else wakes on a key instead.
            let every = if self.slam.is_some() {
                Duration::from_secs_f64(1.0 / meter::REFRESH)
            } else if self.host.busy() || self.finding.is_some() || self.flashing() {
                Duration::from_millis(33)
            } else {
                Duration::from_millis(16)
            };
            // Wait for a key, then drain what else is already waiting rather than one event per pass: a paste or a
            // fast typist fills the queue faster than a pass at a time could empty it.
            // "Moved" means an event changed something, which is what `step` answers. `poll` alone only says one
            // was waiting: a mouse report this interface ignores — `Moved` — is not a reason to redraw the screen,
            // and treating it as one drew a frame for every pixel of pointer movement a terminal reported.
            let mut moved = returned;
            let working = self.host.busy();
            if power_busy != Some(working) {
                power_busy = Some(working);
                if let Some(notice) = self.host.sync_power(working) {
                    self.flash(&notice, 4.0);
                    moved = true;
                }
            }
            self.probe.tick();
            self.terminal_status.tick();
            while self.done.is_none() && (self.probe.has_ready() || self.terminal_status.has_ready()) {
                if self.step() {
                    moved = true;
                }
            }
            if event::poll(every).unwrap_or(false) {
                moved |= self.step();
            }
            while self.done.is_none()
                && (self.probe.has_ready() || self.terminal_status.has_ready() || event::poll(Duration::ZERO).unwrap_or(false))
            {
                if self.step() {
                    moved = true;
                }
                if self.done.is_some() {
                    break;
                }
            }
            if let Some(light) = self.probe.take_detected()
                && self.host.report_terminal_theme(light)
            {
                moved = true;
            }
            // A paste the console is typing as keys has no end marker: it ends when it goes quiet.
            if self.finish_paste(Instant::now()) {
                moved = true;
            }
            if let Some(text) = self.log.take_copied() {
                self.copy_to_clipboard(&text);
                self.flash(&format!("Copied {} characters", text.chars().count()), 2.0);
                moved = true;
            }
            // `drain` above has just written into the log, so a pass that saw no key can still have something new
            // to show: compare what the log holds with what was last drawn rather than assuming it is unchanged.
            let printed = (self.log.count(), self.log.last_len());
            let log_moved = printed != drawn;
            drawn = printed;
            // While the model works the activity line moves on its own, so the screen is redrawn every pass; when
            // nothing is moving it is drawn only when something changed, which keeps an idle prompt cheap.
            self.host.tick_status();
            let status_now = self.host.status_line_text();
            let status_moved = status_now != self.status_shown;
            let changed = moved
                || log_moved
                || status_moved
                || self.slam.is_some()
                || self.host.busy()
                || self.finding.is_some()
                || self.flashing();
            if changed {
                match draw_guarded(&mut || self.draw()) {
                    Some(why) => self.flash(&format!("a frame could not be drawn: {why}"), 6.0),
                    None => self.status_shown = status_now,
                }
            }
        }
    }

    /// The scrollbar's thumb as drawn: (first row of the thumb, how many rows it is, rows of the pane).
    fn bar_thumb(&self) -> (usize, usize, usize) {
        let total = self.log.total;
        let shown = self.log.height.min(total);
        let (at, len) = thumb(total, shown, self.log.offset);
        (at, len, shown)
    }

    /// Whether the scrollbar must be drawn: it is new, or its geometry, the pane's width or the colours changed.
    /// A bar whose geometry is unchanged is left alone, so a still bar is not rewritten every frame.
    fn bar_changed(
        &mut self,
        at: usize,
        len: usize,
        shown: usize,
        p: &'static style::Palette,
    ) -> bool {
        let key = (
            self.width,
            at,
            len,
            shown,
            p as *const style::Palette as usize,
        );
        if self.bar_drawn == Some(key) {
            return false;
        }
        self.bar_drawn = Some(key);
        true
    }

    /// Whether (row, col) is the scrollbar: its two rightmost columns while the log is long enough to have one.
    /// The bar is drawn in the last column; the one beside it is part of the grab area, so it can be hit.
    fn bar_hit(&self, row: usize, col: usize) -> bool {
        let (_, len, shown) = self.bar_thumb();
        self.width >= 2 && len > 0 && row < shown && col + 2 >= self.width
    }

    /// The offset that puts the thumb's first row at `at`.
    fn bar_offset(&self, at: usize) -> usize {
        let (_, len, shown) = self.bar_thumb();
        offset_for_thumb(self.log.total, shown, at.min(shown.saturating_sub(len)))
    }

    /// Move the thumb so that `row` is the row `grab` inside it; past either end it stops at that end.
    fn bar_to(&mut self, row: usize, grab: usize) {
        let (_, len, shown) = self.bar_thumb();
        let at = row.saturating_sub(grab).min(shown.saturating_sub(len));
        self.log.offset = self.bar_offset(at);
    }

    /// A press on the scrollbar: takes hold of the thumb, or moves it to where the track was clicked. False when
    /// the press is not on the bar, which is then the start of a selection.
    fn bar_press(&mut self, row: usize, col: usize) -> bool {
        if !self.bar_hit(row, col) {
            return false;
        }
        self.log.sel = None;
        let (at, len, _) = self.bar_thumb();
        if row >= at && row < at + len {
            self.bar_grab = Some(row - at);
        } else {
            self.bar_grab = Some(len / 2);
            self.bar_to(row, len / 2);
        }
        true
    }

    /// A drag with the thumb held: the view follows the pointer. False when it is text, not the bar, dragged.
    fn bar_drag(&mut self, row: usize) -> bool {
        let Some(grab) = self.bar_grab else {
            return false;
        };
        self.bar_to(row, grab);
        true
    }

    /// The button released: a bar drag is over. False when it was a selection that ended.
    fn bar_release(&mut self) -> bool {
        self.bar_grab.take().is_some()
    }

    /// The wheel over the input block: one notch is one message back, older for a notch up. Only what the person
    /// wrote is walked — a `/command` in the history is stepped over, so the wheel never stops on one; ↑ and ↓
    /// still take every entry, a command included. With the `/` or `@` menu open the wheel moves through the
    /// menu instead, which is the other list the input shows.
    /// One wheel notch at screen row `row`: the log when the pointer is over it, the input's history when it is
    /// over the input block. The two never move each other.
    pub fn wheel_at(&mut self, row: usize, _col: usize, up: bool) {
        if row < self.input_top() {
            self.log.scroll(if up { 3 } else { -3 });
        } else {
            self.wheel_history(if up { 1 } else { -1 });
        }
    }

    fn wheel_history(&mut self, older: isize) {
        if self.menu_visible() {
            let len = self.menu.len();
            if len > 0 {
                self.menu_at = (self.menu_at as isize + older).rem_euclid(len as isize) as usize;
            }
            return;
        }
        self.buffer.history_wheel(older);
        self.text_changed();
    }

    /// One mouse event: the wheel, the scrollbar, and a selection in the log or in the box.
    fn mouse(&mut self, m: MouseEvent) -> bool {
        if !self.host.mouse_capture() {
            return false;
        }
        let (col, row) = (m.column as usize, m.row as usize);
        let input_top = self.input_top();
        // Two scrollable things share the screen, so the pointer says which one the wheel is for: over the
        // log it moves through what has been printed, over the input block it walks the input's history.
        let over_log = row < input_top;
        match m.kind {
            MouseEventKind::ScrollUp if over_log => self.log.scroll(3),
            MouseEventKind::ScrollDown if over_log => self.log.scroll(-3),
            MouseEventKind::ScrollUp => self.wheel_at(row, col, true),
            MouseEventKind::ScrollDown => self.wheel_at(row, col, false),
            // The scrollbar wins on its columns: a press on the thumb holds it, a press on the track puts
            // it there by its middle. Anywhere else the press and drag are a selection.
            MouseEventKind::Down(MouseButton::Left) => {
                if !self.bar_press(row, col) {
                    if over_log {
                        self.sel = None;
                        self.log.press(row, col);
                    } else {
                        // A press in the box starts selecting what is written there, as one in the log does.
                        let span = self.input_span();
                        if row >= span.0 && row < span.1 {
                            let at = self.input_pointer(span, row, col);
                            self.sel = Some((at, at));
                        }
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.bar_grab.is_some() {
                    let before = self.log.offset;
                    self.bar_drag(row);
                    if self.log.offset == before {
                        // The pointer is still inside the same row the thumb already covers.
                        return false;
                    }
                } else if let Some((anchor, _)) = self.sel {
                    let span = self.input_span();
                    self.sel = Some((anchor, self.input_pointer(span, row, col)));
                } else if over_log {
                    self.log.drag(row, col);
                }
            }
            MouseEventKind::Up(_) => {
                if !self.bar_release() {
                    if self.sel.is_some() {
                        self.finish_selection();
                    } else {
                        self.log.release();
                    }
                }
            }
            _ => return false,
        }
        true
    }

    /// Take one terminal event and act on it.
    fn step(&mut self) -> bool {
        let ev = if let Some(ev) = self.terminal_status.pop_ready() {
            ev
        } else {
            let ev = if let Some(ev) = self.probe.pop_ready() {
                ev
            } else {
                let Ok(ev) = event::read() else { return false };
                self.probe.feed(ev);
                let Some(ev) = self.probe.pop_ready() else {
                    return false;
                };
                ev
            };
            self.terminal_status.feed(ev);
            let Some(ev) = self.terminal_status.pop_ready() else {
                return false;
            };
            ev
        };
        match ev {
            Event::Resize(w, h) => {
                self.width = w as usize;
                self.height = h as usize;
                self.log.rewrap(self.width);
                self.host.reflow(self.width);
                self.full_paint = true;
                self.bar_drawn = None;
                true
            }
            Event::Paste(data) => {
                klog(&format!(
                    "PASTE bytes={} box_len={} data={}",
                    data.len(),
                    self.buffer.text.len(),
                    preview(&data)
                ));
                let data = data.replace("\r\n", "\n").replace('\r', "\n");
                if self.finding.is_some() {
                    self.find.push_str(&data.replace('\n', " "));
                    self.find_changed();
                } else if data.is_empty() {
                    // Windows Terminal can consume Ctrl-V and paste nothing when the clipboard holds an image.
                    match self.host.paste_image(&mut self.log) {
                        Some(token) if !token.is_empty() => {
                            self.buffer.insert(&token);
                            self.text_changed();
                        }
                        Some(_) => {}
                        None => self.flash("No image on the clipboard", 2.0),
                    }
                } else {
                    // A bracketed paste has an end marker, so its text is complete and never a burst of keys.
                    self.paste.clear();
                    let text = self.host.on_paste(&mut self.log, &data);
                    self.buffer.insert(&text);
                    self.text_changed();
                }
                true
            }
            Event::Mouse(m) => self.mouse(m),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let before = self.buffer.text.len();
                let handled = self.key(key);
                klog(&format!(
                    "KEY code={:?} mods={:?} kind={:?} state={:?} handled={} box {}->{} cursor={} box={} run[active={} burst={} tight={} fold={:?} text_len={}]",
                    key.code,
                    key.modifiers,
                    key.kind,
                    key.state,
                    handled,
                    before,
                    self.buffer.text.len(),
                    self.buffer.cursor,
                    preview(&self.buffer.text),
                    self.paste.active(),
                    self.paste.burst,
                    self.paste.tight,
                    self.paste.fold,
                    self.paste.text.len()
                ));
                handled
            }
            _ => false,
        }
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        // A burst of typing that has gone quiet is a paste that ended: settle it before the key is read, so a
        // later Enter is the person sending rather than a line break of the paste.
        if self.paste.active() {
            self.finish_paste(Instant::now());
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let finding = self.finding.is_some();
        let moving = self.finding == Some("moving");
        let menu = self.menu_visible();
        let empty = self.buffer.text.is_empty();
        let helping = self.help;
        // ---- Ctrl-F: search what is on the full screen ----
        if finding {
            match key.code {
                KeyCode::Esc => self.end_find(),
                KeyCode::Char('f') if ctrl => {
                    self.finding = Some("moving");
                    self.found = self.log.search(&self.find.clone(), -1);
                }
                KeyCode::Enter | KeyCode::Up => {
                    self.finding = Some("moving");
                    self.found = self.log.search(&self.find.clone(), -1);
                }
                KeyCode::Char('p') if ctrl => {
                    self.finding = Some("moving");
                    self.found = self.log.search(&self.find.clone(), -1);
                }
                KeyCode::Char('c' | 'C') if ctrl => self.end_find(),
                KeyCode::Char(c) if c == char::from(3) => self.end_find(),
                KeyCode::Char('d' | 'D') if ctrl => quit_now(),
                KeyCode::Down | KeyCode::Char('n') if ctrl || moving => {
                    self.finding = Some("moving");
                    self.found = self.log.search(&self.find.clone(), 1);
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.find.push(c);
                    self.find_changed();
                }
                KeyCode::Backspace => {
                    self.find.pop();
                    self.find_changed();
                }
                _ => {}
            }
            return true;
        }
        if self.packet.active() {
            match key.code {
                KeyCode::Esc => {
                    self.abort_packet(true);
                    return true;
                }
                KeyCode::Char('c') if ctrl => {
                    self.abort_packet(false);
                    return true;
                }
                KeyCode::Char('j') if ctrl => {
                    self.abort_packet(false);
                    return true;
                }
                KeyCode::Backspace => {
                    self.abort_packet(false);
                    return true;
                }
                KeyCode::Enter => {
                    self.abort_packet(false);
                    return true;
                }
                _ => {}
            }
        } else if self.packet.candidate_pending() {
            match key.code {
                KeyCode::Esc => {
                    self.abort_packet(true);
                    return true;
                }
                KeyCode::Char('c') if ctrl => self.abort_packet(false),
                KeyCode::Backspace => {
                    self.packet.backspace();
                    return true;
                }
                KeyCode::Char('j') if ctrl => {
                    self.packet.flush(&mut self.buffer);
                    self.text_changed();
                }
                KeyCode::Char(_) => {}
                _ => {
                    self.packet.flush(&mut self.buffer);
                    self.text_changed();
                }
            }
        }
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => self.ctrl_c(),
            // Terminals that hand Ctrl-C over as the ETX control character, without the modifier, still stop.
            KeyCode::Char(c) if c == char::from(3) => self.ctrl_c(),
            KeyCode::Char('d') if ctrl => {
                // Ctrl-D is the way out, even while the model works: the turn is simply let go.
                self.done = Some(Read::Quit);
                return true;
            }
            KeyCode::Char('l') if ctrl => {
                self.full_paint = true; // whatever drew over the screen is drawn again, the bar too
                self.bar_drawn = None;
                return true;
            }
            KeyCode::Char('o') if ctrl => {
                self.host.expand_last();
            }
            KeyCode::Char('f') if ctrl => self.start_find(),
            KeyCode::Char('q') if ctrl && !menu => {
                self.left = self.buffer.text.clone();
                self.done = Some(Read::Queue);
                return true;
            }
            KeyCode::Char('r') if ctrl && !menu => {
                // also while the model works: looking through what was sent changes nothing it is doing
                self.left = self.buffer.text.clone();
                self.done = Some(Read::History);
                return true;
            }
            KeyCode::Char('p') | KeyCode::Char('P') if alt => {
                if self.host.busy() {
                    self.flash(
                        "Alt-P switches the model once it is done (esc stops it)",
                        2.0,
                    );
                } else {
                    self.left = self.buffer.text.clone();
                    self.done = Some(Read::Model);
                    return true;
                }
            }
            KeyCode::Char('g') if ctrl && !menu => self.edit_in_editor(),
            // The paste key, wherever the terminal passes it on: an image or files go in as attachments, text as
            // one paste (folded when it is long). `Ctrl+Shift+V`, `Alt+V` and `Shift+Insert` are the same key in
            // terminals that keep `Ctrl+V` for themselves; where the terminal pastes by itself, this never runs.
            KeyCode::Char('v' | 'V') if ctrl || alt => self.paste_key(),
            KeyCode::Insert if shift => self.paste_key(),
            KeyCode::Char('z') if ctrl => {} // to the shell, as every terminal program goes: nothing to suspend to here
            // Shift+Enter (or Alt+Enter) breaks the line; Ctrl+Enter sends like Enter, as the GUI hint says.
            KeyCode::Enter if alt || shift => {
                self.buffer.insert("\n");
                self.text_changed();
            }
            KeyCode::Char('j') if ctrl => {
                if self.paste_takes_enter(Instant::now()) {
                    self.paste_newline(Instant::now());
                } else {
                    self.buffer.insert("\n");
                }
                self.text_changed();
            }
            KeyCode::Enter if menu && !self.paste.active() => {
                let insert = self.menu[self.menu_at].0.clone();
                if insert.starts_with('/') {
                    let before = self.buffer.text[..self.buffer.cursor].to_string();
                    let token_len = before.split_whitespace().next_back().map_or(0, str::len);
                    let inline = before.len() > token_len;
                    if self.needs_arg.contains(&insert) || inline {
                        self.accept_menu();
                        let after = self.buffer.text[self.buffer.cursor..].chars().next();
                        if !after.is_some_and(char::is_whitespace) {
                            self.buffer.insert(" ");
                        }
                        self.text_changed();
                    } else {
                        let closed = self.accept_menu();
                        if closed {
                            let sent = self.submit();
                            self.done = Some(sent);
                            return true;
                        }
                    }
                } else {
                    self.accept_menu();
                }
            }
            KeyCode::Enter => {
                if self.paste_takes_enter(Instant::now()) {
                    // A line break inside a paste: a new line of the text, never a send.
                    self.paste_newline(Instant::now());
                    self.text_changed();
                } else if self.buffer.text[..self.buffer.cursor].ends_with('\\') {
                    // a backslash before the cursor: a new line
                    self.buffer.delete_before(1);
                    self.buffer.insert("\n");
                    self.text_changed();
                } else {
                    let sent = self.submit();
                    self.done = Some(sent);
                    return true;
                }
            }
            KeyCode::Tab if menu => {
                self.accept_menu();
            }
            KeyCode::Backspace => {
                if let Some((start, end)) = self.buffer.placeholder_cut(true) {
                    // a paste or an image stands in the input as one placeholder: taken out whole
                    let text = self.buffer.text.clone();
                    self.buffer
                        .restore(&format!("{}{}", &text[..start], &text[end..]), start);
                } else {
                    self.buffer.delete_before(1);
                }
                self.text_changed();
            }
            KeyCode::Delete => {
                if let Some((start, end)) = self.buffer.placeholder_cut(false) {
                    let text = self.buffer.text.clone();
                    self.buffer
                        .restore(&format!("{}{}", &text[..start], &text[end..]), start);
                } else {
                    self.buffer.delete(1);
                }
                self.text_changed();
            }
            KeyCode::Up if ctrl || alt => {
                if !self.log.scroll_to_mark(-1) {
                    self.flash("No earlier message of yours", 1.5);
                }
            }
            KeyCode::Down if ctrl || alt => {
                self.log.scroll_to_mark(1);
            }
            KeyCode::Up if menu => {
                self.menu_at = (self.menu_at + self.menu.len() - 1) % self.menu.len()
            }
            KeyCode::Char('p') if ctrl && menu => {
                self.menu_at = (self.menu_at + self.menu.len() - 1) % self.menu.len()
            }
            KeyCode::Down if menu => self.menu_at = (self.menu_at + 1) % self.menu.len(),
            KeyCode::Char('n') if ctrl && menu => {
                self.menu_at = (self.menu_at + 1) % self.menu.len()
            }
            KeyCode::Char('p') if ctrl => {
                self.buffer.history_up();
                self.text_changed();
            }
            KeyCode::Char('n') if ctrl => {
                self.buffer.history_down();
                self.text_changed();
            }
            KeyCode::Up if helping => self.help_page = self.help_page.saturating_sub(1),
            KeyCode::Down if helping => self.help_page += 1,
            KeyCode::Up if !menu => {
                if empty && self.host.busy() && self.host.queued() > 0 {
                    // with messages queued while the model works, ↑ on an empty input takes the last one back
                    match self.host.take_back() {
                        Some(text) => self.buffer.restore(&text, text.len()),
                        None => self.flash("The model has read it already", 2.0),
                    }
                    self.text_changed();
                } else if !self.buffer.up(self.width) {
                    self.buffer.history_up();
                    self.text_changed();
                }
            }
            KeyCode::Down if !menu => {
                if !self.buffer.down(self.width) {
                    self.buffer.history_down();
                    self.text_changed();
                }
            }
            KeyCode::Left if ctrl => self.buffer.word_left(),
            KeyCode::Right if ctrl => self.buffer.word_right(),
            KeyCode::Left => self.buffer.left(),
            KeyCode::Right => self.buffer.right(),
            KeyCode::Home => self.buffer.line_start(),
            KeyCode::End => {
                if self.log.offset > 0 {
                    self.log.bottom();
                } else {
                    self.buffer.line_end();
                }
            }
            KeyCode::PageUp => {
                if self.help {
                    self.help_page = self.help_page.saturating_sub(1);
                } else {
                    self.log.scroll(self.log.page as isize);
                }
            }
            KeyCode::PageDown => {
                if self.help {
                    self.help_page += 1;
                } else {
                    self.log.scroll(-(self.log.page as isize));
                }
            }
            KeyCode::Esc => {
                if menu {
                    self.menu_closed = true;
                } else if self.help {
                    self.help = false;
                } else if self.host.busy() {
                    if let Some(note) = self.host.interrupt() {
                        self.notice(&note);
                    }
                    // The first press is half of "Esc Esc": stopping and then clearing the input.
                    self.last_esc = Some(Instant::now());
                    self.flash(
                        if empty {
                            "Stopped · Esc again rewinds"
                        } else {
                            "Stopped · Esc again clears the input"
                        },
                        2.0,
                    );
                } else if self
                    .last_esc
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
                {
                    // Esc Esc: clear the input, or rewind
                    self.last_esc = None;
                    if !empty {
                        self.clear_input();
                    } else {
                        self.done = Some(Read::Rewind);
                        return true;
                    }
                } else {
                    self.last_esc = Some(Instant::now());
                    self.flash(
                        if empty {
                            "Esc again to rewind"
                        } else {
                            "Esc again to clear the input"
                        },
                        1.0,
                    );
                }
            }
            KeyCode::Char('?') if empty && !menu => {
                self.help = !self.help;
                self.help_page = 0;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                // While a paste grows behind its placeholder the input does not change, and neither does the
                // menu: a ten-kilobyte paste must not cost a suggestion for every character.
                let folded = self.paste.fold.is_some();
                self.type_char(c);
                if !(folded && self.paste.fold.is_some()) {
                    self.text_changed();
                }
            }
            _ => {}
        }
        true
    }

    /// Ctrl-G: the message in $VISUAL or $EDITOR, the cursor at its end where the editor takes a line; what is
    /// saved comes back into the input to read over and send.
    fn edit_in_editor(&mut self) {
        let text = self.host.expand_pastes(&self.buffer.text);
        let path = std::env::temp_dir().join(format!("handfree-{}.md", crate::home::random_hex(6)));
        if std::fs::write(&path, &text).is_err() {
            self.flash("Cannot write the file the editor opens", 4.0);
            return;
        }
        let argv = editor_command(&path, &text);
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        let mut out = std::io::stdout();
        // The editor runs on the main screen: the keyboard protocol is popped from the alternate screen's
        // stack before leaving it (the terminal drops that stack on the way out, or swaps it away), and
        // pushed again once the alternate screen is back - or every Shift+Enter after the editor is a plain
        // Enter that sends.
        let _ = write_keyboard_protocol_pop(&mut out);
        let _ = queue!(out, terminal::LeaveAlternateScreen, cursor::Show);
        let _ = out.flush();
        let _ = terminal::disable_raw_mode();
        let status = std::process::Command::new(program).args(args).status();
        let _ = terminal::enable_raw_mode();
        let mut out = std::io::stdout();
        let _ = enter_alternate_screen(&mut out);
        let _ = queue!(out, terminal::Clear(terminal::ClearType::All));
        let _ = out.flush();
        // The editor ran on the main screen and the alternate screen came back blank: every row has to be
        // written again, or the cached rows are skipped and the screen stays empty when the text did not change.
        self.full_paint = true;
        self.bar_drawn = None;
        match status {
            Ok(code) if code.success() => {
                if let Ok(new) = std::fs::read_to_string(&path) {
                    let new = new.strip_suffix('\n').unwrap_or(&new).to_string();
                    self.buffer.restore(&new, new.len());
                    self.text_changed();
                }
            }
            Ok(_) => {}
            Err(_) => self.flash(
                &format!("Could not start the editor {program}: set $VISUAL or $EDITOR"),
                4.0,
            ),
        }
        let _ = std::fs::remove_file(&path);
    }

    /// The terminal's own clipboard first; otherwise OSC 52, which asks the terminal itself (also over ssh).
    fn copy_to_clipboard(&self, text: &str) {
        let mut out = std::io::stdout();
        let _ = queue!(
            out,
            crossterm::clipboard::CopyToClipboard::to_clipboard_from(text)
        );
        let _ = out.flush();
    }
}

/// $VISUAL or $EDITOR (else nano or vi) on `path`, told to put the cursor at the end of `text` where its command
/// line takes a place to start at: going on from where the input left off.
pub fn editor_command(path: &std::path::Path, text: &str) -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let raw = raw.unwrap_or_else(|| {
        if crate::platform::which("nano").is_some() {
            "nano".into()
        } else {
            "vi".into()
        }
    });
    let mut argv: Vec<String> = raw.split_whitespace().map(str::to_string).collect();
    if argv.is_empty() {
        argv.push("vi".into());
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let (line, col) = (lines.len(), lines.last().map_or(0, |l| style::width(l)) + 1);
    let name = std::path::Path::new(&argv[0])
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = name.split('.').next().unwrap_or(&name).to_string(); // vim.basic is vim
    match name.as_str() {
        "vim" | "nvim" | "gvim" | "mvim" => argv.push("+normal! G$".into()),
        "vi" | "nvi" | "pico" => argv.push(format!("+{line}")),
        "nano" | "rnano" => argv.push(format!("+{line},{col}")),
        "emacs" | "emacsclient" | "micro" => argv.push(format!("+{line}:{col}")),
        _ => {}
    }
    argv.push(path.display().to_string());
    argv
}

impl<'a> InputArea<'a> {
    /// The first screen row of the input block: the log takes the rows above it.
    pub fn input_top(&mut self) -> usize {
        self.height.saturating_sub(self.bottom_rows())
    }

    /// How many rows the bottom block takes: the busy rule, the activity line or the stage, the two rules, the
    /// input, and the menu, the shortcut list or the footer under it.
    fn bottom_rows(&mut self) -> usize {
        let mut rows = 1; // the rule above the input
        // The frame draws a separator row whenever the model works, then the stage or the activity lines and the
        // blank under them. Counting them as they are drawn keeps the block where \`input_top\` says it is.
        if self.host.busy() {
            rows += 1;
        }
        if self.slam.is_some() {
            rows += meter::STAGE_ROWS;
        } else if self.host.busy() {
            rows += 1 + self.host.activity_rows();
        }
        // The input, and the rule under it — or the single row Ctrl-F searches on, which replaces it.
        rows += if self.finding.is_some() {
            2
        } else {
            1 + self.input_rows().max(1)
        };
        rows += if self.menu_visible() {
            self.menu_lines().len().max(1)
        } else if self.help {
            self.help_lines().len().max(1)
        } else {
            1 + usize::from(self.host.status_line_text().is_some())
        };
        rows
    }

    /// The input as rows, and where the cursor sits among them: (lines, row from the top, column).
    fn input_layout(&self) -> (Vec<Line>, usize, usize) {
        let p = self.host.palette();
        let width = self.width.max(8);
        let text = &self.buffer.text;
        let marks = self.input_marks();
        let (ranges, mut row, mut col) = wrap_input(text, width, self.buffer.cursor);
        let mut rows: Vec<Line> = Vec::new();
        for (i, (start, end)) in ranges.iter().enumerate() {
            let mut line = Line::new();
            if *start == 0 && marks > 0 {
                line.add(
                    &format!("{} ", "!".repeat(marks)),
                    Style {
                        fg: Some(p.shell.to_string()),
                        bold: true,
                        ..Style::default()
                    },
                );
            } else if *start == 0 {
                line.add(
                    "› ",
                    Style {
                        fg: Some(p.accent.to_string()),
                        bold: true,
                        ..Style::default()
                    },
                );
            } else {
                line.add("  ", Style::default());
            }
            let skip = if *start == 0 { marks } else { 0 };
            self.add_input_text(&mut line, &text[*start + skip..*end], p);
            // A selection is drawn reversed on the cells of the characters it covers, the same mark the log uses.
            if let Some((lo, hi)) = self.selection() {
                let from = lo.clamp(*start + skip, *end);
                let to = hi.clamp(*start + skip, *end);
                if to > from {
                    let head = self.input_prefix() + style::width(&text[*start + skip..from]);
                    let tail = self.input_prefix() + style::width(&text[*start + skip..to]);
                    line = line.highlight(
                        head,
                        tail,
                        &Style {
                            reverse: true,
                            ..Style::default()
                        },
                    );
                }
            }
            rows.push(line);
            // The shell's `!` sits in the prefix, so the cursor column loses those cells on that row.
            if i == 0 && marks > 0 && row == 0 {
                col = col.saturating_sub(marks).max(2);
            }
        }
        if rows.is_empty() {
            rows.push(Line::new());
        }
        if text.is_empty() {
            let flash = self.flashing() && !self.flash_text.is_empty();
            let hint = if flash {
                self.flash_text.as_str()
            } else if self.host.busy() {
                "Write to the model; it reads this before its next step"
            } else {
                "Ask anything · / commands · @ files"
            };
            rows[0].add(&style::fit(hint, width.saturating_sub(2)), Style::fg(p.dim));
        }
        // A row the cursor cannot be on (an empty line after a full one) must not hide it.
        row = row.min(rows.len().saturating_sub(1));
        (rows, row, col)
    }

    fn input_lines(&self) -> Vec<Line> {
        self.input_layout().0
    }

    fn input_rows(&self) -> usize {
        self.input_lines().len().clamp(1, MAX_INPUT_ROWS)
    }

    /// The mark cells the input's first row carries (`!` of a shell command), counted as the drawing counts them.
    fn input_marks(&self) -> usize {
        let text = &self.buffer.text;
        if !self.shell_mode() {
            0
        } else if text.starts_with("!!") {
            2
        } else if text.starts_with('!') {
            1
        } else {
            0
        }
    }

    /// The cells the box's prefix takes on its first row: the `!` marks and the space after them. Two cells for a
    /// message, three for `!!` — counting two for those put every column on that row one cell off.
    fn input_prefix(&self) -> usize {
        match self.input_marks() {
            0 => 2,             // "› "
            marks => marks + 1, // "! " or "!! "
        }
    }

    /// The input's rows as byte ranges, and the first one the box shows: the same walk and the same window the
    /// drawing uses, so a click lands on the character under the pointer even after the box has scrolled.
    fn input_window(&self) -> (Vec<(usize, usize)>, usize) {
        let width = self.width.max(8);
        let (ranges, row, _) = wrap_input(&self.buffer.text, width, self.buffer.cursor);
        let visible = ranges.len().clamp(1, MAX_INPUT_ROWS);
        (ranges, window_start(row, visible))
    }

    /// The screen rows the input's text covers: the ones the last frame drew it on. The rule under the box and
    /// whatever sits below it are not part of it, so a press there is not a selection.
    fn input_span(&self) -> (usize, usize) {
        // While Ctrl-F searches, the row the input was drawn on is a search box: nothing there is selectable text.
        if self.finding.is_some() {
            return (0, 0);
        }
        if let Some((first, _, rows)) = self.input_drawn {
            return (first, first + rows.max(1));
        }
        // Nothing drawn yet: the box would sit at the bottom of the screen, under the rule above it.
        let bottom = self.height.saturating_sub(2);
        (bottom.saturating_sub(self.input_rows()), bottom)
    }

    /// The row of the text that the box's first screen row shows: where a click starts counting from.
    fn input_top_row(&self) -> usize {
        match self.input_drawn {
            Some((_, first, _)) => first,
            None => self.input_window().1,
        }
    }

    /// The byte of the input the cell at `row` points at: the start of the character under the pointer, or the end
    /// of what that row holds.
    fn input_offset_at(&self, row: usize, cell: usize) -> Option<usize> {
        let (ranges, _) = self.input_window();
        let (start, end) = *ranges.get(row)?;
        let skip = if start == 0 { self.input_marks() } else { 0 };
        let chunk = &self.buffer.text[start + skip..end];
        let target = cell.saturating_sub(self.input_prefix());
        let mut col = 0;
        for (i, ch) in chunk.char_indices() {
            let w = style::char_width(ch);
            if col + w > target {
                return Some(start + skip + i);
            }
            col += w;
        }
        Some(end)
    }

    /// Where the pointer is, in the input's bytes: clamped to either end when it has left the box, so a drag that
    /// runs past the box still selects to that end.
    fn input_pointer(&self, span: (usize, usize), row: usize, cell: usize) -> usize {
        let (first, last) = span;
        let text_len = self.buffer.text.len();
        if row < first {
            return 0;
        }
        if row >= last {
            return text_len;
        }
        self.input_offset_at(self.input_top_row() + (row - first), cell)
            .unwrap_or(text_len)
    }

    /// The selected bytes, smallest first.
    fn selection(&self) -> Option<(usize, usize)> {
        let (a, b) = self.sel?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    /// A drag in the box ends with its text copied, as a drag over the log does; a click without a drag only puts
    /// the cursor where it landed.
    fn finish_selection(&mut self) {
        let Some((lo, hi)) = self.selection() else {
            return;
        };
        // Cell columns become byte offsets, and an offset can land inside a character (or past the text when the
        // box was redrawn while the pointer moved): step back to the start of the character and clamp.
        let len = self.buffer.text.len();
        let lo = char_start(&self.buffer.text, lo.min(len));
        let hi = char_start(&self.buffer.text, hi.min(len));
        if hi > lo {
            let text = self.buffer.text[lo..hi].to_string();
            self.log.copied = Some(text);
            self.sel = Some((lo, hi));
            return;
        }
        self.sel = None;
        self.buffer.cursor = lo;
        self.text_changed();
    }

    /// One chunk of input, with pasted text and images drawn as one accent-coloured token.
    fn add_input_text(&self, line: &mut Line, chunk: &str, p: &style::Palette) {
        let mut at = 0;
        for (from, to) in placeholders(chunk) {
            if from > at {
                line.add(&chunk[at..from], Style::default());
            }
            line.add(
                &chunk[from..to],
                Style {
                    fg: Some(p.accent.to_string()),
                    bold: true,
                    ..Style::default()
                },
            );
            at = to;
        }
        if at < chunk.len() {
            line.add(&chunk[at..], Style::default());
        }
    }

    /// The `/` or `@` rows: the one Enter takes is marked and in the accent.
    fn menu_lines(&self) -> Vec<Line> {
        if self.menu.is_empty() {
            return Vec::new();
        }
        let p = self.host.palette();
        let start = self
            .menu_at
            .saturating_sub(MENU_ROWS / 2)
            .min(self.menu.len().saturating_sub(MENU_ROWS));
        let rows = &self.menu[start..(start + MENU_ROWS).min(self.menu.len())];
        let width = self.width;
        // as wide as the longest label of the whole list, so the descriptions do not shift while it scrolls
        let label_w = (self
            .menu
            .iter()
            .map(|r| style::width(&r.1))
            .max()
            .unwrap_or(0)
            + 3)
        .min(40)
        .min(width.saturating_sub(4).max(10));
        let mut out = Vec::new();
        for (i, (_, label, desc)) in rows.iter().enumerate().map(|(i, r)| (i + start, r)) {
            let sel = i == self.menu_at;
            let mut line = Line::new();
            line.add(if sel { " ❯ " } else { "   " }, Style::fg(p.accent));
            let base = if sel {
                Style {
                    fg: Some(p.accent.to_string()),
                    bold: true,
                    ..Style::default()
                }
            } else {
                Style::default()
            };
            line.add(
                &style::pad(&style::fit(label, label_w.saturating_sub(1)), label_w),
                base,
            );
            if !desc.is_empty() && width.saturating_sub(label_w + 4) >= 12 {
                let d = if sel {
                    Style::fg(p.accent)
                } else {
                    Style::fg(p.dim)
                };
                line.add(&style::fit(desc, width - label_w - 4), d);
            }
            out.push(line);
        }
        if self.menu.len() > MENU_ROWS {
            let mut line = Line::new();
            line.add(
                &format!(
                    "   {} of {} · ↑↓ for more",
                    self.menu_at + 1,
                    self.menu.len()
                ),
                Style::fg(p.dim),
            );
            out.push(line);
        }
        out
    }

    /// The shortcuts in as many columns as fit, each key in its own column so the eye can run down them.
    fn help_lines(&mut self) -> Vec<Line> {
        let p = self.host.palette();
        let width = self.width;
        let key_w = SHORTCUTS
            .iter()
            .map(|(k, _)| style::width(k))
            .max()
            .unwrap_or(0)
            + 1;
        let what_w = SHORTCUTS
            .iter()
            .map(|(_, w)| style::width(w))
            .max()
            .unwrap_or(0)
            + 1;
        let cols = ((width.saturating_sub(1)) / (2 + key_w + what_w)).clamp(1, 3);
        let rows = SHORTCUTS.len().div_ceil(cols);
        let mut lines = Vec::new();
        for r in 0..rows {
            // filled down the columns: related keys stay together
            let mut line = Line::new();
            for c in 0..cols {
                let i = c * rows + r;
                if let Some((key, what)) = SHORTCUTS.get(i) {
                    line.add(
                        &format!("  {}", style::pad(key, key_w)),
                        Style::fg(p.accent),
                    );
                    line.add(&style::pad(what, what_w), Style::fg(p.dim));
                }
            }
            lines.push(line);
        }
        let available = self
            .height
            .saturating_sub(5 + if self.host.busy() { 2 } else { 0 })
            .max(2);
        let paged = lines.len() > available;
        let count = if paged { available - 1 } else { available };
        let pages = lines.len().div_ceil(count).max(1);
        self.help_page = self.help_page.min(pages - 1);
        let mut out: Vec<Line> =
            lines[self.help_page * count..((self.help_page + 1) * count).min(lines.len())].to_vec();
        if paged {
            let mut line = Line::new();
            line.add(
                &format!(" {}/{} · ↑↓ more · esc close", self.help_page + 1, pages),
                Style::fg(p.dim),
            );
            out.push(line);
        }
        out
    }

    fn hints(&self) -> Vec<(Style, String)> {
        let p = self.host.palette();
        let dim = Style::fg(p.dim);
        if self.finding.is_some() {
            let (which, count) = self.found;
            let got = if self.find.is_empty() {
                "type to search".to_string()
            } else if count == 0 {
                "no match".to_string()
            } else {
                format!("{which} of {count}")
            };
            return vec![
                (Style::fg(p.accent), got),
                (dim, " · enter/n older · N newer · esc close".into()),
            ];
        }
        if self.shell_mode() {
            return vec![
                (
                    Style {
                        fg: Some(p.shell.to_string()),
                        bold: true,
                        ..Style::default()
                    },
                    "! shell".into(),
                ),
                (
                    dim,
                    " · the model sees the output · !! keeps it private".into(),
                ),
            ];
        }
        if self.host.busy() {
            return vec![(dim, "enter queues a message".into())];
        }
        vec![(dim, "? for shortcuts".into())]
    }

    /// The model and a hint on the left; context and cost on the right. A row too short for all of it first
    /// shortens the bar, then gives things up in this order: the bar (a percentage stays), the cost, the hint, the
    /// rest of the right side. Something just said (a flash) takes the hint's place and is never given up. While a
    /// slam plays the bar is up on the stage, so its place here stays empty.
    fn footer_line(&mut self) -> Line {
        let p = self.host.palette();
        let width = self.width;
        let (model, level, tail) = self.host.footer_parts();
        let flash = self.flashing() && self.finding.is_none();
        let hint: Vec<(Style, String)> = if flash {
            vec![(Style::fg(p.warn), self.flash_text.clone())]
        } else {
            self.hints()
        };
        let keep = flash || self.finding.is_some(); // the search's count is never given up either
        let pieces: Vec<&str> = tail.split(" · ").filter(|t| !t.is_empty()).collect();
        let cost: Vec<&str> = pieces.iter().copied().filter(|t| t.contains('$')).collect();
        let box_: Vec<&str> = pieces
            .iter()
            .copied()
            .filter(|t| !t.contains('$'))
            .collect();
        let size =
            |parts: &[(Style, String)]| parts.iter().map(|(_, t)| style::width(t)).sum::<usize>();
        let nominal = if level.is_some() {
            meter::bar_width(width, self.bar_kind)
        } else {
            0
        };
        let dim = Style::fg(p.dim);
        let build = |n: usize, with_cost: bool, with_hint: bool, with_box: bool| -> FooterParts {
            let label = if n > 0 {
                "context ".to_string()
            } else if level.is_some() {
                format!("{}% context", (level.unwrap_or(0.0) * 100.0).round() as i64)
            } else {
                String::new()
            };
            let mut right: Vec<(Style, String)> = if label.is_empty() {
                Vec::new()
            } else {
                vec![(dim.clone(), label.clone())]
            };
            if n > 0 {
                let cells = meter::footer(level.unwrap_or(0.0), n, p, self.bar_kind);
                if self.slam.is_some() {
                    right.push((Style::default(), " ".repeat(cells.len())));
                } else {
                    for cell in cells {
                        right.push((
                            Style {
                                fg: cell.fg,
                                bg: cell.bg,
                                bold: cell.bold,
                                ..Style::default()
                            },
                            cell.ch.to_string(),
                        ));
                    }
                }
            }
            for text in cost
                .iter()
                .filter(|_| with_cost)
                .chain(box_.iter().filter(|_| with_box))
            {
                let gap = if right.is_empty() { "" } else { "   " };
                right.push((dim.clone(), format!("{gap}{text}")));
            }
            right.push((Style::default(), "  ".into()));
            let mut left = vec![(dim.clone(), format!("  {model}"))];
            if with_hint {
                left.push((Style::default(), "   ".into()));
                left.extend(hint.iter().cloned());
            }
            (left, right, n, label)
        };
        let mut chosen = None;
        for (bar, with_cost, with_hint, with_box) in [
            (true, true, true, true),
            (false, true, true, true),
            (false, false, true, true),
            (false, false, keep, true),
            (false, false, keep, false),
        ] {
            let mut built = build(
                if bar { nominal } else { 0 },
                with_cost,
                with_hint,
                with_box,
            );
            let mut over = size(&built.0) + size(&built.1) + 2;
            over = over.saturating_sub(width);
            if over > 0 && built.2.saturating_sub(over) >= BAR_MIN {
                built = build(built.2 - over, with_cost, with_hint, with_box);
                over = 0;
            }
            if over == 0 {
                chosen = Some(built);
                break;
            }
        }
        let (left, right, n, label) = match chosen {
            Some(built) => built,
            // narrower still: what was just said, or the model
            None => {
                let left = if keep {
                    vec![(Style::default(), "  ".into())]
                        .into_iter()
                        .chain(hint.iter().cloned())
                        .collect()
                } else {
                    vec![(
                        dim.clone(),
                        format!("  {}", style::fit(&model, width.saturating_sub(4).max(1))),
                    )]
                };
                (left, Vec::new(), 0, String::new())
            }
        };
        self.bar_origin = (
            width.saturating_sub(size(&right)) + style::width(&label),
            if n > 0 { n } else { 12 },
        );
        let mut line = Line::new();
        for (st, text) in &left {
            line.add(text, st.clone());
        }
        line.add(
            &" ".repeat(width.saturating_sub(size(&left) + size(&right))),
            Style::default(),
        );
        for (st, text) in &right {
            line.add(text, st.clone());
        }
        line
    }

    /// The rows between the activity line and the input while a slam plays.
    fn stage_lines(&self) -> Vec<Line> {
        let Some(slam) = &self.slam else {
            return Vec::new();
        };
        meter::stage(
            slam,
            self.width,
            self.host.palette(),
            self.bar_origin,
            self.bar_kind,
        )
        .into_iter()
        .map(|row| {
            let mut line = Line::new();
            for cell in row {
                line.add(
                    &cell.ch.to_string(),
                    Style {
                        fg: cell.fg,
                        bg: cell.bg,
                        bold: cell.bold,
                        ..Style::default()
                    },
                );
            }
            line
        })
        .collect()
    }

    /// The whole screen: the log above, then the block the input lives in, with the cursor where the text is.
    /// Hands one frame to the terminal in a single write.
    pub fn draw(&mut self) {
        let out = self.frame();
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out);
        let _ = stdout.flush();
    }

    /// The whole screen as bytes: one synchronized update, written once by `draw`.
    fn frame(&mut self) -> Vec<u8> {
        // A resize consumed by a picker never reaches `step`; ask the terminal here as well, so the footer and the
        // input cursor are laid out for the size that is actually there.
        if let Ok((w, h)) = terminal::size() {
            let (w, h) = (w as usize, h as usize);
            if w > 0 && h > 0 && (w != self.width || h != self.height) {
                self.width = w;
                self.height = h;
                self.log.rewrap(w);
                self.full_paint = true;
                self.bar_drawn = None;
            }
        }
        if self.slam.as_ref().is_some_and(|s| s.done()) {
            self.slam = None;
        }
        if std::mem::take(&mut self.log.repaint) {
            self.full_paint = true;
            self.bar_drawn = None;
        }
        let p = self.host.palette();
        let bottom = self.bottom_rows();
        let log_height = self.height.saturating_sub(bottom);
        let log = self.log.view(log_height, p);
        // The whole frame is built here and written once. `std::io::stdout()` is a `LineWriter`: it flushes when
        // its 8 KB buffer fills, so a screen of escape sequences left it in several pieces, and a terminal painted
        // each piece as it arrived — the rows going by in waves instead of the frame changing at once. One
        // `write_all` also makes the synchronized update mean something: the terminal has the whole frame before it
        // has the end of it.
        let mut out: Vec<u8> = Vec::with_capacity(
            self.width
                .saturating_mul(self.height)
                .saturating_mul(8)
                .max(8192),
        );
        let _ = queue!(
            out,
            terminal::BeginSynchronizedUpdate,
            cursor::Hide,
            cursor::MoveTo(0, 0)
        );
        // The scrollbar's geometry, from the line count that only grows: a tail still being written cannot move
        // the thumb. While a bar is drawn its last column belongs to it, so the rows stop one cell short and no
        // row's clear reaches the bar.
        let shown = log.len();
        let (at, len) = thumb(self.log.total, shown, self.log.offset);
        // A bar appearing takes the last column away from the rows (and going gives it back): every row has to
        // be written again with the new width. A full repaint also redraws a still bar's column.
        let had_bar = self.bar_drawn.is_some();
        if had_bar != (len > 0) {
            self.full_paint = true;
            self.bar_drawn = None;
        }
        if self.full_paint {
            self.bar_drawn = None;
        }
        let text_width = if len > 0 {
            self.width.saturating_sub(1).max(1)
        } else {
            self.width
        };
        let mut row = 0;
        for line in &log {
            self.emit_width(&mut out, row, line, text_width);
            row += 1;
        }
        // The rows the log does not fill are cleared, so the block stays at the bottom of the screen. Left unpadded
        // it floated directly under the last line, while \`input_top\` still reserved its rows at the bottom: a click
        // in the box was then taken for a click in the log, and the wheel over the box scrolled the log.
        while row < log_height {
            self.emit_width(&mut out, row, &Line::new(), text_width);
            row += 1;
        }
        // A scrollbar down the right edge of the pane, so it can be seen whether there is more above or below,
        // and how far back the view is. Nothing is drawn when everything fits, and a bar that has not moved is
        // not written again: a still bar must not flicker.
        if len == 0 {
            self.bar_drawn = None;
        } else if self.bar_changed(at, len, shown, p) {
            for r in 0..shown {
                let mut bar = Line::new();
                let filled = at <= r && r < at + len;
                bar.add(
                    if filled { "▐" } else { "│" },
                    Style::fg(if filled { p.accent } else { p.rule }),
                );
                self.put_at(&mut out, r, self.width.saturating_sub(1), &bar);
            }
        }
        let width = self.width;
        let rule = move |shell: bool| {
            let mut line = Line::new();
            line.add(
                &"─".repeat(width),
                Style::fg(if shell { p.shell } else { p.rule }),
            );
            line
        };
        let shell = self.shell_mode();
        if self.host.busy() {
            let mut line = Line::new();
            line.add(" ┆", Style::fg(p.rule));
            self.emit(&mut out, row, &line);
            row += 1;
        }
        if self.slam.is_some() {
            for line in self.stage_lines() {
                self.emit(&mut out, row, &line);
                row += 1;
            }
        } else if self.host.busy() {
            for line in self.host.activity(&self.log) {
                self.emit(&mut out, row, &line);
                row += 1;
            }
            self.emit(&mut out, row, &Line::new());
            row += 1;
        }
        self.emit(&mut out, row, &rule(shell));
        row += 1;
        let finding = self.finding.is_some();
        let mut cursor_row = row;
        let mut input_col: Option<usize> = None;
        if finding {
            let mut line = Line::new();
            line.add(
                "⌕ ",
                Style {
                    fg: Some(p.accent.to_string()),
                    bold: true,
                    ..Style::default()
                },
            );
            line.add("search: ", Style::fg(p.dim));
            line.add(&self.find, Style::default());
            self.emit(&mut out, row, &line);
            row += 1;
        } else {
            let (lines, cursor_at, col) = self.input_layout();
            let visible = lines.len().clamp(1, MAX_INPUT_ROWS);
            // The input scrolls inside its box: the window ends on the cursor's row when the text is long, so
            // typing past the twelfth row keeps the cursor in view instead of pinning it to the top.
            let first = window_start(cursor_at, visible);
            // What the mouse handler maps a click through: the rows the box was really drawn on, and which row of
            // the text is at the top of them. The block follows the log when the log is short, so a second guess
            // at the layout would put the box somewhere the pointer is not.
            self.input_drawn = Some((row, first, visible));
            for (i, line) in lines.iter().skip(first).take(visible).enumerate() {
                self.emit(&mut out, row, line);
                if first + i == cursor_at {
                    cursor_row = row;
                }
                row += 1;
            }
            input_col = Some(col);
            cursor_row = cursor_row.min(self.height.saturating_sub(1));
        }
        self.emit(&mut out, row, &rule(shell));
        row += 1;
        if self.menu_visible() {
            for line in self.menu_lines() {
                self.emit(&mut out, row, &line);
                row += 1;
            }
        } else if self.help {
            for line in self.help_lines() {
                self.emit(&mut out, row, &line);
                row += 1;
            }
        } else {
            if let Some(text) = self.host.status_line_text() {
                let line = status_line_row(&text, self.width);
                self.emit(&mut out, row, &line);
                row += 1;
            }
            let line = self.footer_line();
            self.emit(&mut out, row, &line);
            row += 1;
        }
        while row < self.height {
            self.emit(&mut out, row, &Line::new());
            row += 1;
        }
        let col = if finding {
            9 + style::width(&self.find)
        } else {
            input_col.unwrap_or(0)
        };
        let _ = queue!(
            out,
            cursor::MoveTo(col as u16, cursor_row as u16),
            cursor::Show
        );
        let _ = queue!(out, terminal::EndSynchronizedUpdate);
        self.full_paint = false;
        self.row_cache.truncate(self.height);
        out
    }

    /// One cell at (row, col): the scrollbar writes without clearing to its right, so the cell it has just
    /// written is not erased again.
    fn put_at(&self, out: &mut impl Write, row: usize, col: usize, line: &Line) {
        let _ = queue!(out, cursor::MoveTo(col as u16, row as u16));
        for (st, text) in &line.parts {
            let _ = queue!(
                out,
                ct::Print(st.ansi()),
                ct::Print(text),
                ct::Print("\x1b[0m")
            );
        }
        let _ = queue!(out, ct::Print("\x1b[0m"));
    }

    /// One row, cut to `width` cells. At the screen's width the rest of the line is cleared; short of it the row
    /// is padded with spaces instead, so the column to its right (the scrollbar's) is never touched.
    fn put_width(&self, out: &mut impl Write, row: usize, line: &Line, width: usize) {
        let _ = queue!(out, cursor::MoveTo(0, row as u16), ct::ResetColor);
        let mut left = width;
        for (st, text) in &line.parts {
            if left == 0 {
                break;
            }
            let shown = if style::width(text) > left {
                style::cells(text, 0, left)
            } else {
                text.clone()
            };
            left = left.saturating_sub(style::width(&shown)); // saturating: a wrap here asks for a huge row
            let _ = queue!(
                out,
                ct::Print(st.ansi()),
                ct::Print(shown),
                ct::Print("\x1b[0m")
            );
        }
        let _ = queue!(out, ct::Print("\x1b[0m"));
        if width >= self.width {
            let _ = queue!(out, terminal::Clear(terminal::ClearType::UntilNewLine));
        } else if left > 0 {
            let _ = queue!(out, ct::Print(" ".repeat(left)));
        }
    }

    fn put(&self, out: &mut impl Write, row: usize, line: &Line) {
        self.put_width(out, row, line, self.width);
    }

    /// Render one row and hand it to the frame only when it differs from what that row already shows.
    fn emit(&mut self, out: &mut Vec<u8>, row: usize, line: &Line) {
        let mut buf = Vec::new();
        self.put(&mut buf, row, line);
        self.commit_row(out, row, buf);
    }

    /// Render one row cut to `width` cells and hand it to the frame only when it changed.
    fn emit_width(&mut self, out: &mut Vec<u8>, row: usize, line: &Line, width: usize) {
        let mut buf = Vec::new();
        self.put_width(&mut buf, row, line, width);
        self.commit_row(out, row, buf);
    }

    fn commit_row(&mut self, out: &mut Vec<u8>, row: usize, bytes: Vec<u8>) {
        if self.full_paint || self.row_cache.get(row) != Some(&bytes) {
            out.extend_from_slice(&bytes);
            if self.row_cache.len() <= row {
                self.row_cache.resize(row + 1, Vec::new());
            }
            self.row_cache[row] = bytes;
        }
    }
}

// ---- pickers --------------------------------------------------------------------------------------------------- //

/// What a picker returns: the index of the row picked, the text typed when it is offered as a row of its own, or
/// `(action, row)` for a key that ends the question.
pub enum Pick {
    Row(usize),
    Typed(String),
    None,
}

/// What a picker asks: its title, what it is about, the rows to choose from, the text a typed value is offered
/// under, and the keys it adds to the hint.
#[derive(Clone, Copy)]
pub struct Question<'a> {
    pub title: &'a str,
    pub subtitle: &'a str,
    pub rows: &'a [(String, String)],
    pub typed: Option<(&'a str, &'a str)>,
    pub keys: &'a str,
}

/// What a picker draws: the question, which of its rows are shown (the chosen one marked, in the accent, on a
/// band), and the hint under them. A short list is read whole: its labels wrap, and details that do not fit beside
/// them go under them. A long list keeps a row each and cuts what does not fit.
pub fn picker_body(
    q: &Question,
    shown: &[usize],
    at: usize,
    width: usize,
    hint: &str,
    height: usize,
) -> Vec<Line> {
    let rows = q.rows;
    let title = q.title;
    let subtitle = q.subtitle;
    let p = style::palette("dark");
    let mut out: Vec<Line> = Vec::new();
    let mut line = Line::new();
    line.add(
        &format!(" {}", style::fit(title, width.saturating_sub(2).max(8))),
        Style::bold(),
    );
    out.push(line);
    for para in subtitle.split('\n') {
        for wrapped in wrap(para.trim(), width.saturating_sub(2).max(8)) {
            let mut line = Line::new();
            line.add(&format!(" {wrapped}"), Style::fg(p.dim));
            out.push(line);
        }
    }
    out.push(Line::new());
    if shown.is_empty() {
        let mut line = Line::new();
        line.add("   nothing matches", Style::fg(p.dim));
        out.push(line);
    }
    let pos = shown.iter().position(|i| *i == at).unwrap_or(0);
    let start = pos
        .saturating_sub(PICKER_ROWS / 2)
        .min(shown.len().saturating_sub(PICKER_ROWS));
    let room = width.saturating_sub(4).max(12); // after the mark, and a cell free at the right edge
    let label_max = shown
        .iter()
        .map(|i| style::width(&rows[*i].0))
        .max()
        .unwrap_or(0);
    let detail_max = shown
        .iter()
        .map(|i| style::width(&rows[*i].1))
        .max()
        .unwrap_or(0);
    let short = rows.len() <= PICKER_SHORT;
    let stacked =
        detail_max > 0 && short && (label_max + 2 + detail_max > room || label_max > PICKER_LABEL);
    let label_w = label_max.min(if stacked || detail_max == 0 {
        room
    } else {
        room.saturating_sub(14).max(10)
    });
    let detail_w = if stacked {
        0
    } else {
        detail_max.min(room.saturating_sub(label_w + 2))
    };
    for i in &shown[start..(start + PICKER_ROWS).min(shown.len())] {
        let sel = *i == at;
        let (label, detail) = &rows[*i];
        let band = if sel { Some(p.band) } else { None };
        let desc = Style {
            fg: Some(if sel {
                p.accent.to_string()
            } else {
                p.dim.to_string()
            }),
            bg: band.map(str::to_string),
            ..Style::default()
        };
        let mut parts = wrap(label, label_w);
        let first = parts.remove(0);
        let mut line = Line::new();
        line.add(
            if sel { " ❯ " } else { "   " },
            Style {
                fg: Some(p.accent.to_string()),
                bg: band.map(str::to_string),
                ..Style::default()
            },
        );
        let base = Style {
            fg: if sel {
                Some(p.accent.to_string())
            } else {
                None
            },
            bg: band.map(str::to_string),
            bold: sel,
            ..Style::default()
        };
        line.add(&style::pad(&first, label_w), base.clone());
        if detail_w > 0 {
            line.add(
                &format!("  {}", style::pad(&style::fit(detail, detail_w), detail_w)),
                desc.clone(),
            );
        }
        let used = line.width();
        if sel {
            line.add(&" ".repeat(width.saturating_sub(used)), base.clone());
        }
        out.push(line);
        for extra in parts {
            let mut line = Line::new();
            let text = style::pad(&format!("   {extra}"), if sel { width } else { 0 });
            line.add(&text, base.clone());
            out.push(line);
        }
        if stacked && !detail.is_empty() {
            for extra in wrap(detail, room.saturating_sub(2)) {
                let mut line = Line::new();
                line.add(
                    &style::pad(&format!("     {extra}"), if sel { width } else { 0 }),
                    desc.clone(),
                );
                out.push(line);
            }
        }
    }
    if shown.len() > PICKER_ROWS {
        let mut line = Line::new();
        line.add(
            &format!("   {} of {}", pos + 1, shown.len()),
            Style::fg(p.dim),
        );
        out.push(line);
    }
    let mut line = Line::new();
    line.add("", Style::default());
    out.push(line);
    let mut line = Line::new();
    line.add(
        &format!(" {}", style::fit(hint, width.saturating_sub(2).max(8))),
        Style::fg(p.dim),
    );
    out.push(line);
    if out.len() > height {
        // A compact page keeps the selected choice and cancel key visible even in a split terminal.
        out.clear();
        let mut line = Line::new();
        line.add(
            &format!(" {}", style::fit(title, width.saturating_sub(2).max(1))),
            Style::bold(),
        );
        out.push(line);
        if !subtitle.is_empty() && height >= 6 {
            let mut line = Line::new();
            line.add(
                &format!(
                    " {}",
                    style::fit(
                        &subtitle.split_whitespace().collect::<Vec<_>>().join(" "),
                        width.saturating_sub(2).max(1)
                    )
                ),
                Style::fg(p.dim),
            );
            out.push(line);
        }
        let count = height.saturating_sub(out.len() + 2).max(1);
        let start = pos
            .saturating_sub(count / 2)
            .min(shown.len().saturating_sub(count));
        for i in &shown[start..(start + count).min(shown.len())] {
            let selected = *i == at;
            let mut line = Line::new();
            line.add(
                if selected { " ❯ " } else { "   " },
                if selected {
                    Style::fg(p.accent)
                } else {
                    Style::default()
                },
            );
            line.add(
                &style::fit(&rows[*i].0, width.saturating_sub(4).max(1)),
                if selected {
                    Style {
                        fg: Some(p.accent.to_string()),
                        bold: true,
                        ..Style::default()
                    }
                } else {
                    Style::default()
                },
            );
            out.push(line);
        }
        if shown.is_empty() {
            let mut line = Line::new();
            line.add("   nothing matches", Style::fg(p.dim));
            out.push(line);
        }
        let mut line = Line::new();
        line.add(
            &format!(
                " {} of {}",
                if shown.is_empty() { 0 } else { pos + 1 },
                shown.len()
            ),
            Style::fg(p.dim),
        );
        out.push(line);
        let mut line = Line::new();
        line.add(
            &format!(" {}", style::fit(hint, width.saturating_sub(2).max(1))),
            Style::fg(p.dim),
        );
        out.push(line);
    }
    out
}

/// Draw a question in place of the input, under the log, and take the keys until it ends.
fn question(
    log: &mut ScreenLog,
    p: &Palette,
    body: &dyn Fn() -> Vec<Line>,
    key: &mut dyn FnMut(KeyEvent) -> bool,
    every: Duration,
) {
    // The picker paints straight to the terminal, so the row cache no longer matches what is on screen. Mark the
    // log dirty before the first draw (and on every early return): the next `frame` then repaints every row
    // instead of skipping rows that happen to match their pre-picker bytes.
    log.repaint = true;
    // Wait for a key before drawing: drawing first and waiting afterwards left a key that arrived during the wait
    // untouched for the whole of `every`, which at half a second is felt as the prompt hanging.
    let mut first = true;
    loop {
        if !first && !event::poll(every).unwrap_or(false) {
            continue;
        }
        first = false;
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let (width, height) = (width as usize, height as usize);
        let lines = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            Ok(lines) => lines,
            Err(_) => {
                let why = last_panic().unwrap_or_else(|| "(no message)".into());
                let mut line = Line::new();
                line.add(
                    &format!(" the list could not be drawn: {why}"),
                    Style::default(),
                );
                vec![Line::new(), line]
            }
        };
        let log_height = height.saturating_sub(lines.len());
        let view = log.view(log_height, p);
        // A picker is a whole screen too, so it is built and written the way `frame` is: one buffer, one
        // synchronized update, one write. Row by row into a `LineWriter` is what painted it in waves.
        let mut out: Vec<u8> =
            Vec::with_capacity(width.saturating_mul(height).saturating_mul(8).max(8192));
        let _ = queue!(
            out,
            terminal::BeginSynchronizedUpdate,
            cursor::Hide,
            cursor::MoveTo(0, 0)
        );
        let mut row = 0;
        for line in &view {
            put_row(&mut out, row, line, width);
            row += 1;
        }
        while row < log_height {
            put_row(&mut out, row, &Line::new(), width);
            row += 1;
        }
        for line in &lines {
            put_row(&mut out, row, line, width);
            row += 1;
        }
        let _ = queue!(out, cursor::Show, terminal::EndSynchronizedUpdate);
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out);
        let _ = stdout.flush();
        // Take whatever is waiting without another wait, so a burst of keys is handled at once.
        let mut taken = false;
        while event::poll(Duration::ZERO).unwrap_or(false) {
            let Ok(ev) = event::read() else { return };
            match ev {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    taken = true;
                    if key(k) {
                        return;
                    }
                }
                Event::Resize(w, _) => {
                    log.rewrap(w as usize);
                    taken = true;
                }
                _ => {}
            }
        }
        if taken {
            first = true; // something changed: draw it now rather than after the next wait
        }
    }
}

/// One row of a question, cut to the width and cleared to its end.
fn put_row(out: &mut impl Write, row: usize, line: &Line, width: usize) {
    let _ = queue!(out, cursor::MoveTo(0, row as u16), ct::ResetColor);
    let mut left = width;
    for (st, text) in &line.parts {
        if left == 0 {
            break;
        }
        let shown = if style::width(text) > left {
            style::cells(text, 0, left)
        } else {
            text.clone()
        };
        left -= style::width(&shown); // `cells` never returns more than it was given
        let _ = queue!(
            out,
            ct::Print(st.ansi()),
            ct::Print(shown),
            ct::Print("\x1b[0m")
        );
    }
    let _ = queue!(
        out,
        ct::Print("\x1b[0m"),
        terminal::Clear(terminal::ClearType::UntilNewLine)
    );
}

/// An arrow-key list: ↑/↓ move, Enter picks, Esc cancels, typing filters. `typed` ("Use “{}”", detail) is offered
/// as a row of its own when no label is exactly what was typed, and returned as text when picked. `keys` says the
/// keys in the hint.
#[allow(clippy::too_many_arguments)]
/// The rows a filter shows, and the row `at` moves to when it steps by `step`; `None` when nothing is shown.
fn shown_of(rows: &[(String, String)], filter: &str, typed: Option<(&str, &str)>) -> Vec<usize> {
    let q = filter.to_lowercase();
    let mut found: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, (label, detail))| {
            label.to_lowercase().contains(&q) || detail.to_lowercase().contains(&q)
        })
        .map(|(i, _)| i)
        .collect();
    if typed.is_some() && offered_of(rows, filter, typed) {
        found.push(rows.len());
    }
    found
}

fn offered_of(rows: &[(String, String)], filter: &str, typed: Option<(&str, &str)>) -> bool {
    let q = filter.trim();
    typed.is_some() && !q.is_empty() && !rows.iter().any(|(label, _)| label == q)
}

fn every_of(
    rows: &[(String, String)],
    filter: &str,
    typed: Option<(&str, &str)>,
) -> Vec<(String, String)> {
    if offered_of(rows, filter, typed) {
        let mut all = rows.to_vec();
        all.push((
            typed.unwrap().0.replace("{}", filter.trim()),
            typed.unwrap().1.to_string(),
        ));
        all
    } else {
        rows.to_vec()
    }
}

/// Where a step by `delta` lands in the rows the filter shows; the same place when nothing matches.
fn picker_step(
    rows: &[(String, String)],
    filter: &str,
    typed: Option<(&str, &str)>,
    at: usize,
    delta: isize,
) -> usize {
    let idx = shown_of(rows, filter, typed);
    if idx.is_empty() {
        return at;
    }
    let pos = idx.iter().position(|i| *i == at).unwrap_or(0);
    idx[(pos as isize + delta).clamp(0, idx.len() as isize - 1) as usize]
}

/// What Enter takes from the state on screen: a row, the typed value, or nothing.
fn picker_enter(
    rows: &[(String, String)],
    filter: &str,
    typed: Option<(&str, &str)>,
    at: usize,
    extra: usize,
) -> Pick {
    let idx = shown_of(rows, filter, typed);
    let chosen = if idx.contains(&at) {
        Some(at)
    } else {
        idx.first().copied()
    };
    match chosen {
        Some(i) if i == extra && offered_of(rows, filter, typed) => {
            Pick::Typed(filter.trim().to_string())
        }
        Some(i) => Pick::Row(i),
        None => Pick::None,
    }
}

/// The page reads the live cursor and filter, so the key handler's move is what the next frame draws.
fn picker_frame<'a>(
    at: &'a std::cell::Cell<usize>,
    filter: &'a std::cell::RefCell<String>,
    q: &'a Question<'a>,
    filterable: bool,
) -> impl Fn() -> Vec<Line> + 'a {
    move || {
        let filter = filter.borrow();
        let mut hint = "↑↓ move · enter select · esc cancel".to_string();
        if !q.keys.is_empty() {
            hint.push_str(&format!(" · {}", q.keys));
        }
        if filterable {
            hint.push_str(&if filter.is_empty() {
                " · type to filter".to_string()
            } else {
                format!(" · filter: {filter}")
            });
        }
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let shown = shown_of(q.rows, &filter, q.typed);
        let rows = every_of(q.rows, &filter, q.typed);
        picker_body(
            &Question { rows: &rows, ..*q },
            &shown,
            at.get(),
            width as usize,
            &hint,
            (height as usize).saturating_sub(2).max(4),
        )
    }
}

pub fn select(
    log: &mut ScreenLog,
    p: &Palette,
    q: &Question,
    initial: usize,
    filterable: bool,
) -> Pick {
    let rows = q.rows;
    let typed = q.typed;
    let mut pick = Pick::None;
    let mut done = false;
    let extra = rows.len();
    let at = std::cell::Cell::new(initial.min(rows.len().saturating_sub(1)));
    let filter = std::cell::RefCell::new(String::new());
    let body = picker_frame(&at, &filter, q, filterable);
    let mut on_key = |key: KeyEvent| -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => at.set(picker_step(rows, &filter.borrow(), typed, at.get(), -1)),
            KeyCode::Char('p') if ctrl => {
                at.set(picker_step(rows, &filter.borrow(), typed, at.get(), -1))
            }
            KeyCode::Down => at.set(picker_step(rows, &filter.borrow(), typed, at.get(), 1)),
            KeyCode::Char('n') if ctrl => {
                at.set(picker_step(rows, &filter.borrow(), typed, at.get(), 1))
            }
            KeyCode::PageUp => at.set(picker_step(
                rows,
                &filter.borrow(),
                typed,
                at.get(),
                -(PICKER_ROWS as isize),
            )),
            KeyCode::PageDown => at.set(picker_step(
                rows,
                &filter.borrow(),
                typed,
                at.get(),
                PICKER_ROWS as isize,
            )),
            KeyCode::Enter => {
                pick = picker_enter(rows, &filter.borrow(), typed, at.get(), extra);
                done = true;
            }
            KeyCode::Esc => {
                pick = Pick::None;
                done = true;
            }
            KeyCode::Char('c' | 'C') if ctrl => {
                pick = Pick::None;
                done = true;
            }
            KeyCode::Char('d' | 'D') if ctrl => quit_now(),
            KeyCode::Char(c) if c == char::from(3) => {
                pick = Pick::None;
                done = true;
            }
            KeyCode::Char('d') if ctrl => {
                pick = Pick::None;
                done = true;
            }
            KeyCode::Backspace => {
                filter.borrow_mut().pop();
            }
            code => {
                if filterable
                    && let KeyCode::Char(c) = code
                    && !ctrl
                    && !c.is_control()
                {
                    let mut live = filter.borrow_mut();
                    live.push(c);
                    let idx = shown_of(rows, &live, typed);
                    if !idx.is_empty() && !idx.contains(&at.get()) {
                        at.set(idx[0]);
                    }
                }
            }
        }
        done
    };
    question(log, p, &body, &mut on_key, Duration::from_millis(16));
    pick
}

/// A line to type (`hidden`: shown as dots, its spaces dropped, as a key's are): Enter returns it, Esc gives it up.
pub fn ask(
    log: &mut ScreenLog,
    p: &Palette,
    title: &str,
    subtitle: &str,
    default: &str,
    hidden: bool,
) -> Option<String> {
    let text = std::rc::Rc::new(std::cell::RefCell::new(default.to_string()));
    let mut result: Option<String> = None;
    let mut done = false;
    let for_body = text.clone();
    let body = move || {
        let mut out = Vec::new();
        let mut line = Line::new();
        line.add(&format!(" {title}"), Style::bold());
        out.push(line);
        let (width, _) = terminal::size().unwrap_or((80, 24));
        for para in subtitle.split('\n') {
            for wrapped in wrap(para.trim(), (width as usize).saturating_sub(2).max(8)) {
                let mut line = Line::new();
                line.add(&format!(" {wrapped}"), Style::fg(p.dim));
                out.push(line);
            }
        }
        let mut line = Line::new();
        line.add(
            " › ",
            Style {
                fg: Some(p.accent.to_string()),
                bold: true,
                ..Style::default()
            },
        );
        let shown_text = for_body.borrow();
        let shown = if hidden {
            "•".repeat(shown_text.chars().filter(|c| !c.is_whitespace()).count())
        } else {
            shown_text.clone()
        };
        line.add(&shown, Style::default());
        out.push(line);
        let count = if hidden && !shown_text.is_empty() {
            format!("{} characters · ", shown_text.chars().count())
        } else {
            String::new()
        };
        let mut line = Line::new();
        line.add(
            &format!(
                " {count}enter {} · esc cancel",
                if hidden { "save" } else { "done" }
            ),
            Style::fg(p.dim),
        );
        out.push(line);
        out
    };
    let mut on_key = |key: KeyEvent| -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => {
                let text = text.borrow();
                let value = if hidden {
                    text.split_whitespace().collect::<String>()
                } else {
                    text.trim().to_string()
                };
                result = if value.is_empty() { None } else { Some(value) };
                done = true;
            }
            KeyCode::Esc | KeyCode::Char('c') | KeyCode::Char('d')
                if ctrl || key.code == KeyCode::Esc =>
            {
                result = None;
                done = true;
            }
            KeyCode::Backspace => {
                text.borrow_mut().pop();
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => text.borrow_mut().push(c),
            _ => {}
        }
        done
    };
    question(log, p, &body, &mut on_key, Duration::from_millis(16));
    result
}

/// Run `work` in a thread while a line says what is being waited for, so the screen stays alive (and on the full
/// screen, what work prints to the log is seen). Returns (true, what work returned); Esc signals the stop flag
/// passed to `work`, stops waiting and returns (false, None): work that honours the flag (a command) tears itself
/// down, while work that ignores it is left to end by itself, unheard. `tail` gives the output so far (a
/// command's): its last lines show under the line.
pub fn wait<T: Send + 'static>(
    log: &mut ScreenLog,
    p: &Palette,
    label: &str,
    work: Box<dyn FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> T + Send>,
    tail: Option<Box<dyn Fn() -> String + Send>>,
) -> (bool, Option<T>) {
    let started = Instant::now();
    let whole = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let box_ = std::sync::Arc::new(std::sync::Mutex::new(None::<Result<T, String>>));
    let for_work = box_.clone();
    let stop_for_work = stop.clone();
    let worker = std::thread::spawn(move || {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || work(stop_for_work)));
        *lock(&for_work) = Some(result.map_err(|_| "the work stopped unexpectedly".to_string()));
    });
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finished = box_.clone();
    let body = || {
        let secs = started.elapsed().as_secs_f64();
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let (width, height) = (width as usize, height as usize);
        let keys = " · esc to stop".to_string()
            + if tail.is_some() {
                " · ctrl+o all of it"
            } else {
                ""
            };
        let mut out = Vec::new();
        let mut line = Line::new();
        let spin: Vec<char> = SPIN.chars().collect();
        line.add(
            &format!(" {} ", spin[(secs * 8.0) as usize % spin.len()]),
            Style::fg(p.accent),
        );
        line.add(label, Style::default());
        line.add(&format!("  {}{keys}", duration(secs)), Style::fg(p.dim));
        out.push(line);
        let text = tail.as_ref().map(|t| t()).unwrap_or_default();
        let mut lines: Vec<String> = text
            .trim_end_matches('\n')
            .split('\n')
            .map(str::to_string)
            .collect();
        let keep = if whole.load(std::sync::atomic::Ordering::SeqCst) {
            height.saturating_sub(6).max(3)
        } else {
            TAIL_LINES
        };
        if lines.len() > keep {
            let hidden = lines.len() - keep + 1;
            let mut head = vec![format!("… +{hidden} lines")];
            head.extend(lines[lines.len() - (keep - 1)..].iter().cloned());
            lines = head;
        }
        for line in &lines {
            let mut row = Line::new();
            row.add("   │ ", Style::fg(p.rule));
            row.add(
                &style::fit(
                    &strip_osc(line).replace('\t', "    "),
                    width.saturating_sub(6).max(10),
                ),
                Style::fg(p.dim),
            );
            out.push(row);
        }
        out
    };
    let mut on_key = {
        let (stopped, whole, stop) = (stopped.clone(), whole.clone(), stop.clone());
        move |key: KeyEvent| -> bool {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc | KeyCode::Char('c') | KeyCode::Char('d')
                    if ctrl || key.code == KeyCode::Esc =>
                {
                    stopped.store(true, std::sync::atomic::Ordering::SeqCst);
                    stop.store(true, std::sync::atomic::Ordering::SeqCst);
                    return true;
                }
                KeyCode::Char('o') if ctrl => {
                    whole.store(
                        !whole.load(std::sync::atomic::Ordering::SeqCst),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
                _ => {}
            }
            // the question ends when the work is done, or when Esc stopped the wait
            lock(&finished).is_some() || stopped.load(std::sync::atomic::Ordering::SeqCst)
        }
    };
    question(log, p, &body, &mut on_key, Duration::from_millis(16));
    if stopped.load(std::sync::atomic::Ordering::SeqCst) {
        return (false, None);
    }
    let _ = worker.join();
    let result = lock(&box_).take();
    match result {
        Some(Ok(value)) => (true, Some(value)),
        Some(Err(problem)) => {
            log.write(&format!("{problem}\n"));
            (true, None)
        }
        None => (false, None),
    }
}

/// A log line's left margin, as runs: the bar, the dot, the corner and their spaces, with their styles.
type Margin = Vec<(Style, String)>;

/// A log line's text after the margin, character by character with its style: what a wrap has to split.
type Body = Vec<(Style, char)>;

#[cfg(test)]
mod wrap_tests {
    use super::*;

    /// A wrapped message keeps its left margin, and a full stop never lands in the margin's place.
    #[test]
    fn a_wrapped_line_keeps_its_margin_and_breaks_before_no_full_stop() {
        let text = " │ 这是一段很长的中文，用来检查折行的时候句号会不会跑到左边的竖条上面去。还有第二句话，也一样。";
        let mut line = Line::new();
        line.add(" │ ", Style::default());
        line.add(text.trim_start_matches(" │ "), Style::default());
        let rows = line.wrap_cells(24);
        assert!(rows.len() > 2, "the text has to be long enough to wrap");
        for (n, row) in rows.iter().enumerate() {
            let plain = row.text();
            assert!(
                row.width() <= 24,
                "row {n} is {} cells: {plain:?}",
                row.width()
            );
            if n > 0 {
                assert!(
                    plain.starts_with("   "),
                    "row {n} lost the margin: {plain:?}"
                );
                let first = plain.trim_start().chars().next().expect("not empty");
                assert!(!closes(first), "row {n} begins with {first:?}: {plain:?}");
            }
        }
        // The bar is on the first row only, and the text after it is unchanged.
        assert!(rows[0].text().starts_with(" │ "));
        let joined: String = rows
            .iter()
            .map(|r| r.text().trim_start().to_string())
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(
            joined.trim_start_matches('│').trim_start(),
            text.trim_start_matches(" │ ")
        );
    }
}

#[cfg(test)]
mod fuzz_tests {
    use super::*;

    /// Every width the terminal can report, over content that is longer than it: a layout that underflows on a
    /// narrow pane asks for a huge allocation and dies with `capacity overflow` instead of drawing.
    #[test]
    fn no_layout_asks_for_an_impossible_allocation() {
        let long = "这是一条很长的中文消息，用来测试窄窗口下的折行与对齐，句号不应该出现在行首。";
        let rows: Vec<(String, String)> = (0..40)
            .map(|i| (format!("{i:02} {long}"), long.to_string()))
            .collect();
        let shown: Vec<usize> = (0..rows.len()).collect();
        for width in 1..=200usize {
            for height in 1..=10usize {
                let q = Question {
                    title: long,
                    subtitle: long,
                    rows: &rows,
                    typed: None,
                    keys: "x",
                };
                let out = picker_body(&q, &shown, width % shown.len(), width, "hint", height);
                assert!(!out.is_empty(), "width {width} height {height}");
                let mut line = Line::new();
                line.add(" │ ", Style::default());
                line.add(long, Style::default());
                let _ = line.wrap_cells(width);
            }
            for text in [
                format!("| a | b |\n|---|---|\n| {long} | {long} |\n"),
                format!("| 列一 | 列二 | 列三 |\n|:--|:-:|--:|\n| {long} | x | y |\n"),
            ] {
                let _ =
                    crate::tui::markdown::block(&text, width, " │ ", "   ", style::palette("dark"));
            }
            let _ = wrap(long, width);
            let _ = wrap(
                "averylongwordwithoutspacesandmoreandmoreandmoreandmore",
                width,
            );
        }
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;

    /// Every row the screen draws, at every width, with content wider than the pane: the row writer cuts to
    /// `width` cells and pads the rest, and a miscount there asks for an impossible allocation.
    #[test]
    fn no_row_is_drawn_wider_than_the_pane() {
        let p = style::palette("dark");
        let samples = [
            "这是一条很长的中文消息，用来测试窄窗口下的一行，句号不应该出现在行首。",
            "────────────────────────────────────────────────────────────",
            "a",
            "",
        ];
        for width in 0..=120usize {
            for sample in samples {
                let mut line = Line::new();
                line.add(" ● ", Style::fg(p.accent));
                line.add(sample, Style::default());
                line.add("尾", Style::fg(p.dim));
                let mut out: Vec<u8> = Vec::new();
                put_row(&mut out, 0, &line, width);
                assert!(!out.is_empty());
            }
        }
    }

    /// A frame that panics is reported, not fatal: the message is taken once and the session goes on.
    #[test]
    fn a_panicking_frame_is_reported_and_not_fatal() {
        *lock(&PANIC_TEXT) = Some("boom at src/tui/mod.rs:1:1".to_string());
        let why = draw_guarded(&mut || panic!("boom"));
        assert_eq!(why.as_deref(), Some("boom at src/tui/mod.rs:1:1"));
        assert!(lock(&PANIC_TEXT).is_none(), "the message is taken once");
        assert!(
            draw_guarded(&mut || {}).is_none(),
            "a frame that works says nothing"
        );
    }

    /// Search walks one logical source line across its wrapped rows: a phrase whose halves land on different
    /// rows is still found, and both rows carry the mark.
    #[test]
    fn search_finds_a_phrase_across_a_soft_wrap() {
        let p = style::palette("dark");
        let mut log = ScreenLog::new();
        log.rewrap(10);
        log.write("0123456789abcdef");
        assert_eq!(log.count(), 2, "the line wraps into two rows");
        let (which, total) = log.search("89ab", 0);
        assert_eq!((which, total), (1, 1));
        assert_eq!(log.found, Some((0, 8)));
        let view = log.view(10, p);
        let marked = |line: &Line, ch: char| {
            line.parts
                .iter()
                .any(|(st, t)| t.contains(ch) && st.bg.is_some())
        };
        assert!(
            marked(&view[0], '8'),
            "first half is marked: {:?}",
            view[0].parts
        );
        assert!(
            marked(&view[1], 'a'),
            "second half is marked: {:?}",
            view[1].parts
        );
        let (which, total) = log.search("2345", 0);
        assert_eq!((which, total), (1, 1));
        assert_eq!(log.found, Some((0, 2)));
    }

    /// A long log, reshaped at every width: the sources, the marks and the view all have to survive it.
    #[test]
    fn a_log_survives_every_width() {
        let p = style::palette("dark");
        let long = "这是一条很长的中文消息，用来测试折行与标记。";
        let mut log = ScreenLog::new();
        for i in 0..200 {
            log.write(&format!(" ● 第 {i} 条：{long}\n │ 续行：{long}\n"));
        }
        log.marks = (0..40).collect();
        for width in 1..=60usize {
            log.rewrap(width);
            for height in 1..=12usize {
                let view = log.view(height, p);
                assert!(!view.is_empty(), "width {width} height {height}");
            }
        }
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    /// A host with nothing in it: the frame only asks it for a palette, a footer and an activity line.
    struct Idle {
        busy: bool,
        interrupted: bool,
    }
    impl Host for Idle {
        fn busy(&self) -> bool {
            self.busy
        }
        fn palette(&self) -> &'static style::Palette {
            &style::DARK
        }
        fn drain(&mut self, _log: &mut ScreenLog) {}
        fn activity(&mut self, _log: &ScreenLog) -> Vec<Line> {
            Vec::new()
        }
        fn activity_rows(&self) -> usize {
            0
        }
        fn footer_parts(&self) -> (String, Option<f64>, String) {
            ("a-model".into(), None, String::new())
        }
        fn interrupt(&mut self) -> Option<String> {
            self.interrupted = true;
            self.busy = false;
            Some("stopped".into())
        }
        fn on_paste(&mut self, _log: &mut ScreenLog, data: &str) -> String {
            data.to_string()
        }
        fn set_paste(&mut self, _n: usize, body: &str) -> usize {
            body.matches("\n").count() + 1
        }
        fn paste_image(&mut self, _log: &mut ScreenLog) -> Option<String> {
            None
        }
        fn expand_last(&mut self) {}
        fn take_back(&mut self) -> Option<String> {
            None
        }
        fn queued(&self) -> usize {
            0
        }
        fn mouse_capture(&self) -> bool {
            true
        }
        fn expand_pastes(&self, text: &str) -> String {
            text.to_string()
        }
        fn for_history(&self, text: &str) -> String {
            text.to_string()
        }
        fn reflow(&mut self, _width: usize) {}
    }

    /// A frame is one buffer with the synchronized update around it, and the lines inside it — which is what makes
    /// the terminal change the whole screen at once instead of painting it in the pieces a `LineWriter` flushed.
    #[test]
    fn a_frame_is_one_synchronized_write() {
        let tmp = std::env::temp_dir().join(format!("handfree-frame-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: false,
            interrupted: false,
        };
        let mut log = ScreenLog::new();
        // `draw` rewraps the log when the terminal's size differs from the one it was built with; a log that was
        // never wrapped holds no line to show, which is why this depends on `terminal::size` otherwise.
        log.rewrap(80);
        log.write("first line of the log");
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            log,
        );
        area.width = 80;
        area.height = 24;
        let frame = area.frame();
        let text = String::from_utf8(frame.clone()).expect("a frame is text");
        assert!(
            text.starts_with("\x1b[?2026h"),
            "the frame opens a synchronized update: {text:?}"
        );
        assert!(
            text.ends_with("\x1b[?2026l"),
            "and closes it last: {text:?}"
        );
        assert_eq!(
            text.matches("\x1b[?2026h").count(),
            1,
            "one update, not several: {text:?}"
        );
        assert!(
            text.contains("first line of the log"),
            "the log is in the frame"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Only the rows that changed are written: an idle second frame carries the update envelope and nothing else,
    /// and a new log line paints that one row without repainting the line above it.
    #[test]
    fn unchanged_rows_are_not_written_twice() {
        let tmp = std::env::temp_dir().join(format!("handfree-diff-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: false,
            interrupted: false,
        };
        let mut log = ScreenLog::new();
        log.rewrap(80);
        log.write("first line of the log");
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            log,
        );
        area.width = 80;
        area.height = 24;
        let first = String::from_utf8(area.frame()).expect("text frame");
        assert!(first.contains("first line of the log"));
        let second = String::from_utf8(area.frame()).expect("text frame");
        assert!(
            !second.contains("first line of the log"),
            "unchanged row skipped"
        );
        assert!(
            second.len() * 4 < first.len(),
            "diff frame is small: {} vs {}",
            second.len(),
            first.len()
        );
        area.log.write("\nsecond line of the log");
        let third = String::from_utf8(area.frame()).expect("text frame");
        assert!(third.contains("second line of the log"));
        assert!(
            !third.contains("first line of the log"),
            "first row stays skipped"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A picker (or anything else that draws over the screen without the row cache) marks the log dirty, so the
    /// next frame writes every row again even when nothing in the log or input changed. Without this the picker
    /// stayed on screen after Enter/Esc until unrelated output pushed it away.
    #[test]
    fn an_overlay_forces_every_row_to_be_repainted() {
        let tmp = std::env::temp_dir().join(format!("handfree-repaint-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: false,
            interrupted: false,
        };
        let mut log = ScreenLog::new();
        log.rewrap(80);
        log.write("first line of the log");
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            log,
        );
        area.width = 80;
        area.height = 24;
        let first = String::from_utf8(area.frame()).expect("text frame");
        assert!(first.contains("first line of the log"));
        let second = String::from_utf8(area.frame()).expect("text frame");
        assert!(!second.contains("first line of the log"), "idle diff");
        // What `question` does as soon as a picker starts drawing over the screen.
        area.log.repaint = true;
        let third = String::from_utf8(area.frame()).expect("text frame");
        assert!(
            third.contains("first line of the log"),
            "the row under the picker is painted again: {third:?}"
        );
        assert_eq!(
            third.matches("\x1b[?2026h").count(),
            1,
            "still one synchronized update"
        );
        let fourth = String::from_utf8(area.frame()).expect("text frame");
        assert!(
            !fourth.contains("first line of the log"),
            "the flag is consumed: idle frames diff again"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Ctrl-C is a key here, not a signal: it must clear the input and say so. Three spellings reach the handler
    /// depending on the terminal: `c` and `C` with CONTROL, and the bare ETX character.
    #[test]
    fn ctrl_c_clears_the_input_and_says_what_it_did() {
        let tmp = std::env::temp_dir().join(format!("handfree-ctrl-c-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: false,
            interrupted: false,
        };
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            ScreenLog::new(),
        );
        area.width = 80;
        area.height = 24;
        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(area.buffer.text.is_empty());
        // A second press is not a way out: Ctrl-D quits, Ctrl-C never does.
        area.buffer.insert("hello again");
        assert!(area.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(area.buffer.text.is_empty());
        assert!(
            area.done.is_none(),
            "Ctrl-C twice does not leave the program"
        );

        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL)));
        assert!(area.buffer.text.is_empty());

        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(
            KeyCode::Char(char::from(3)),
            KeyModifiers::empty()
        )));
        assert!(area.buffer.text.is_empty());
        assert!(
            area.input_lines()[0].text().contains("Cleared"),
            "the flash is drawn in the empty input: {:?}",
            area.input_lines()[0].text()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ctrl_c_leaves_a_search_and_keeps_the_typed_text() {
        let tmp = std::env::temp_dir().join(format!("handfree-ctrl-f-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: false,
            interrupted: false,
        };
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            ScreenLog::new(),
        );
        area.buffer.insert("keep me");
        area.finding = Some("typing");
        area.find = "needle".into();
        assert!(area.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(area.finding.is_none(), "Ctrl-C leaves the search");
        assert_eq!(area.buffer.text, "keep me", "and does not clear the input");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ctrl_c_stops_the_running_turn_and_keeps_what_is_typed() {
        let tmp = std::env::temp_dir().join(format!("handfree-ctrl-c-busy-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: true,
            interrupted: false,
        };
        {
            let mut area = InputArea::new(
                &mut host,
                Vec::new(),
                FileIndex::new(&tmp),
                crate::inputs::ProjectHistory::new(&tmp, &tmp),
                ScreenLog::new(),
            );
            area.buffer.insert("hello");
            assert!(area.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
            assert_eq!(area.buffer.text, "hello", "what is typed stays");
        }
        assert!(
            host.interrupted,
            "Ctrl-C stops the running turn, as FreeHand's does"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ctrl_d_quits_at_once_even_with_text() {
        let tmp = std::env::temp_dir().join(format!("handfree-ctrl-d-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: true,
            interrupted: false,
        };
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            ScreenLog::new(),
        );
        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)));
        assert!(matches!(area.done, Some(Read::Quit)));
        assert_eq!(area.buffer.text, "hello", "quitting does not edit the text");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn esc_twice_stops_then_clears_the_input() {
        let tmp = std::env::temp_dir().join(format!("handfree-esc-twice-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: true,
            interrupted: false,
        };
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            ScreenLog::new(),
        );
        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty())));
        assert_eq!(
            area.buffer.text, "hello",
            "the first Esc leaves the input alone"
        );
        assert!(area.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty())));
        assert!(area.buffer.text.is_empty(), "the second Esc clears it");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn typing_disarms_an_earlier_double_press() {
        let tmp = std::env::temp_dir().join(format!("handfree-disarm-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut host = Idle {
            busy: false,
            interrupted: false,
        };
        let mut area = InputArea::new(
            &mut host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            ScreenLog::new(),
        );
        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(area.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty())));

        area.buffer.insert("hello");
        assert!(area.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty())));
        assert!(area.last_esc.is_some());
        assert!(area.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::empty())));
        assert!(area.last_esc.is_none(), "typing starts a new action");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    /// The teardown writes its escapes in the order that matters, and each exactly once. The comment on
    /// `restore_terminal` says the order is the part that can be checked without a console — this is that check:
    /// paste events off first (a program that dies with them on breaks the next one), then the mouse, the cursor,
    /// and the alternate screen last, so the shell's own screen is what is left visible.
    #[test]
    fn the_way_out_restores_the_terminal_in_order() {
        let mut out: Vec<u8> = Vec::new();
        restore_terminal(&mut out).expect("writing to a vector cannot fail");
        let text = String::from_utf8(out).expect("the teardown is ASCII");
        let order = [
            "[?5522l", "[?2004l", "[?1006l", "[?1015l", "[?1003l", "[?1002l", "[?1000l", "[?25h",
            "[?1049l", "[2J", "[3J", "[H",
        ];
        let mut last = 0;
        for escape in order {
            assert_eq!(
                text.matches(escape).count(),
                1,
                "{escape} appears once: {text:?}"
            );
            let at = text.find(escape).expect("present");
            assert!(
                at >= last,
                "{escape} comes after the one before it: {text:?}"
            );
            last = at;
        }
    }

    /// The keyboard protocol is paired on Unix, and an inherited one is cleared on Windows, where crossterm's
    /// console backend cannot parse CSI-u. This is the state that made Ctrl-C arrive as `[99;5u` text.
    #[test]
    fn the_keyboard_protocol_is_paired_or_cleared() {
        let mut enter: Vec<u8> = Vec::new();
        let mut leave: Vec<u8> = Vec::new();
        enter_terminal(&mut enter).expect("writing to a vector cannot fail");
        restore_terminal(&mut leave).expect("writing to a vector cannot fail");
        let enter = String::from_utf8(enter).expect("ASCII");
        let leave = String::from_utf8(leave).expect("ASCII");
        #[cfg(unix)]
        {
            assert!(enter.contains("[>1u"), "the protocol is pushed: {enter:?}");
            assert!(leave.contains("[<1u"), "the protocol is popped: {leave:?}");
        }
        #[cfg(windows)]
        {
            for sequence in ["[<1u", "[=0u", "[>4;0m"] {
                assert!(
                    enter.contains(sequence),
                    "{sequence} clears the way in: {enter:?}"
                );
                assert!(
                    leave.contains(sequence),
                    "{sequence} clears the way out: {leave:?}"
                );
            }
        }
        // The keyboard flags are kept per screen: `?1049h` switches to the alternate screen's own (empty)
        // stack, so flags pushed before it are gone for the whole session - Shift+Enter then arrives as a
        // plain Enter and sends. The push must follow the switch, and the pop must come before the way out.
        let pushed = enter.find("[>1u").expect("the protocol is pushed on");
        let alt_in = enter
            .find("[?1049h")
            .expect("the alternate screen is entered");
        assert!(
            pushed > alt_in,
            "the protocol is pushed after the alternate screen is entered: {enter:?}"
        );
        let popped = leave.find("[<1u").expect("the protocol is popped on");
        let alt_out = leave.find("[?1049l").expect("the alternate screen is left");
        assert!(
            popped < alt_out,
            "the protocol is popped before the alternate screen is left: {leave:?}"
        );
    }

    /// The mouse is asked for button motion, and never for all motion: a terminal that reports a pointer moving
    /// with no button held sends nothing this interface uses, and every report costs a frame.
    #[test]
    fn the_mouse_is_asked_for_button_motion_only() {
        let on = String::from_utf8(MOUSE_ON.to_vec()).expect("ASCII");
        for mode in ["[?1000h", "[?1002h", "[?1006h"] {
            assert!(on.contains(mode), "{mode} is asked for: {on:?}");
        }
        for mode in ["[?1003h", "[?1015h"] {
            assert!(!on.contains(mode), "{mode} is not asked for: {on:?}");
        }
    }

    /// Every mode the capture could have set is cleared, so a terminal is never left reporting a mouse it no longer
    /// has a program for.
    #[test]
    fn leaving_clears_every_mouse_mode() {
        let off = String::from_utf8(MOUSE_OFF.to_vec()).expect("ASCII");
        for mode in ["[?1000l", "[?1002l", "[?1003l", "[?1006l", "[?1015l"] {
            assert!(off.contains(mode), "{mode} is cleared: {off:?}");
        }
        // The mouse modes go in the reverse of the order they were set, as the terminal's own inverse commands do.
        let order: Vec<usize> = ["[?1006l", "[?1015l", "[?1003l", "[?1002l", "[?1000l"]
            .iter()
            .map(|m| off.find(m).expect("present"))
            .collect();
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "reverse order: {off:?}"
        );
    }

    /// Entering turns paste events off before anything else, so a terminal that inherited the mode from a program
    /// that died mid-paste is not left handing protocol packets to this one.
    #[test]
    fn the_way_in_turns_paste_events_off_first() {
        let mut out: Vec<u8> = Vec::new();
        enter_terminal(&mut out).expect("writing to a vector cannot fail");
        let text = String::from_utf8(out).expect("the way in is ASCII");
        // Each escape is written as ESC `[`, so the sequence starts one character in.
        let first = text.trim_start_matches(char::from(27u8));
        assert!(first.starts_with("[?5522l"), "{text:?}");
        assert!(
            text.contains("[?2004h"),
            "bracketed paste is enabled: {text:?}"
        );
        assert!(
            text.contains("[?1049h"),
            "the alternate screen is entered: {text:?}"
        );
    }
}

#[cfg(test)]
mod escape_tests {
    use super::*;

    #[test]
    fn control_and_private_sequences_never_reach_the_screen() {
        // BEL, BS and CR have no cell; OSC (clipboard/title), DCS and APC payloads are not text.
        let e = '\u{1b}';
        let st = "\\";
        let line =
            format!("a\u{7}b\u{8}c\rD{e}]52;c;ZXZpbA==\u{7}E{e}Ppayload{e}{st}F{e}_apc{e}{st}G");
        let plain = parse_ansi(&line).text();
        assert_eq!(plain, "abcDEFG");
        assert!(!plain.contains('\u{7}') && !plain.contains('\u{8}') && !plain.contains('\r'));
    }

    #[test]
    fn a_two_character_escape_is_dropped_but_colour_stays() {
        let e = '\u{1b}';
        let parsed = parse_ansi(&format!("{e}(Bnormal {e}[31mred"));
        assert_eq!(parsed.text(), "normal red");
    }
}

#[cfg(test)]
mod editor_tests {
    use super::*;

    #[test]
    fn the_cursor_stays_on_the_line_it_wraps_on() {
        // Eight characters fill the room of a ten-cell row exactly; the cursor stays at its end instead of
        // jumping back to the two-cell prefix.
        let text = "abcdefgh";
        let (rows, row, col) = wrap_input(text, 10, text.len());
        assert_eq!(rows.len(), 1);
        assert_eq!((row, col), (0, 9));
    }

    #[test]
    fn wide_characters_and_the_cursor_agree() {
        let text = "你好世界";
        let (rows, row, col) = wrap_input(text, 10, text.len());
        assert_eq!(rows, vec![(0, text.len())]);
        assert_eq!((row, col), (0, 9));
        let (_, row, col) = wrap_input(text, 10, "你好世".len());
        assert_eq!((row, col), (0, 8));
    }

    #[test]
    fn a_long_input_lays_out_more_rows_than_the_box_shows() {
        let text = "a".repeat(100);
        let (rows, row, _) = wrap_input(&text, 10, text.len());
        assert_eq!(rows.len(), 13);
        assert_eq!(row, 12);
        assert!(rows.len() > MAX_INPUT_ROWS);
    }

    #[test]
    fn a_paste_placeholder_is_never_cut_in_half() {
        let text = format!("{}[Pasted text #1 +3 lines] tail", "a".repeat(6));
        let (rows, _, _) = wrap_input(&text, 30, 0);
        assert_eq!(&text[rows[0].0..rows[0].1], "aaaaaa");
        assert!(text[rows[1].0..rows[1].1].starts_with("[Pasted text #1 +3 lines]"));
    }

    #[test]
    fn up_and_down_move_between_lines_and_keep_the_column() {
        let mut b = InputBuffer::new();
        b.text = "abcdef\nxy\nabcdef".into();
        b.cursor = b.text.len();
        b.up(80);
        assert_eq!(b.cursor, 9);
        b.up(80);
        assert_eq!(b.cursor, 6);
        b.down(80);
        assert_eq!(b.cursor, 9);
        b.down(80);
        assert_eq!(b.cursor, b.text.len());
        b.down(80);
        assert_eq!(b.cursor, b.text.len());
    }

    #[test]
    fn up_at_the_first_line_reports_no_move_so_the_caller_walks_the_history() {
        let mut b = InputBuffer::new();
        b.set_history(vec!["older".into()]);
        b.text = "typed".into();
        b.cursor = 5;
        assert!(!b.up(80), "nothing above the first row");
        assert_eq!(b.text, "typed");
        b.history_up();
        assert_eq!(b.text, "older");
        b.history_down();
        assert_eq!(b.text, "typed");
    }

    #[test]
    fn tabs_and_control_characters_are_normalised_on_insert() {
        let mut b = InputBuffer::new();
        b.insert("a\tb\u{7}");
        assert_eq!(b.text, "a    b");
        assert_eq!(b.cursor, b.text.len());
    }
}

#[cfg(test)]
mod editor_window_tests {
    use super::*;

    #[test]
    fn the_window_follows_the_cursor_to_the_bottom() {
        assert_eq!(window_start(0, 12), 0);
        assert_eq!(window_start(5, 12), 0);
        assert_eq!(window_start(12, 12), 1);
        assert_eq!(window_start(40, 12), 29);
    }

    #[test]
    fn twenty_thousand_characters_are_kept_and_laid_out() {
        let mut b = InputBuffer::new();
        let text = "x".repeat(20_000);
        b.insert(&text);
        assert_eq!(b.text.len(), 20_000);
        assert_eq!(b.cursor, 20_000);
        let (rows, row, _) = wrap_input(&b.text, 80, b.cursor);
        assert!(rows.len() > 200);
        assert_eq!(row, rows.len() - 1);
    }
}

#[cfg(test)]
mod editor_line_tests {
    use super::*;

    #[test]
    fn hard_line_breaks_put_the_cursor_on_the_right_row() {
        let text = "one\ntwo\nthree";
        let (rows, row, col) = wrap_input(text, 80, text.len());
        assert_eq!(rows.len(), 3);
        assert_eq!((row, col), (2, 7));
        let (_, row, col) = wrap_input(text, 80, 4);
        assert_eq!((row, col), (1, 2));
    }

    #[test]
    fn a_wide_character_at_the_edge_moves_to_the_next_row() {
        // room is eight cells; seven "a"s then a two-cell character does not fit, so it starts the next row.
        let text = format!("{}界", "a".repeat(7));
        let (rows, row, _) = wrap_input(&text, 10, text.len());
        assert_eq!(rows.len(), 2);
        assert_eq!(&text[rows[1].0..rows[1].1], "界");
        assert_eq!(row, 1);
    }
}

#[cfg(test)]
mod slash_tests {
    use super::*;

    #[test]
    fn prefix_matches_come_first_and_no_name_repeats() {
        let commands: Vec<(String, String)> = ["/model", "/mcp", "/compact", "/skills", "/model"]
            .iter()
            .map(|c| (c.to_string(), format!("{c} about")))
            .collect();
        let rows = slash_menu(&commands, "/m");
        let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["/model", "/mcp", "/compact"]);
        let rows = slash_menu(&commands, "/");
        assert_eq!(rows.len(), 4, "each name once, in command order");
    }
}

#[cfg(test)]
mod scrollbar_tests {
    use super::*;

    #[test]
    fn dragging_maps_back_to_the_same_row() {
        for total in [50usize, 100, 1_000, 10_000] {
            for shown in [5usize, 10, 30] {
                if total <= shown {
                    continue;
                }
                let len = (shown * shown / total).max(1);
                for at in 0..=shown - len {
                    let offset = offset_for_thumb(total, shown, at);
                    assert_eq!(
                        thumb(total, shown, offset).0,
                        at,
                        "total={total} shown={shown} at={at}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod soft_wrap_tests {
    use super::*;

    #[test]
    fn up_and_down_follow_soft_wrapped_rows() {
        let mut b = InputBuffer::new();
        b.text = "a".repeat(20);
        b.cursor = 20;
        b.up(10); // rows are 8 cells wide after the prompt: [0..8], [8..16], [16..20]
        assert_eq!(b.cursor, 12);
        b.down(10);
        assert_eq!(b.cursor, 20);
        b.up(10);
        b.up(10);
        assert_eq!(b.cursor, 4);
    }
}

#[cfg(test)]
mod input_tests {
    //! What the input box does with keys, pastes and the mouse: a paste typed as key presses, a word an input
    //! method commits at once, and a selection dragged across the text.

    use super::*;

    /// A host that folds pastes as the session does, so the input area's side of the picture is really exercised.
    struct Folding {
        bodies: Vec<String>,
    }

    impl Host for Folding {
        fn busy(&self) -> bool {
            false
        }
        fn palette(&self) -> &'static style::Palette {
            &style::DARK
        }
        fn drain(&mut self, _log: &mut ScreenLog) {}
        fn activity(&mut self, _log: &ScreenLog) -> Vec<Line> {
            Vec::new()
        }
        fn activity_rows(&self) -> usize {
            0
        }
        fn footer_parts(&self) -> (String, Option<f64>, String) {
            ("a-model".into(), None, String::new())
        }
        fn interrupt(&mut self) -> Option<String> {
            None
        }
        fn on_paste(&mut self, _log: &mut ScreenLog, data: &str) -> String {
            if data.trim().ends_with(".png") && data.contains('/') {
                return "[Image #1] ".into();
            }
            if paste_lines(data) > PASTE_FOLD_LINES || data.chars().count() > PASTE_FOLD_CHARS {
                self.bodies.push(data.to_string());
                return format!("{} ", token(self.bodies.len(), data));
            }
            data.to_string()
        }
        fn set_paste(&mut self, n: usize, body: &str) -> usize {
            if let Some(slot) = self.bodies.get_mut(n - 1) {
                *slot = body.to_string();
            }
            paste_lines(body)
        }
        fn paste_image(&mut self, _log: &mut ScreenLog) -> Option<String> {
            None
        }
        fn expand_last(&mut self) {}
        fn take_back(&mut self) -> Option<String> {
            None
        }
        fn queued(&self) -> usize {
            0
        }
        fn mouse_capture(&self) -> bool {
            true
        }
        fn expand_pastes(&self, text: &str) -> String {
            let mut text = text.to_string();
            for (n, body) in self.bodies.iter().enumerate() {
                text = text.replace(&token(n + 1, body), body);
            }
            text
        }
        fn for_history(&self, text: &str) -> String {
            text.to_string()
        }
        fn reflow(&mut self, _width: usize) {}
    }

    /// The placeholder the session would write for slot `n`.
    fn token(n: usize, data: &str) -> String {
        let lines = paste_lines(data);
        if lines > 1 {
            format!("[Pasted text #{n} +{lines} lines]")
        } else {
            format!(
                "[Pasted text #{n} {} characters]",
                data.trim_end().chars().count()
            )
        }
    }

    fn area(host: &mut Folding, log: ScreenLog) -> InputArea<'_> {
        let tmp = std::env::temp_dir().join(format!("handfree-paste-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        InputArea::new(
            host,
            Vec::new(),
            FileIndex::new(&tmp),
            crate::inputs::ProjectHistory::new(&tmp, &tmp),
            log,
        )
    }

    fn typed(area: &mut InputArea, text: &str) {
        for c in text.chars() {
            area.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty()));
        }
    }

    fn enter(area: &mut InputArea) {
        area.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
    }

    /// A terminal's output arrives as one key event per character at machine speed: it becomes one placeholder,
    /// and none of its line breaks sends the message.
    #[test]
    fn a_paste_typed_as_keys_never_sends_and_stays_one_placeholder() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        let block = (0..40)
            .map(|i| format!("line {i}: some command output here"))
            .collect::<Vec<_>>()
            .join("\n");
        typed(&mut area, &block[..400]);
        assert!(
            area.buffer.text.starts_with("[Pasted text #1"),
            "the burst is folded: {:?}",
            area.buffer.text
        );
        assert!(area.done.is_none(), "nothing was sent while pasting");
        assert!(area.buffer.text.len() < 120, "the box holds one token");
        typed(&mut area, &block[400..]);
        enter(&mut area);
        assert!(area.done.is_none(), "a line break of the paste never sends");
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        assert!(area.finish_paste(Instant::now()));
        let expanded = area.host.expand_pastes(&area.buffer.text);
        assert_eq!(
            expanded.trim_end(),
            block.trim_end(),
            "the model gets the paste whole"
        );
    }

    /// A person typing is not a burst, and Enter after it still sends.
    #[test]
    fn typing_slowly_is_not_a_paste() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        for c in "hello".chars() {
            // What a human's keys look like: each one lands after the burst gap.
            area.paste.clear();
            std::thread::sleep(PASTE_BURST_GAP + Duration::from_millis(5));
            area.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty()));
        }
        assert_eq!(area.buffer.text, "hello");
        enter(&mut area);
        assert!(matches!(area.done, Some(Read::Text(ref t)) if t == "hello"));
    }

    /// The newline that ends a paste may arrive in a batch of its own, after the text settled: it is taken, not
    /// sent, and the next Enter sends.
    #[test]
    fn the_newline_after_a_settled_paste_is_taken() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        typed(&mut area, &"x".repeat(PASTE_FOLD_CHARS + 8));
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert!(!area.paste.active(), "the burst is over");
        assert!(area.enter_carry.is_some(), "its trailing newline is taken");
        enter(&mut area);
        assert!(area.done.is_none(), "the trailing newline of the paste");
        std::thread::sleep(PASTE_ENTER_CARRY + Duration::from_millis(20));
        enter(&mut area);
        assert!(area.done.is_some(), "a later Enter is the person sending");
    }

    /// Enter inside a burst is a new line of the paste, not a send.
    #[test]
    fn enter_inside_a_burst_never_sends() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        typed(&mut area, &"a".repeat(PASTE_FOLD_CHARS + 4));
        enter(&mut area);
        assert!(area.done.is_none());
        // Ctrl-J, the carriage return of a pasted line break, grows the body and not the box
        let before = area.buffer.text.clone();
        area.key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert!(area.done.is_none());
        assert_eq!(area.buffer.text, before);
    }

    #[test]
    fn the_slot_of_a_placeholder_is_read() {
        assert_eq!(paste_slot("[Pasted text #7 +12 lines] "), Some(7));
        assert_eq!(paste_slot("[Pasted text #8 4096 characters] "), Some(8));
        assert_eq!(paste_slot("[Image #2] "), None);
        assert_eq!(paste_slot("text"), None);
        assert_eq!(
            pasted_placeholder("[Pasted text #8 4096 characters] tail"),
            Some(32)
        );
    }

    /// Ten kilobytes typed as keys: the box holds one token from the fourth line on, and the model still gets
    /// every byte.
    #[test]
    fn a_ten_kilobyte_paste_stays_one_token_and_arrives_whole() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        let block: String = (0..260)
            .map(|i| format!("row {i:03}: lorem ipsum dolor sit amet, consectetur adipiscing\n"))
            .collect();
        assert!(block.len() > 10_000);
        typed(&mut area, &block);
        assert!(area.done.is_none());
        assert!(
            area.buffer.text.starts_with("[Pasted text #1"),
            "one token, not a wall: {:?}",
            area.buffer.text
        );
        assert!(area.buffer.text.len() < 120);
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert_eq!(
            area.host.expand_pastes(&area.buffer.text).trim_end(),
            block.trim_end()
        );
    }

    /// One long line is called by its characters, not by a line count that would read `+1 lines`.
    #[test]
    fn a_single_long_line_is_folded_as_characters() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        typed(&mut area, &"x".repeat(PASTE_FOLD_CHARS + 50));
        assert!(area.buffer.text.starts_with("[Pasted text #1 "));
        assert!(area.buffer.text.contains(" characters]"));
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert!(area.buffer.text.contains(" characters]"));
    }

    #[test]
    fn a_path_with_a_space_is_quoted_and_plain_ones_are_not() {
        assert_eq!(crate::inputs::quote_path("C:/a/b.png"), "C:/a/b.png");
        assert_eq!(
            crate::inputs::quote_path("C:/a b/c.png"),
            "\"C:/a b/c.png\""
        );
        assert_eq!(
            crate::inputs::quote_path("\"C:/a b/c.png\""),
            "\"C:/a b/c.png\""
        );
    }

    #[test]
    fn a_pasted_file_is_one_short_token_with_its_name() {
        assert_eq!(
            host::file_token(2, "C:/x/report.pdf"),
            "[File #2 report.pdf]"
        );
        let long = format!("C:/x/{}.pdf", "n".repeat(60));
        let token = host::file_token(1, &long);
        assert!(token.starts_with("[File #1 n"));
        assert!(token.ends_with("…]"), "cut short with an ellipsis: {token}");
        let text = "see [File #1 report.pdf] here";
        assert_eq!(placeholders(text), vec![(4, 24)]);
    }

    /// Two batches of one paste: the first, too short to fold, stays as text; the second folds on its own.
    /// Nothing is duplicated, and each batch is what it should be.
    #[test]
    fn each_batch_of_a_split_paste_is_written_once() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        let first = (0..3).map(|i| format!("row {i}")).collect::<Vec<_>>().join(
            "
",
        );
        let rest = (3..40)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        typed(&mut area, &first);
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert_eq!(area.buffer.text, first, "three lines are shown as they are");
        typed(&mut area, &rest);
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert!(
            area.buffer.text.contains("[Pasted text #1"),
            "the second batch is a token of its own: {:?}",
            area.buffer.text
        );
        assert_eq!(
            area.buffer.text.matches("row ").count(),
            3,
            "the first batch once"
        );
    }

    /// A path typed as keys is still a pasted file: the session says what it is, and the path leaves the box.
    #[test]
    fn a_path_typed_as_keys_is_taken_for_what_the_session_says_it_is() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        typed(&mut area, "C:/x/shot.png");
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert_eq!(area.buffer.text, "[Image #1] ");
    }

    /// A paste that became an attachment is finished: a second batch must not attach it a second time.
    #[test]
    fn an_attached_paste_is_not_attached_again_by_a_later_batch() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        typed(&mut area, "C:/x/shot.png");
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert_eq!(area.buffer.text, "[Image #1] ");
        typed(&mut area, "and this is more");
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert_eq!(area.buffer.text, "[Image #1] and this is more");
    }

    /// Whatever the console sends, in whatever order: typing, bursts, Enters and edits, the input must stay a
    /// consistent buffer and never panic. The keys stay away from Ctrl-V: it reads the real clipboard, which is
    /// slow and whatever the machine happens to hold.
    #[test]
    fn a_mix_of_keys_never_panics_and_keeps_the_buffer_consistent() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..1500 {
            let n = next() % 10;
            let key = match n {
                0 => KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
                1 => KeyEvent::new(KeyCode::Backspace, KeyModifiers::empty()),
                2 => KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
                3 => KeyEvent::new(KeyCode::Delete, KeyModifiers::empty()),
                4 => KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                5 => KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
                6 => KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()),
                7 => KeyEvent::new(KeyCode::Left, KeyModifiers::empty()),
                8 => KeyEvent::new(KeyCode::Char('\n'), KeyModifiers::empty()),
                _ => KeyEvent::new(KeyCode::Char('中'), KeyModifiers::empty()),
            };
            area.key(key);
            if step % 97 == 0 {
                area.finish_paste(Instant::now());
            }
            assert!(area.buffer.cursor <= area.buffer.text.len());
            if step % 10 == 0 {
                let _ = area.input_lines();
            }
        }
    }

    /// A token wider than the pane still draws its text: a blank box is a drawing bug, not a wide token.
    #[test]
    fn a_token_wider_than_the_pane_is_still_drawn() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 40;
        area.height = 24;
        area.buffer.insert("[Pasted text #1 4096 characters]");
        let rows = area.input_lines();
        assert!(!rows.is_empty());
        let drawn: String = rows.iter().map(|row| row.text()).collect();
        assert!(drawn.contains("Pasted"), "the token is drawn: {drawn:?}");
    }

    /// A paste the person moves the cursor through is never written twice. The text is in the box as it
    /// arrives, so what they edit around is what stays: the run is not put back at the place it began.
    #[test]
    fn a_paste_the_cursor_moves_through_is_not_written_twice() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        typed(
            &mut area,
            "first line
second line
",
        );
        area.key(KeyEvent::new(KeyCode::Left, KeyModifiers::empty()));
        area.key(KeyEvent::new(KeyCode::Left, KeyModifiers::empty()));
        typed(
            &mut area,
            "third line
fourth line",
        );
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        let text = area.buffer.text.clone();
        for line in ["first line", "second lin", "third line", "fourth lin"] {
            assert_eq!(text.matches(line).count(), 1, "{line} once in {text:?}");
        }
    }

    /// The box draws what it holds: a folded paste is visible in the frame, and so is a long paste's text at
    /// the place the paste began, not a page of blank rows under its trailing newlines.
    #[test]
    fn the_frame_shows_the_paste_and_not_a_blank_box() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        typed(&mut area, &"x".repeat(PASTE_FOLD_CHARS + 40));
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        let frame = String::from_utf8_lossy(&area.frame()).into_owned();
        assert!(
            frame.contains("[Pasted text #1"),
            "the token is on screen: {frame:?}"
        );
    }

    /// A short paste of blank-looking lines still shows the text that was pasted.
    #[test]
    fn a_paste_of_blank_lines_shows_the_text_above_them() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        let text = "first\nsecond\n\n\n\n\n";
        typed(&mut area, text);
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        let frame = String::from_utf8_lossy(&area.frame()).into_owned();
        assert!(
            frame.contains("Pasted text #1") || frame.contains("first"),
            "what was pasted is on screen, not a blank box: {frame:?}"
        );
    }

    /// The exact shape the person saw: a 1508-character paste ending in a newline becomes one token, with the
    /// cursor right after it and no empty row under it.
    #[test]
    fn a_long_single_line_paste_leaves_no_empty_row_under_the_token() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        let text = format!("{}\n", "x".repeat(1507));
        typed(&mut area, &text);
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        assert!(
            area.buffer.text.starts_with("[Pasted text #1"),
            "{:?}",
            area.buffer.text
        );
        assert!(
            !area.buffer.text.ends_with('\n'),
            "no empty row under the token: {:?}",
            area.buffer.text
        );
        assert_eq!(
            area.buffer.cursor,
            area.buffer.text.len(),
            "the cursor is right after the token"
        );
        let (rows, row, _) = area.input_layout();
        assert_eq!(row, 0, "the cursor is on the token's row, not under it");
        assert_eq!(rows.len(), 1);
    }

    /// A console can hand a paste over slower than one burst (a loaded ConPTY, a proxy). A block is still a
    /// block: it folds at its end, and nothing of it is left around the token. Driven without sleeps, so the
    /// test says what the code does and not what a loaded runner's clock does.
    #[test]
    fn a_block_that_arrives_in_pieces_still_folds_and_leaves_no_blank_rows() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        for i in 0..15 {
            // A console types a paste as keys: one character per event, so the first line is already a burst
            // before its line break arrives.
            for c in format!("line {i}: ab").chars() {
                area.type_char_at(c);
            }
            area.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
        }
        std::thread::sleep(PASTE_SETTLE + Duration::from_millis(20));
        area.finish_paste(Instant::now());
        let text = area.buffer.text.clone();
        assert!(text.contains("[Pasted text #1"), "{text:?}");
        assert!(!text.starts_with('\n'), "no blank rows above: {text:?}");
        assert!(!text.ends_with('\n'), "no blank rows below: {text:?}");
        let (rows, _, _) = area.input_layout();
        assert_eq!(rows.len(), 1, "one row: {text:?}");
    }

    /// The screen row a frame draws `needle` on, from the cursor moves the frame writes (1-based in the frame,
    /// 0-based here). What the mouse handler thinks the input covers must be the rows the frame really used.
    fn drawn_row(frame: &str, needle: &str) -> Option<usize> {
        let at = frame.find(needle)?;
        let before = &frame[..at];
        let pat = regex_lite::Regex::new(r"\x1b\[(\d+);1H").ok()?;
        pat.captures_iter(before)
            .last()
            .and_then(|caps| caps.get(1)?.as_str().parse::<usize>().ok())
            .map(|n| n - 1)
    }

    /// The whole path on a full screen: a long log with the box at the bottom, the rows the frame really drew, and
    /// a drag over them that copies. The row a click maps through is the row the box is on - not a second guess
    /// at the layout, which was wrong as soon as the log was short enough for the block to follow it.
    #[test]
    fn a_drag_over_the_drawn_box_copies_on_a_full_screen() {
        let mut host = Folding { bodies: Vec::new() };
        let mut log = ScreenLog::new();
        log.width = 80;
        for i in 0..60 {
            log.write(&format!("line {i}\n"));
        }
        log.rewrap(80);
        let mut area = area(&mut host, log);
        area.width = 80;
        area.height = 24;
        typed(&mut area, "hello world");
        let frame = String::from_utf8_lossy(&area.frame()).into_owned();
        let drawn = drawn_row(&frame, "hello world").expect("the box is on screen");
        let (first, last) = area.input_span();
        assert!(
            first <= drawn && drawn < last,
            "drawn at row {drawn}, the click maps {first}..{last}"
        );
        area.mouse(mouse(MouseEventKind::Down(MouseButton::Left), drawn, 2));
        area.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), drawn, 7));
        area.mouse(mouse(MouseEventKind::Up(MouseButton::Left), drawn, 7));
        assert_eq!(
            area.log.take_copied().as_deref(),
            Some("hello"),
            "the word the drag covered is copied"
        );
    }

    /// A key that comes once the run has gone quiet is the person typing again: it lands after the token instead
    /// of disappearing into a paste body nobody can see. Characters that keep arriving together are still the
    /// paste's own and stay behind the token.
    #[test]
    fn a_key_after_a_fold_is_typed_and_not_swallowed() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        typed(&mut area, &"x".repeat(PASTE_FOLD_CHARS + 8));
        assert!(
            area.buffer.text.starts_with("[Pasted text #1"),
            "the block folded: {:?}",
            area.buffer.text
        );
        // Still inside the settle window, but after a pause no burst can cross.
        std::thread::sleep(PASTE_BURST_GAP + Duration::from_millis(30));
        typed(&mut area, "说");
        assert!(
            area.buffer.text.ends_with("说"),
            "the key is in the box: {:?}",
            area.buffer.text
        );
    }

    /// A character that arrives on the heels of a folded run is still the paste's own: it stays behind the token.
    #[test]
    fn a_character_on_the_heels_of_a_fold_stays_behind_the_token() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        typed(&mut area, &"x".repeat(PASTE_FOLD_CHARS + 8));
        let before = area.buffer.text.clone();
        typed(&mut area, "y");
        assert_eq!(
            area.buffer.text, before,
            "the character belongs to the paste, not to the box"
        );
    }

    /// While Ctrl-F searches, the single search row is where the input's rows would be, and nothing there is a
    /// selectable input: the block stays at the bottom and a click does not copy a search for a sentence.
    #[test]
    fn the_search_row_takes_one_row_and_holds_no_selection() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        typed(&mut area, "hello world");
        area.finding = Some("typing");
        area.find = "hello".into();
        let frame = String::from_utf8_lossy(&area.frame()).into_owned();
        let drawn = drawn_row(&frame, "search: ").expect("the search row is on screen");
        assert_eq!(
            drawn,
            area.input_top() + 1,
            "the search row is where the input's first row was"
        );
        assert_eq!(area.input_span(), (0, 0), "nothing there is selectable");
    }

    /// A row the log does not reach — the cleared space above the box on a short log — is not a selection.
    #[test]
    fn a_press_on_the_cleared_space_selects_nothing() {
        let mut host = Folding { bodies: Vec::new() };
        let mut log = ScreenLog::new();
        log.width = 80;
        log.write("one line\n");
        log.rewrap(80);
        let mut area = area(&mut host, log);
        area.width = 80;
        area.height = 24;
        let frame = String::from_utf8_lossy(&area.frame()).into_owned();
        let drawn = drawn_row(&frame, "one line").expect("the log is on screen");
        let (first, _) = area.input_span();
        assert!(first > drawn + 1, "there are cleared rows between them");
        area.mouse(mouse(MouseEventKind::Down(MouseButton::Left), drawn + 2, 0));
        assert!(area.log.sel.is_none(), "no anchor is set on a blank row");
    }

    /// A short log draws the box higher up the screen; a click there still maps into the text it is drawn on.
    #[test]
    fn a_click_maps_through_the_box_wherever_the_frame_drew_it() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        typed(&mut area, "hello world");
        let frame = String::from_utf8_lossy(&area.frame()).into_owned();
        let drawn = drawn_row(&frame, "hello world").expect("the box is on screen");
        let (first, last) = area.input_span();
        assert!(
            first <= drawn && drawn < last,
            "drawn at row {drawn}, the click maps {first}..{last}"
        );
        area.mouse(mouse(MouseEventKind::Down(MouseButton::Left), drawn, 2));
        area.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), drawn, 13));
        area.mouse(mouse(MouseEventKind::Up(MouseButton::Left), drawn, 13));
        assert_eq!(
            area.log.take_copied().as_deref(),
            Some("hello world"),
            "the whole line is copied"
        );
    }

    fn mouse(kind: MouseEventKind, row: usize, column: usize) -> MouseEvent {
        MouseEvent::new(kind, column as u16, row as u16, KeyModifiers::empty())
    }

    /// An input method commits a word several characters at once, at machine speed: it is written into the box
    /// at once, and the Enter after it is the person sending, not a line break of the "paste".
    #[test]
    fn a_word_from_an_input_method_is_shown_at_once_and_its_enter_sends() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 40;
        area.height = 12;
        typed(&mut area, "你好世界");
        assert_eq!(
            area.buffer.text, "你好世界",
            "the box holds the word the moment it is committed"
        );
        // A person reads what they typed before they press Enter; only a console's paste puts a line break
        // straight after the text.
        std::thread::sleep(PASTE_LINE_GAP + Duration::from_millis(20));
        enter(&mut area);
        assert!(
            area.done.is_some(),
            "Enter after a committed word sends it: {:?}",
            area.buffer.text
        );
    }

    /// A drag across the box copies exactly the characters it covered, as a drag across the log does.
    #[test]
    fn a_drag_in_the_box_copies_what_it_covers() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 40;
        area.height = 12;
        typed(&mut area, "hello world");
        let (first, last) = area.input_span();
        assert!(first < last, "the box has a row: {first}..{last}");
        area.mouse(mouse(MouseEventKind::Down(MouseButton::Left), first, 2));
        area.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), first, 7));
        area.mouse(mouse(MouseEventKind::Up(MouseButton::Left), first, 7));
        assert_eq!(
            area.log.take_copied().as_deref(),
            Some("hello"),
            "the first word is what the drag covered"
        );
        assert_eq!(area.buffer.text, "hello world", "the input is unchanged");
    }

    /// A press without a drag only puts the cursor where it landed: no copy of nothing.
    #[test]
    fn a_click_in_the_box_moves_the_cursor_without_copying() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 40;
        area.height = 12;
        typed(&mut area, "hello world");
        let (first, _) = area.input_span();
        area.mouse(mouse(MouseEventKind::Down(MouseButton::Left), first, 8));
        area.mouse(mouse(MouseEventKind::Up(MouseButton::Left), first, 8));
        assert!(area.log.take_copied().is_none(), "nothing was copied");
        assert_eq!(area.buffer.cursor, 6, "the cursor is after \"hello \"");
        assert!(area.sel.is_none(), "no selection is left behind");
    }

    /// The wheel walks the messages only: a `/command` in the history is stepped over, while ↑ still takes it.
    /// The wheel over the input block walks what the person wrote (newest first, commands skipped), leaves the
    /// log alone, and ↑/↓ walk the history at the first/last row of a one-line input.
    #[test]
    fn the_wheel_over_input_walks_history_and_arrows_follow_it() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 60;
        area.height = 12;
        area.buffer.set_history(vec![
            "newest question".to_string(),
            "/model".to_string(),
            "older question".to_string(),
        ]);
        area.log.offset = 0;
        let row = area.input_top();
        area.mouse(mouse(MouseEventKind::ScrollUp, row, 2));
        assert_eq!(area.buffer.text, "newest question");
        area.mouse(mouse(MouseEventKind::ScrollUp, row, 2));
        assert_eq!(area.buffer.text, "older question");
        assert_eq!(
            area.log.offset, 0,
            "the wheel over the input does not scroll the log"
        );
        area.mouse(mouse(MouseEventKind::ScrollDown, row, 2));
        assert_eq!(area.buffer.text, "newest question");
        area.mouse(mouse(MouseEventKind::ScrollDown, row, 2));
        assert_eq!(area.buffer.text, "", "back to the draft");

        area.key(KeyEvent::new(KeyCode::Up, KeyModifiers::empty()));
        assert_eq!(area.buffer.text, "newest question");
        area.key(KeyEvent::new(KeyCode::Up, KeyModifiers::empty()));
        assert_eq!(area.buffer.text, "/model", "↑ walks every history entry");
        area.key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty()));
        assert_eq!(area.buffer.text, "newest question");
        area.key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty()));
        assert_eq!(area.buffer.text, "");
    }

    #[test]
    fn the_wheel_walks_messages_and_steps_over_commands() {
        let mut b = InputBuffer::new();
        b.set_history(vec![
            "what I asked before".to_string(),
            "/model".to_string(),
            "an older question".to_string(),
            "/help".to_string(),
            "the oldest question".to_string(),
        ]);
        b.history_wheel(1);
        assert_eq!(b.text, "what I asked before");
        b.history_wheel(1);
        assert_eq!(
            b.text, "an older question",
            "the /model between is stepped over"
        );
        b.history_wheel(-1);
        assert_eq!(b.text, "what I asked before");
        b.history_wheel(-1);
        assert_eq!(b.text, "", "a walk down returns to the draft");
        b.history_wheel(1);
        b.history_up();
        assert_eq!(b.text, "/model", "↑ still takes every entry");
    }

    /// A selection over a soft-wrapped line copies the text as it was written: one line, not one per row.
    #[test]
    fn a_selection_over_a_soft_wrap_copies_one_line() {
        let mut log = ScreenLog::new();
        log.write("// a comment long enough to wrap over three rows of the pane\n");
        log.write("second line\n");
        log.rewrap(20);
        log.press(0, 2);
        log.drag(1, 6);
        let text = log.selected();
        assert!(
            !text.contains('\n'),
            "a soft wrap is not a line break: {text:?}"
        );
        assert!(text.starts_with(" a comment long"), "{text:?}");
    }

    /// A block a console hands over slower than a burst still folds the moment it crosses the rule, not at its
    /// end: the token is in the box while most of the block is still on its way, so nothing walks in line by line.
    #[test]
    fn a_slow_block_folds_as_soon_as_it_crosses_the_rule() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        // Twenty lines, each character arriving after the burst gap: a loaded console, never a burst.
        for i in 0..20 {
            for c in format!(
                "line {i}
"
            )
            .chars()
            {
                area.type_char_at(c);
                area.paste.last_at = Instant::now() - Duration::from_millis(35);
            }
            if i == 12 {
                // Past the twelfth line the block has crossed the rule: the token is already the box's text,
                // though the rest of the block is still to come.
                assert!(
                    area.buffer.text.contains("[Pasted text #"),
                    "folded at the crossing, not at the end: {:?}",
                    area.buffer.text
                );
            }
        }
        area.paste.last_at = Instant::now() - Duration::from_millis(500);
        area.finish_paste(Instant::now());
        let text = area.buffer.text.clone();
        assert!(
            text.contains("[Pasted text #1 +20 lines]"),
            "body whole: {text:?}"
        );
        let (rows, _, _) = area.input_layout();
        assert_eq!(rows.len(), 1, "one row, no crawled lines: {text:?}");
    }

    /// A message handed to the session leaves the box empty the moment it is submitted, not one prompt later:
    /// the text was sent, so it must not linger under the cursor for the person to backspace away.
    #[test]
    fn a_sent_message_leaves_the_box_empty() {
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        // What the box holds when a person presses Enter: text typed at human speed, no paste run open.
        area.buffer.restore("hello there", 11);
        enter(&mut area);
        assert!(
            matches!(area.done, Some(Read::Text(ref t)) if t == "hello there"),
            "the message goes to the session"
        );
        assert!(
            area.buffer.text.is_empty(),
            "the box is empty once the message is sent: {:?}",
            area.buffer.text
        );
        assert!(!area.paste.active(), "no paste carry is left behind");
    }

    /// A console hands a pasted line break over as a carriage return as often as a line feed, and Windows hands
    /// a paste over with CR. The block still folds by its lines: counted as breaks, the token appears with the
    /// rest of the text behind it, never as a wall of run-together lines walking down the box.
    #[test]
    fn a_block_pasted_with_carriage_returns_folds() {
        let cr = char::from(13u8);
        let mut host = Folding { bodies: Vec::new() };
        let mut area = area(&mut host, ScreenLog::new());
        area.width = 80;
        area.height = 24;
        for i in 0..30 {
            for c in format!("line {i} some output here").chars() {
                area.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty()));
            }
            area.key(KeyEvent::new(KeyCode::Char(cr), KeyModifiers::empty()));
        }
        area.paste.last_at = Instant::now() - Duration::from_millis(500);
        area.finish_paste(Instant::now());
        let text = area.buffer.text.clone();
        assert!(
            text.contains("[Pasted text #1 +30 lines]"),
            "a CR-newline block folds by its lines: {text:?}"
        );
        assert!(
            text.len() < 80,
            "the box holds the token, not the wall of text: {text:?}"
        );
    }
}
