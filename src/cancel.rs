//! Stopping the running turn. Ctrl-C sets the flag; every wait checks it, and a blocked network read returns
//! because the Unix handler is installed without SA_RESTART, so the read fails with EINTR instead of resuming.
//! On Windows the console control handler sets the same flag and the waits poll it.

use crate::platform;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Set while the turn flag is down to a page's Stop button rather than to Ctrl-C. A command that ends the
/// process on Ctrl-C (`tokencode web`) must not end it when someone only stops the turn.
static PAGE_STOP: AtomicBool = AtomicBool::new(false);

/// Set by a signal that means the process is to end, not only the turn: Ctrl-C and SIGTERM.
static TERMINATING: AtomicBool = AtomicBool::new(false);

pub fn install_sigint() {
    platform::install_sigint();
}

pub fn requested() -> bool {
    platform::cancel_requested()
}

/// Asks the running turn to stop, as Ctrl-C does: every wait in the runtime checks the flag, so one call is enough.
/// A session/cancel of the ACP connection uses this; it is not a signal, and nothing is restored afterwards.
pub fn request() {
    platform::request_cancel();
}

/// The page's Stop: asks the running turn to stop, as Ctrl-C does, and remembers that this is not the process
/// ending. `tokencode web` ends on Ctrl-C and on /api/shutdown, never on this.
pub fn request_for_page() {
    PAGE_STOP.store(true, Ordering::SeqCst);
    platform::request_cancel();
}

/// Whether the turn flag is down to a page's Stop.
pub fn page_stop_pending() -> bool {
    PAGE_STOP.load(Ordering::SeqCst)
}

/// Whether a signal has asked the process to end. `tokencode acp` stops serving when it is set, as FreeHand does
/// when its SIGTERM handler interrupts the connection; a `session/cancel` sets only the turn's flag.
pub fn terminating() -> bool {
    TERMINATING.load(Ordering::SeqCst)
}

/// Installs the handler for Ctrl-C and SIGTERM (and for a console that closes, on Windows): both ask the running
/// turn to stop, and both mean the process is to end. `ctrlc` can install a handler only once in a process and
/// cannot take it off again, so this is called once by the command that wants it, and the previous disposition is
/// not restored; an error (a handler is already installed) leaves the flag to whoever installed that one.
pub fn install_termination() {
    fn stop() {
        TERMINATING.store(true, Ordering::SeqCst);
        request();
    }
    let _ = ctrlc::set_handler(stop);
}

pub fn clear() {
    PAGE_STOP.store(false, Ordering::SeqCst);
    platform::clear_cancel();
}

/// Sleeps for `seconds` unless a cancel comes first; returns false when cancelled.
pub fn sleep(seconds: f64) -> bool {
    let until = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    while Instant::now() < until {
        if requested() {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(20)));
    }
    !requested()
}
