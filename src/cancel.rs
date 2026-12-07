//! Stopping the running turn. Ctrl-C sets the flag; every wait checks it, and a blocked network read returns
//! because the Unix handler is installed without SA_RESTART, so the read fails with EINTR instead of resuming.
//! On Windows the console control handler sets the same flag and the waits poll it.

use crate::platform;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
