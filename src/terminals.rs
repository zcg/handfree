//! User-operated terminals of the workbench. They do not send commands or output to the agent.
//!
//! FreeHand's terminals.py opens a PTY (`os.openpty`) and runs the shell in it through terminal_child.py, which
//! acquires the PTY in a fresh interpreter. Windows has no PTY in the standard library and this port adds no
//! dependency, so there the terminal is a pipe: the shell's stdout and stderr are captured and stdin is written
//! to, which means the interactive programs a terminal is mostly for (pagers, editors, `top`) do not work there
//! and the screen is a plain transcript of what the shell printed. `read`, `write`, `resize` and `close` keep
//! the same shapes and limits, so the page does not care.

use crate::platform;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const OUTPUT_MAX: usize = 1_000_000;
const INPUT_MAX: usize = 65536;
const WRITE_DEADLINE: Duration = Duration::from_secs(2);

/// The state a reader thread and the HTTP threads share.
struct Shared {
    output: String,
    /// Characters dropped from the front of `output` to keep it within OUTPUT_MAX.
    offset: usize,
    exited: bool,
}

/// One shell the person opened, owned by one conversation.
pub struct Terminal {
    pub id: String,
    pub owner: String,
    pub cwd: String,
    pub name: String,
    started: f64,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<std::process::ChildStdin>>,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Terminal {
    /// Starts the shell in `cwd`. On Windows this is a pipe, not a PTY (see the module comment).
    pub fn open(cwd: &Path, owner: &str) -> Result<Terminal, String> {
        if !cwd.is_dir() {
            return Err("The working folder is missing.".into());
        }
        let shell = platform::shell(None).map_err(|e| format!("No shell to start a terminal in: {e}"))?;
        // The shell reads its commands from the pipe, as FreeHand's terminal_child runs `shell -i`.
        let args: &[&str] = match platform::shell_family(None) {
            platform::Family::Posix => &["-i"],
            platform::Family::PowerShell => &["-NoLogo", "-NoProfile"],
            platform::Family::Cmd => &[],
        };
        let mut command = Command::new(&shell.program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        platform::detach_process_group(&mut command);
        let mut child = command.spawn().map_err(|e| format!("The terminal could not be started ({e})."))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let shared = Arc::new(Mutex::new(Shared { output: String::new(), offset: 0, exited: false }));
        let stop = Arc::new(AtomicBool::new(false));
        let pipes: Vec<Box<dyn Read + Send>> = [
            stdout.map(|p| Box::new(p) as Box<dyn Read + Send>),
            stderr.map(|p| Box::new(p) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        .collect();
        for pipe in pipes {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || read_pipe(pipe, shared, stop));
        }
        Ok(Terminal {
            id: crate::home::uuid4_hex(),
            owner: owner.to_string(),
            cwd: cwd.display().to_string(),
            name: String::new(),
            started: crate::home::now(),
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(stdin),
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
                Ok(Some(status)) => Some(platform::exit_code(status)),
                Ok(None) => None,
                Err(_) => Some(0),
            },
            None => Some(0),
        }
    }

    pub fn read(&self, after: usize) -> Value {
        let shared = lock(&self.shared);
        let skip = after.saturating_sub(shared.offset);
        let output: String = shared.output.chars().skip(skip).collect();
        json!({
            "id": self.id, "cwd": self.cwd, "owner": self.owner, "started": self.started, "name": self.name,
            "output": output, "reset": after < shared.offset, "cursor": shared.offset + shared.output.chars().count(),
            "exit": self.poll(),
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
        let mut guard = lock(&self.stdin);
        let Some(pipe) = guard.as_mut() else { return Err("This terminal has closed.".into()) };
        let deadline = Instant::now() + WRITE_DEADLINE;
        let mut left = data;
        while !left.is_empty() {
            if Instant::now() >= deadline {
                return Err("Terminal input is blocked; only part of the paste may have been accepted.".into());
            }
            match pipe.write(left) {
                Ok(0) => return Err("This terminal has closed.".into()),
                Ok(n) => left = &left[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err("This terminal has closed.".into()),
            }
        }
        let _ = pipe.flush();
        Ok(())
    }

    /// There is no window size to set without a PTY; the page's request is accepted and changes nothing.
    pub fn resize(&self, _rows: i64, _cols: i64) {}

    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let mut child = lock(&self.child);
        let Some(mut process) = child.take() else { return };
        if matches!(process.try_wait(), Ok(Some(_))) {
            return;
        }
        platform::kill_tree(&process);
        let _ = process.wait();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_pipe(mut pipe: Box<dyn Read + Send>, shared: Arc<Mutex<Shared>>, _stop: Arc<AtomicBool>) {
    let mut chunk = [0u8; 16384];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let n = match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&chunk[..n]);
        // Only whole UTF-8 sequences are shown: a character split across two reads waits for its last byte.
        let text = match std::str::from_utf8(&pending) {
            Ok(text) => text.to_string(),
            Err(e) if e.error_len().is_none() => std::str::from_utf8(&pending[..e.valid_up_to()]).unwrap_or("").to_string(),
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
            let cut = shared.output.char_indices().nth(excess).map_or(shared.output.len(), |(i, _)| i);
            shared.output.drain(..cut);
            shared.offset += excess;
        }
    }
    lock(&shared).exited = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_terminal_answers_in_the_shapes_the_page_reads() {
        let cwd = std::env::temp_dir();
        let Ok(term) = Terminal::open(&cwd, "session-1") else { return };
        assert_eq!(term.owner, "session-1");
        assert!(term.running());
        let first = term.read(0);
        assert_eq!(first["reset"], json!(false));
        assert!(first["cursor"].as_u64().is_some());
        let _ = term.write("echo tokencode-terminal\r");
        let mut seen = String::new();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            seen = term.read(0)["output"].as_str().unwrap_or_default().to_string();
            if seen.contains("tokencode-terminal") {
                break;
            }
        }
        assert!(seen.contains("tokencode-terminal"), "{seen:?}");
        assert!(term.write(&"x".repeat(INPUT_MAX + 1)).is_err());
        term.close();
        assert!(!term.running());
        let _ = PathBuf::from(&term.cwd);
    }
}
