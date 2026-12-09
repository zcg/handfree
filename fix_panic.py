import pathlib, sys

root = pathlib.Path(r"D:\Projects\FreeHand\TokenCode")

def edit(rel, pairs):
    p = root / rel
    t = p.read_text(encoding="utf-8")
    nl = "\r\n" if "\r\n" in t else "\n"
    for old, new in pairs:
        o, n = old.replace("\n", nl), new.replace("\n", nl)
        if o not in t:
            print("!!", rel, repr(old[:80]))
            sys.exit(1)
        t = t.replace(o, n, 1)
    p.write_text(t, encoding="utf-8", newline="")
    print("ok", rel)

# ---- 1. unwind, so a frame that panics can be caught instead of ending the session ------------------------- #
edit("Cargo.toml", [(
"""strip = true
panic = "abort"
# A subtraction that goes below zero wraps in release""",
"""strip = true
# Unwind, not abort: a panic in one frame of the interface, or in one turn, is caught, reported and let go
# (see `tui::draw_guarded`), because a long session must not die from a character it could not draw. The hard
# exit (Ctrl-C twice) calls `process::exit` and never unwinds, so the quick way out is unchanged.
panic = "unwind"
# A subtraction that goes below zero wraps in release""",
)])

# ---- 2. the hook records the panic; it only tears the screen down when nothing is left to keep --------------- #
edit("src/tui/mod.rs", [(
"""/// No destructor runs on the way out, so the hook writes the restore sequence itself, turns raw mode off and
/// prints the message and location. Every operation is ignored on failure: a panicking hook would lose the
/// original panic.
pub(crate) fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if EXITING.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }""",
"""fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if EXITING.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // A panic inside a live session is reported, not fatal: the frame that could not be drawn is skipped,
        // the turn is ended, and the screen stays as it is. Tearing the alternate screen down here would leave
        // a running interface writing into a terminal that is back in cooked mode.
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
        *PANIC_TEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{what}{where_}"));
        if TUI_LIVE.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }""",
)])

edit("src/tui/mod.rs", [(
"""pub mod host;
pub mod markdown;""",
"""pub mod host;
pub mod markdown;

/// Set while the interface owns the terminal, so a panic is reported without tearing the screen down.
static TUI_LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The last panic's message and location, taken by whatever catches it to say what happened.
static PANIC_TEXT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// What the last caught panic said, for the notice; taken once, since the same panic is not drawn twice.
pub fn last_panic() -> Option<String> {
    PANIC_TEXT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Draws one frame, and a frame that panics is reported instead of ending the session.
///
/// The panic hook leaves the screen alone while `TUI_LIVE` is set, so the terminal is still in raw mode and on
/// the alternate screen when this catches: the notice is drawn by the next frame like any other message.
pub fn draw_guarded(app: &mut impl FnMut()) -> Option<String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(app)) {
        Ok(()) => None,
        Err(_) => last_panic(),
    }
}""",
)])

# ---- 3. the two draws in the main loop are guarded ---------------------------------------------------------- #
edit("src/tui/mod.rs", [(
"""        self.log.offset = 0; // back to the newest output
        self.draw();""",
"""        self.log.offset = 0; // back to the newest output
        if let Some(why) = draw_guarded(&mut || self.draw()) {
            self.flash(&format!("a frame could not be drawn: {why}"), 6.0);
        }""",
)])

edit("src/tui/mod.rs", [(
"""                || self.flashing()
            {
                self.draw();
            }""",
"""                || self.flashing()
            {
                if let Some(why) = draw_guarded(&mut || self.draw()) {
                    self.flash(&format!("a frame could not be drawn: {why}"), 6.0);
                }
            }""",
)])

# ---- 4. a picker's own body is guarded too ------------------------------------------------------------------ #
edit("src/tui/mod.rs", [(
"""        let lines = body();""",
"""        let lines = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            Ok(lines) => lines,
            Err(_) => {
                let why = last_panic().unwrap_or_else(|| "(no message)".into());
                let mut line = Line::new();
                line.add(&format!(" the list could not be drawn: {why}"), Style::default());
                vec![Line::new(), line]
            }
        };""",
)])
print("done")
