//! Running a program and reading what it wrote, the way the modules ported here need it: with a deadline, with the
//! child leading its own process group so a timeout reaches everything it started, and without naming an operating
//! system. The spawning itself goes through the platform layer (`src/platform/`), which is the only place that knows
//! how a process tree is stopped on this system.

use crate::platform;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// What a finished program wrote and how it ended.
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Whether the program ended with a zero exit status.
    pub fn ok(&self) -> bool {
        self.status.success()
    }
}

/// Why a program produced nothing: it was still running when its deadline passed, or it could not be run at all
/// (`Io` with `ErrorKind::NotFound` is the "not installed" case).
#[derive(Debug)]
pub enum RunError {
    Timeout,
    Io(io::Error),
}

/// Runs `command` to the end or to `timeout`, whichever comes first, and returns everything it wrote.
///
/// The child is put in a process group of its own before it starts, so `platform::kill_tree` reaches the whole tree
/// when the deadline passes; without that a server that spawned helpers would leave them behind.
pub fn output(mut command: Command, timeout: Duration) -> Result<Output, RunError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    platform::detach_process_group(&mut command);
    let mut child = command.spawn().map_err(RunError::Io)?;
    // Immediately, before the program has started anything of its own: the job then covers every descendant
    // for the rest of its life. A false answer is not fatal, because kill_tree walks the tree instead.
    platform::contain(&child);
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    // Both pipes are drained in threads of their own, and each hands its bytes over when it reaches the end: a
    // program that writes more than a pipe holds would otherwise block forever while this waits for it to end.
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        let _ = err_tx.send(buf);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                platform::kill_tree(&child);
                let _ = child.wait();
                return Err(RunError::Io(e));
            }
        }
        if Instant::now() >= deadline {
            platform::kill_tree(&child);
            let _ = child.wait();
            return Err(RunError::Timeout);
        }
        thread::sleep(Duration::from_millis(5));
    };
    // The program has ended, but something it started may still hold its pipes: a background process, a server
    // the model was told to leave running. Waiting for the end of those pipes is waiting for a process this call
    // knows nothing about, so what has been read is taken and the readers are given a moment to finish rather
    // than all the time in the world. Joining them instead cost 20 seconds for a command that exits at once,
    // against a deadline of three.
    // The command is over and nothing needs its job any more: drop it so the handle does not stay open for the
    // life of the process. A background process it left behind keeps running, as it does on Unix.
    platform::release_tree(&child);
    let stdout = out_rx.recv_timeout(PIPE_GRACE).unwrap_or_default();
    let stderr = err_rx.recv_timeout(PIPE_GRACE).unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// How long the pipes of a program that has ended are waited for, in case something it started still holds them.
const PIPE_GRACE: Duration = Duration::from_millis(250);

/// What a program wrote, as Python's `encoding="utf-8", errors="replace"` reads it: undecodable bytes become
/// U+FFFD rather than an error, so a diff or a Git message never fails on a file name that is not UTF-8.
pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Python's `s[:n]`: the first `n` characters.
pub fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Python's `s[-n:]`: the last `n` characters, or all of it when it is shorter.
pub fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n {
        return s.to_string();
    }
    s.char_indices()
        .nth(total - n)
        .map_or_else(String::new, |(at, _)| s[at..].to_string())
}

/// Drops every `GIT_*` variable from what `command` passes on, as FreeHand does before it runs Git in a folder
/// somebody chose: a `GIT_DIR` or `GIT_INDEX_FILE` left in the environment would point the command at another
/// repository than the one asked for.
pub fn without_git_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(&key);
        }
    }
}

/// `Path.resolve()`: the real path, with the `\\?\` prefix Windows hands back taken off again (a person, and
/// Python, write `D:\work`, not `\\?\D:\work`), and the part of a path that does not exist yet kept as it is.
pub fn realpath(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return strip_verbatim(path, resolved);
    }
    // Nothing to resolve at the leaf: resolve the deepest part that exists and keep the rest.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut head = path.to_path_buf();
    loop {
        let Some(parent) = head.parent().map(Path::to_path_buf) else {
            return path.to_path_buf();
        };
        let Some(name) = head.file_name().map(|n| n.to_os_string()) else {
            return path.to_path_buf();
        };
        tail.push(name);
        head = parent;
        if let Ok(resolved) = std::fs::canonicalize(&head) {
            let mut out = strip_verbatim(path, resolved);
            for name in tail.iter().rev() {
                out.push(name);
            }
            return out;
        }
    }
}

/// Windows canonical paths start with `\\?\` (and `\\?\UNC\` for a share); Python takes that prefix off again
/// unless the path it was given already had it.
fn strip_verbatim(original: &Path, resolved: PathBuf) -> PathBuf {
    if cfg!(windows)
        && !original.to_string_lossy().starts_with(r"\\?\")
        && let Some(text) = resolved.to_str()
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    resolved
}

/// `os.access(path, os.X_OK)`: on Unix the execute bit of a file that exists; on Windows, which has no execute bit,
/// the file existing at all.
pub fn can_execute(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::raw::c_char;
        let Some(text) = path.to_str() else {
            return false;
        };
        let Ok(c_path) = std::ffi::CString::new(text) else {
            return false;
        };
        unsafe { libc::access(c_path.as_ptr() as *const c_char, libc::X_OK) == 0 }
    }
    #[cfg(windows)]
    {
        path.is_file()
    }
}
