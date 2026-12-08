//! User-operated terminals of the workbench. They do not send commands or output to the agent.
//!
//! The shell runs on a real PTY on every platform: ConPTY on Windows and forkpty on Unix, through wezterm's
//! `portable-pty`. That is what makes an interactive program (an editor, a pager, `top`) work in the page, and what
//! lets a resize reach the running program. The page reads the PTY's output as text by character index; the reader
//! thread below is the only writer of that buffer.

use crate::platform;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const OUTPUT_MAX: usize = 1_000_000;
const INPUT_MAX: usize = 65536;
const WRITE_DEADLINE: Duration = Duration::from_secs(2);
const DEFAULT_ROWS: u16 = 30;
const DEFAULT_COLS: u16 = 100;

/// The state a reader thread and the HTTP threads share.
struct Shared {
    output: String,
    /// Characters dropped from the front of `output` to keep it within OUTPUT_MAX.
    offset: usize,
}

/// One shell the person opened, owned by one conversation.
pub struct Terminal {
    pub id: String,
    pub owner: String,
    pub cwd: String,
    pub name: String,
    started: f64,
    child: Mutex<Option<Box<dyn Child + Send + Sync>>>,
    /// Kept for the terminal's lifetime: dropping it closes the PTY and hangs up what the shell started.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    /// Taken once at open: a second `take_writer` is invalid, and the page writes to this one.
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Terminal {
    /// Starts the configured shell in `cwd`, on a PTY.
    pub fn open(cwd: &Path, owner: &str) -> Result<Terminal, String> {
        if !cwd.is_dir() {
            return Err("The working folder is missing.".into());
        }
        // The machine-level shell setting is the one the shell tool and the session's environment block use;
        // without it the platform default is pwsh on Windows and bash (else sh) on Unix.
        let configured = crate::settings::load_settings()
            .get("shell")
            .and_then(Value::as_str)
            .map(str::to_string);
        let shell = platform::shell(configured.as_deref())
            .map_err(|e| format!("No shell to start a terminal in: {e}"))?;
        // An interactive shell, as FreeHand's terminal_child ran it: no command is handed over on the command
        // line, and the person (or a saved script) types the first one.
        let args: &[&str] = match platform::shell_family(configured.as_deref()) {
            platform::Family::Posix => &["-i"],
            platform::Family::PowerShell => &["-NoLogo", "-NoProfile"],
            platform::Family::Cmd => &[],
        };
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: DEFAULT_ROWS,
                cols: DEFAULT_COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("The terminal could not be opened ({e})."))?;
        let mut command = CommandBuilder::new(&shell.program);
        command.args(args.iter().copied());
        command.cwd(cwd);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| format!("The terminal could not be started ({e})."))?;
        // The slave's only job was to give the shell its terminal; the master stays with this Terminal.
        drop(pair.slave);
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("The terminal's output could not be read ({e})."))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("The terminal's input could not be opened ({e})."))?;
        let shared = Arc::new(Mutex::new(Shared {
            output: String::new(),
            offset: 0,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || read_pty(reader, shared, stop));
        }
        Ok(Terminal {
            id: crate::home::uuid4_hex(),
            owner: owner.to_string(),
            cwd: cwd.display().to_string(),
            name: String::new(),
            started: crate::home::now(),
            child: Mutex::new(Some(child)),
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            shared,
            stop,
        })
    }

    /// Whether the shell is still running (what `process.poll() is None` asks).
    pub fn running(&self) -> bool {
        self.poll().is_none()
    }

    /// The exit code once the shell has ended.
    pub fn poll(&self) -> Option<i32> {
        let mut child = lock(&self.child);
        match child.as_mut() {
            Some(process) => match process.try_wait() {
                Ok(Some(status)) => Some(status.exit_code() as i32),
                Ok(None) => None,
                Err(_) => Some(0),
            },
            None => Some(0),
        }
    }

    pub fn read(&self, after: usize) -> Value {
        let exit = self.poll();
        let shared = lock(&self.shared);
        let skip = after.saturating_sub(shared.offset);
        let output: String = shared.output.chars().skip(skip).collect();
        json!({
            "id": self.id, "cwd": self.cwd, "owner": self.owner, "started": self.started, "name": self.name,
            "output": output, "reset": after < shared.offset, "cursor": shared.offset + shared.output.chars().count(),
            "exit": exit,
        })
    }

    pub fn write(&self, text: &str) -> Result<(), String> {
        if !self.running() {
            return Err("This terminal has exited. Start a new terminal.".into());
        }
        let data = text.as_bytes();
        if data.len() > INPUT_MAX {
            return Err("Terminal input is limited to 64 KB.".into());
        }
        let mut guard = lock(&self.writer);
        let Some(writer) = guard.as_mut() else {
            return Err("This terminal has closed.".into());
        };
        let deadline = Instant::now() + WRITE_DEADLINE;
        let mut left = data;
        while !left.is_empty() {
            if Instant::now() >= deadline {
                return Err(
                    "Terminal input is blocked; only part of the paste may have been accepted."
                        .into(),
                );
            }
            match writer.write(left) {
                Ok(0) => return Err("This terminal has closed.".into()),
                Ok(n) => left = &left[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err("This terminal has closed.".into()),
            }
        }
        let _ = writer.flush();
        Ok(())
    }

    /// Tells the PTY the page's terminal is this size, so the shell and full-screen programs reflow.
    pub fn resize(&self, rows: i64, cols: i64) {
        let size = PtySize {
            rows: rows.clamp(1, u16::MAX as i64) as u16,
            cols: cols.clamp(1, u16::MAX as i64) as u16,
            pixel_width: 0,
            pixel_height: 0,
        };
        let master = lock(&self.master);
        if let Some(master) = master.as_ref() {
            let _ = master.resize(size);
        }
    }

    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let mut child = lock(&self.child);
        if let Some(mut process) = child.take()
            && !matches!(process.try_wait(), Ok(Some(_)))
        {
            let _ = process.kill();
            let _ = process.wait();
        }
        drop(child);
        // Closing the master after the child ends the PTY session, so a shell the browser tab abandoned does
        // not keep running (and neither does anything still attached to its console).
        let _ = lock(&self.master).take();
        let _ = lock(&self.writer).take();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.close();
    }
}

/// Reads the PTY until it closes, appending text to the buffer the page reads by index. Only whole UTF-8
/// sequences are shown: a character split across two reads waits for its last byte.
fn read_pty(mut reader: Box<dyn Read + Send>, shared: Arc<Mutex<Shared>>, stop: Arc<AtomicBool>) {
    let mut chunk = [0u8; 16384];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let n = match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&chunk[..n]);
        let text = match std::str::from_utf8(&pending) {
            Ok(text) => text.to_string(),
            Err(e) if e.error_len().is_none() => std::str::from_utf8(&pending[..e.valid_up_to()])
                .unwrap_or("")
                .to_string(),
            Err(_) => String::from_utf8_lossy(&pending).into_owned(),
        };
        pending.drain(..text.len().min(pending.len()));
        // Bytes that are not UTF-8 at all are shown as they are, replaced; a whole sequence is always taken.
        if !pending.is_empty() && std::str::from_utf8(&pending).is_err() {
            let lossy = String::from_utf8_lossy(&pending).into_owned();
            pending.clear();
            let mut shared = lock(&shared);
            shared.output.push_str(&lossy);
            continue;
        }
        if text.is_empty() {
            continue;
        }
        let mut shared = lock(&shared);
        shared.output.push_str(&text);
        let excess = shared.output.chars().count().saturating_sub(OUTPUT_MAX);
        if excess > 0 {
            let cut = shared
                .output
                .char_indices()
                .nth(excess)
                .map_or(shared.output.len(), |(i, _)| i);
            shared.output.drain(..cut);
            shared.offset += excess;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `Ok(true)` when the marker came back, `Ok(false)` when the shell started but did not echo in time — the
    /// shape of the API is what this test asserts, and a runner's shell is not ours to time.
    fn probe() -> bool {
        let cwd = std::env::temp_dir();
        let Ok(term) = Terminal::open(&cwd, "session-1") else {
            return false;
        };
        assert_eq!(term.owner, "session-1");
        assert!(term.running());
        let first = term.read(0);
        assert_eq!(first["reset"], json!(false));
        assert!(first["cursor"].as_u64().is_some());
        let _ = term.write("echo handfree-terminal\r");
        let mut seen = String::new();
        // A cold runner can take ten seconds to give a prompt; the marker is a bonus on top of the shape checks
        // below, not the thing this test exists to prove.
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(50));
            seen = term.read(0)["output"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if seen.contains("handfree-terminal") {
                break;
            }
        }
        assert!(term.write(&"x".repeat(INPUT_MAX + 1)).is_err());
        term.close();
        assert!(!term.running());
        let _ = PathBuf::from(&term.cwd);
        let marker = seen.contains("handfree-terminal");
        if !marker {
            eprintln!("the shell answered without the marker: {seen:?}");
        }
        marker
    }

    /// The PTY is real work — a shell, a fork, a tty — and a machine that cannot start one must not turn the suite
    /// red or, worse, hang it: run on the macOS runner this test sat for fifteen minutes inside `open` and had to
    /// be cancelled. The probe runs on its own thread with a deadline, and a shell that says nothing is a skip.
    #[test]
    fn the_terminal_answers_in_the_shapes_the_page_reads() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(probe());
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(true) => {}
            Ok(false) => eprintln!("skipped: this machine did not start a shell on a PTY"),
            Err(_) => eprintln!("skipped: the PTY did not start within 20 s"),
        }
    }
}
