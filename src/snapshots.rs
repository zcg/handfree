//! Per-turn snapshots of the working directory, for /undo.
//!
//! Every folder worked in has one private git repository under ~/.freehand/snapshots/, shared by all its sessions: its
//! work tree is the folder, and before every turn the current files are committed there; /undo compares that
//! checkpoint with the files now and restores what the turn changed. A session only keeps the list of its own
//! checkpoints (snapshots.json), so a second session in a folder adds what changed, not another copy of everything.
//! In a git repository the private one borrows the project's object store (objects/info/alternates): files the project
//! has committed are already there and are not stored again. Nothing is ever written
//! to the project's own repository, index or branches. Files the project's .gitignore excludes are not snapshotted (and
//! so not restored). Sessions from before this keep their own <session>/snapshots.git.

use crate::home::{self, FileLock};
use crate::proc::{self, RunError};
use crate::pyjson;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

pub const TIMEOUT_S: u64 = 30;
/// Left out of snapshots: a file larger than this (data, media, archives: rarely what a turn edits, and copying them
/// into every session cost seconds before the first model call and hundreds of megabytes per session), and what
/// can be made again. A file once left out stays out for the session, so undo never mistakes it for a new file.
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Total bytes one turn's changes may add to a snapshot store before the turn is refused without saving a
/// partial checkpoint.
pub const MAX_TURN_BYTES: u64 = 100 * 1024 * 1024;
/// Free disk space a store should keep before it snapshots; maintenance only runs above this plus one turn.
pub const MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;
/// Most checkpoints one session keeps in its own list; older ones are dropped from undo history.
pub const MAX_CHECKPOINTS: usize = 100;
/// Days after the last recorded boundary before a session's checkpoint list is considered idle and empty.
pub const RETENTION_DAYS: i64 = 30;
/// Partial downloads are never staged; Git would otherwise reopen a growing file after the size check.
pub const DOWNLOAD_SUFFIXES: [&str; 3] = [".part", ".crdownload", ".download"];
pub const ALWAYS_LEFT_OUT: [&str; 10] = [
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".DS_Store",
];
/// The project's own .git/config is read by rev-parse here, and core.fsmonitor there would run a command it names.
const GIT: [&str; 5] = [
    "git",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
];
const IDENTITY: [&str; 6] = [
    "-c",
    "user.name=freehand",
    "-c",
    "user.email=freehand@localhost",
    "-c",
    "commit.gpgsign=false",
];

/// Why a checkpoint or an undo could not be done. The message is what the person is shown.
#[derive(Debug, Clone)]
pub struct SnapshotError(pub String);

impl SnapshotError {
    /// A git command that ran past its deadline: another checkpoint may still succeed, so this one is not final.
    pub fn is_timeout(&self) -> bool {
        self.0.starts_with("snapshot took longer than")
    }

    /// The turn was stopped while its checkpoint was being taken; not a failure of the snapshot store.
    pub fn is_cancelled(&self) -> bool {
        self.0 == "cancelled"
    }

    fn cancelled() -> SnapshotError {
        SnapshotError("cancelled".into())
    }
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Someone changed the same lines a turn changed. Nothing was restored; force overwrites `paths`.
#[derive(Debug, Clone)]
pub struct SnapshotConflict {
    pub paths: Vec<String>,
}

impl SnapshotConflict {
    fn new(paths: Vec<String>) -> SnapshotConflict {
        SnapshotConflict { paths }
    }

    /// What the person is told: the paths (ten, then a count) and what happened.
    pub fn message(&self) -> String {
        let mut shown = self
            .paths
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if self.paths.len() > 10 {
            shown.push_str(&format!(" and {} more", self.paths.len() - 10));
        }
        format!(
            "{shown} changed after the agent edited {}, in the same places. Nothing was restored, so those changes are kept.",
            if self.paths.len() > 1 { "them" } else { "it" }
        )
    }
}

impl std::fmt::Display for SnapshotConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// What going back before some checkpoints does to one file.
pub struct Step {
    pub path: String,
    /// "restore" (no one else touched it), "kept" (taken back around someone else's change) or "conflict" (someone
    /// changed the same lines).
    pub how: &'static str,
    pub result: Option<Version>,
    pub source: String,
}

/// A file as a commit has it: nothing, a blob's bytes, or the `(mode, object id)` of a link or a nested repository.
#[derive(Clone, PartialEq, Eq)]
pub enum Version {
    Blob(Vec<u8>),
    Entry(String, String),
}

/// One checkpoint in a session's list (snapshots.json).
#[derive(Clone, Debug)]
pub struct Entry {
    pub commit: String,
    pub label: String,
    pub time: f64,
    pub owner: String,
    pub end: Option<String>,
    pub end_time: Option<f64>,
}

/// A checkpoint taken back: the checkpoint itself, and the files it changed as (path, text).
type Undo = Option<(Entry, Vec<(String, String)>)>;

/// Idle time starts at the last recorded boundary, not at session creation or an undo.
pub fn retained(entries: Vec<Entry>) -> Vec<Entry> {
    if entries.is_empty() {
        return entries;
    }
    let last = entries
        .iter()
        .map(|e| e.end_time.or(Some(e.time)).unwrap_or(0.0))
        .fold(0.0_f64, f64::max);
    if last > 0.0 && last < home::now() - RETENTION_DAYS as f64 * 86400.0 {
        return Vec::new();
    }
    let skip = entries.len().saturating_sub(MAX_CHECKPOINTS);
    entries.into_iter().skip(skip).collect()
}

/// At most one snapshot maintenance sweep a day per home, in the background: remove stale temporary files and
/// compact stores that have not been touched for a day. Never runs in a project repository.
pub fn schedule_gc(git_dir: &Path) {
    let Some(root) = git_dir.parent() else {
        return;
    };
    if root.file_name().and_then(|n| n.to_str()) != Some("snapshots") {
        return;
    }
    let marker = root.join(".last-maintenance");
    if home::mtime(&marker).is_some_and(|t| t > home::now() - 86400.0) {
        return;
    }
    if fs::write(&marker, b"").is_err() {
        return;
    }
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let cutoff = home::now() - 86400.0;
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let repo = entry.path();
            if !repo.is_dir() {
                continue;
            }
            let created = repo.join("workdir");
            if !created.is_file() || home::mtime(&created).is_none_or(|t| t > cutoff) {
                // Still clean stale snapshot index temporaries in an active session's store.
                if let Ok(items) = fs::read_dir(&repo) {
                    for item in items.flatten() {
                        let p = item.path();
                        if p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with('.') && n.ends_with(".tmp"))
                            && home::mtime(&p).is_some_and(|t| t < cutoff)
                        {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
                continue;
            }
            if crate::platform::which("git").is_some() && repo.join("HEAD").exists() {
                let _ = Command::new("git")
                    .arg(format!("--git-dir={}", repo.display()))
                    .args(["gc", "--auto", "--quiet"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    });
}

/// Free space on the file system holding `path`, when the platform can report it.
fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        return Some(st.f_bavail as u64 * st.f_frsize as u64);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free = 0u64;
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        return (ok != 0).then_some(free);
    }
    #[allow(unreachable_code)]
    None
}

/// The folder's snapshot repository, shared by every session that works in it.
pub fn store_for(workdir: &Path) -> PathBuf {
    let root = home::home();
    let resolved = proc::realpath(workdir);
    let key = &home::sha256_hex(resolved.to_string_lossy().as_bytes())[..16];
    let name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "root".to_string());
    root.join("snapshots").join(format!("{name}-{key}"))
}

/// Whether names in *folder* ignore case, as on a Windows drive seen from WSL: a name with a letter is looked up
/// again with its case swapped, and both spellings must reach the same file. The folder's own name speaks for its
/// parent, as a fallback. Written without a platform split, so the rule is compiled and tested everywhere.
fn ignores_case(folder: &Path) -> bool {
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().take(200).map(|e| e.path()).collect();
    paths.push(folder.to_path_buf());
    for path in paths {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_uppercase() {
                    c.to_lowercase().next().unwrap_or(c)
                } else if c.is_lowercase() {
                    c.to_uppercase().next().unwrap_or(c)
                } else {
                    c
                }
            })
            .collect();
        if swapped == name {
            continue;
        }
        let (Ok(own), Ok(other)) = (
            fs::canonicalize(&path),
            fs::canonicalize(path.with_file_name(&swapped)),
        ) else {
            return false;
        };
        return own == other;
    }
    false
}

/// One git at a time in a repository, across threads: every process that works in the folder takes the same lock.
fn process_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub struct Snapshots {
    pub git_dir: PathBuf,
    pub index: PathBuf,
    pub workdir: PathBuf,
    pub disabled: Option<String>,
    /// The commit of the files before, and the paths, after a forced restore replaced someone's changes.
    overwritten: std::cell::RefCell<Option<(String, Vec<String>)>>,
    /// Undo cannot be turned back on in this session (a folder that must not be snapshotted, or no git).
    permanent_disabled: std::cell::Cell<bool>,
    /// Timeouts in a row: two, and this session stops trying.
    consecutive_timeouts: std::cell::Cell<u32>,
    /// Whether the work tree's file system ignores case (a Windows drive in WSL), found once.
    ignore_case: std::cell::Cell<Option<bool>>,
    /// How many files were left out of the snapshots for being too large.
    /// One git at a time in this process as well, re-entered by a nested call.
    held: std::cell::Cell<bool>,
}

impl Snapshots {
    /// The commit of the files before, and the paths, after a forced restore replaced someone's changes.
    pub fn overwritten(&self) -> Option<(String, Vec<String>)> {
        self.overwritten.borrow().clone()
    }

    /// Forgets what a forced restore overwrote, once the person has put their own changes back (put_back): what
    /// was overwritten is then no longer waiting to be put back.
    pub fn forget_overwritten(&self) {
        *self.overwritten.borrow_mut() = None;
    }
}

impl Snapshots {
    pub fn new(session_dir: &Path, workdir: &Path) -> Snapshots {
        // A session from before the shared store keeps its own.
        let own = session_dir.join("snapshots.git");
        let git_dir = if own.join("HEAD").exists() {
            own
        } else {
            store_for(workdir)
        };
        let resolved = proc::realpath(workdir);
        let home_dir = proc::realpath(&home::user_home());
        let at_root = resolved.parent().is_none();
        let disabled = if resolved == home_dir || at_root {
            Some(format!(
                "undo is off when working directly in {}",
                workdir.display()
            ))
        } else {
            None
        };
        let permanent_disabled = disabled.is_some();
        Snapshots {
            git_dir,
            index: session_dir.join("snapshots.json"),
            workdir: workdir.to_path_buf(),
            disabled,
            permanent_disabled: std::cell::Cell::new(permanent_disabled),
            consecutive_timeouts: std::cell::Cell::new(0),
            ignore_case: std::cell::Cell::new(None),
            overwritten: std::cell::RefCell::new(None),
            held: std::cell::Cell::new(false),
        }
    }

    /// One git at a time in the repository: across threads (the process lock) and across processes (a file lock, as
    /// the terminal and the browser may work in the same folder at once). `f` runs inside both.
    fn locked<T, E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E>
    where
        E: From<SnapshotError>,
    {
        // Re-entered from inside a closure (diff -> commit, commit -> ...): the process lock is a plain
        // `std::sync::Mutex`, so taking it again on this thread would deadlock. `held` is only set while the
        // lock is already held by this call.
        if self.held.get() {
            return f();
        }
        let _thread = process_lock();
        fs::create_dir_all(&self.git_dir)
            .map_err(|e| SnapshotError(format!("cannot create {}: {e}", self.git_dir.display())))?;
        let lock = FileLock::acquire(&self.git_dir.join("freehand.lock"), true)
            .ok()
            .flatten();
        if lock.is_some() {
            // Every git call in this repository holds this lock, so an index.lock still here belongs to a git that
            // died. Left alone it makes every later checkpoint fail, and undo stays off for the session.
            let _ = fs::remove_file(self.git_dir.join("index.lock"));
        }
        self.held.set(true);
        let out = f();
        self.held.set(false);
        drop(lock);
        out
    }

    fn git(&self, args: &[&str]) -> Result<String, SnapshotError> {
        self.locked(|| self.git_unlocked(args))
    }

    /// Whether names in the work tree ignore case, found once: an entry with a letter tells (the same file under the
    /// name with its case swapped); the folder's own name speaks for its parent, as a fallback.
    fn ignores_case(&self) -> bool {
        if let Some(found) = self.ignore_case.get() {
            return found;
        }
        let found = ignores_case(&self.workdir);
        self.ignore_case.set(Some(found));
        found
    }

    /// A git command in the private repository; `locked` is false only where the caller holds nothing (the nested
    /// repositories are looked at without the lock, as FreeHand does).
    fn git_unlocked(&self, args: &[&str]) -> Result<String, SnapshotError> {
        let mut command = Command::new(GIT[0]);
        command.args(&GIT[1..]);
        // The repository sits on FreeHand's home file system. Where the work tree ignores case and that one does not
        // (a Windows drive in WSL), git must compare names as the work tree does: otherwise a case-only rename looks
        // like a new file beside the old one, and undo deletes the only copy.
        if self.ignores_case() {
            command.args(["-c", "core.ignorecase=true"]);
        }
        // Snapshot blobs must keep the original bytes, not Git for Windows' global checkout preferences.
        command.args(["-c", "core.autocrlf=false"]);
        command
            .arg(format!("--git-dir={}", self.git_dir.display()))
            .arg(format!("--work-tree={}", self.workdir.display()))
            .args(IDENTITY)
            .args(args)
            .current_dir(&self.workdir);
        proc::without_git_env(&mut command);
        match proc::output(command, Duration::from_secs(TIMEOUT_S)) {
            Ok(out) => {
                if out.ok() {
                    Ok(proc::text(&out.stdout))
                } else {
                    let shown = if out.stderr.is_empty() {
                        proc::text(&out.stdout)
                    } else {
                        proc::text(&out.stderr)
                    };
                    Err(SnapshotError(proc::truncate_chars(shown.trim(), 500)))
                }
            }
            Err(RunError::Timeout) => {
                // The killed git may have left its index.lock behind.
                let _ = fs::remove_file(self.git_dir.join("index.lock"));
                Err(SnapshotError(format!(
                    "snapshot took longer than {TIMEOUT_S}s (too many files?)"
                )))
            }
            Err(RunError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                self.permanent_disabled.set(true);
                Err(SnapshotError("git is not installed".to_string()))
            }
            Err(RunError::Io(e)) => Err(SnapshotError(e.to_string())),
        }
    }

    /// A git command in the folder itself (the project's own repository is only ever read).
    fn git_in(&self, cwd: &Path, args: &[&str]) -> Option<proc::Output> {
        let mut command = Command::new(GIT[0]);
        command.args(&GIT[1..]).args(args).current_dir(cwd);
        proc::without_git_env(&mut command);
        proc::output(command, Duration::from_secs(TIMEOUT_S)).ok()
    }

    /// The session's own checkpoints, oldest first; none when the list is missing or unreadable.
    pub fn entries(&self) -> Vec<Entry> {
        let Some(Value::Array(items)) = home::read_json(&self.index) else {
            return Vec::new();
        };
        let parsed: Vec<Entry> = items
            .iter()
            .filter_map(|item| {
                let commit = item.get("commit")?.as_str()?.to_string();
                Some(Entry {
                    commit,
                    label: item
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    time: item.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                    owner: item
                        .get("owner")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    end: item.get("end").and_then(Value::as_str).map(str::to_string),
                    end_time: item.get("end_time").and_then(Value::as_f64),
                })
            })
            .collect();
        retained(parsed)
    }

    fn save(&self, entries: &[Value]) -> Result<(), SnapshotError> {
        let keep = &entries[entries.len().saturating_sub(MAX_CHECKPOINTS)..];
        let text = format!("{}\n", pyjson::indented(&Value::Array(keep.to_vec())));
        // Through a temporary file: an interrupted write must not leave a truncated index that reads as no
        // checkpoints at all (which silently drops the file history of every turn).
        let name = self
            .index
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "snapshots.json".to_string());
        let tmp = self
            .index
            .with_file_name(format!(".{name}.{}.tmp", std::process::id()));
        let written = fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, &self.index));
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(SnapshotError(format!(
                "cannot write {}: {e}",
                self.index.display()
            )));
        }
        Ok(())
    }

    /// Whether *commit* is still one of this session's checkpoints (an undo drops it).
    pub fn has_checkpoint(&self, commit: &str) -> bool {
        self.entries().iter().any(|e| e.commit == commit)
    }

    /// The message record can outlive the checkpoint after an undo. Treating an unknown commit as "restore
    /// everything since it" would bypass the conflict check and overwrite later edits.
    fn checkpoint_index(&self, commit: &str, entries: &[Entry]) -> Result<usize, SnapshotError> {
        entries
            .iter()
            .position(|e| e.commit == commit)
            .ok_or_else(|| {
                SnapshotError(
                    "That file checkpoint is no longer in this session; only the conversation can go back."
                        .to_string(),
                )
            })
    }

    /// Forget one checkpoint, under the lock so a checkpoint another process adds meanwhile is not lost.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn drop_checkpoint(&self, commit: &str) -> Result<bool, SnapshotError> {
        self.locked(|| {
            let saved = match home::read_json(&self.index) {
                Some(Value::Array(items)) => items,
                _ => Vec::new(),
            };
            let before = saved.len();
            let kept: Vec<Value> = saved
                .into_iter()
                .filter(|e| e.get("commit").and_then(Value::as_str) != Some(commit))
                .collect();
            if kept.len() == before {
                return Ok(false);
            }
            self.save(&kept)?;
            Ok(true)
        })
    }

    /// The on-disk form of the session's list: every entry the file holds, with the fields this module writes
    /// over the ones already there (so a key an interface added survives a rewrite).
    fn entry_values(&self, entries: &[Entry]) -> Vec<Value> {
        let saved = match home::read_json(&self.index) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        entries
            .iter()
            .map(|entry| {
                let mut row = saved
                    .iter()
                    .find(|item| {
                        item.get("commit").and_then(Value::as_str) == Some(entry.commit.as_str())
                    })
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                row.insert("commit".into(), json!(entry.commit));
                row.insert("label".into(), json!(entry.label));
                row.insert("time".into(), json!(entry.time));
                row.insert("owner".into(), json!(entry.owner));
                match &entry.end {
                    Some(end) => {
                        row.insert("end".into(), json!(end));
                        row.insert("end_time".into(), json!(entry.end_time));
                    }
                    None => {
                        row.shift_remove("end");
                        row.shift_remove("end_time");
                    }
                }
                Value::Object(row)
            })
            .collect()
    }

    fn commit(&self, message: &str) -> Result<String, SnapshotError> {
        self.commit_impl(message, true)
    }

    fn commit_impl(&self, message: &str, cancel_aware: bool) -> Result<String, SnapshotError> {
        self.locked(|| {
            if cancel_aware && crate::cancel::requested() {
                return Err(SnapshotError::cancelled());
            }
            if !self.git_dir.join("HEAD").exists() {
                self.git_unlocked(&["init", "-q"])?;
                fs::create_dir_all(self.git_dir.join("info"))
                    .map_err(|e| SnapshotError(e.to_string()))?;
                append_text(
                    &self.git_dir.join("info").join("exclude"),
                    &format!("{}\n", ALWAYS_LEFT_OUT.join("\n")),
                )?;
                fs::write(
                    self.git_dir.join("workdir"),
                    format!("{}\n", proc::realpath(&self.workdir).display()),
                )
                .map_err(|e| SnapshotError(e.to_string()))?;
                self.borrow_objects();
            }
            if free_bytes(&self.git_dir)
                .is_some_and(|free| free < MIN_FREE_BYTES + 2 * MAX_TURN_BYTES)
            {
                return Err(SnapshotError(
                    "Not enough disk space for a file snapshot.".to_string(),
                ));
            }
            // A nested repository with no commit yet cannot be a gitlink, and `add -A` fails on it (which turned undo
            // off). It is skipped only until it has a commit, so the restore check still sees it then.
            let unborn: Vec<String> = self
                .leave_out_large()?
                .into_iter()
                .filter(|p| !p.ends_with('/') || !self.has_commit(p))
                .collect();
            let excluded: Vec<String> = unborn
                .iter()
                .map(|p| format!(":(exclude,literal){}", p.trim_end_matches('/')))
                .collect();
            let mut add: Vec<&str> = vec!["add", "-A", "--", "."];
            add.extend(excluded.iter().map(String::as_str));
            if cancel_aware && crate::cancel::requested() {
                return Err(SnapshotError::cancelled());
            }
            self.git_unlocked(&add)?;
            if cancel_aware && crate::cancel::requested() {
                return Err(SnapshotError::cancelled());
            }
            self.keep_uncommitted()?;
            self.git_unlocked(&[
                "commit",
                "-q",
                "--allow-empty",
                "--no-verify",
                "-m",
                message,
            ])?;
            Ok(self
                .git_unlocked(&["rev-parse", "HEAD"])?
                .trim()
                .to_string())
        })
    }

    /// In a git repository: read the project's objects instead of storing a copy (never written to).
    fn borrow_objects(&self) {
        let Some(out) = self.git_in(&self.workdir, &["rev-parse", "--git-common-dir"]) else {
            return;
        };
        if !out.ok() {
            return;
        }
        let common = proc::text(&out.stdout).trim().to_string();
        if common.is_empty() {
            return;
        }
        let objects = proc::realpath(&self.workdir.join(common)).join("objects");
        if !objects.is_dir() {
            return;
        }
        let mine = proc::realpath(&self.git_dir.join("objects"));
        if proc::realpath(&objects) == mine {
            return;
        }
        let info = self.git_dir.join("objects").join("info");
        if fs::create_dir_all(&info).is_err() {
            return;
        }
        let _ = fs::write(info.join("alternates"), format!("{}\n", objects.display()));
    }

    /// The project's object directory, when the snapshot store borrows it.
    fn project_objects(&self) -> Option<PathBuf> {
        let alternates = self.git_dir.join("objects").join("info").join("alternates");
        let text = fs::read_to_string(alternates).ok()?;
        let objects = PathBuf::from(text.trim());
        objects.is_dir().then_some(objects)
    }

    /// The project's HEAD tree for this folder, when it has a commit.
    fn project_tree(&self) -> Option<String> {
        let out = self.git_in(&self.workdir, &["rev-parse", "--verify", "-q", "HEAD:./"])?;
        out.ok().then(|| proc::text(&out.stdout).trim().to_string())
    }

    fn project_has(&self, oid: &str) -> bool {
        self.git_in(&self.workdir, &["cat-file", "-e", oid])
            .is_some_and(|out| out.ok())
    }

    /// Copy what the checkpoint borrows and the project has not committed: the project's next `git gc` may
    /// delete that. What is in HEAD stays borrowed, as the reflog holds it for 30 days even when the commit
    /// is amended away.
    fn keep_uncommitted(&self) -> Result<(), SnapshotError> {
        if self.project_objects().is_none() {
            return Ok(());
        }
        let staged = self.git_unlocked(&["ls-files", "--stage", "-z"])?;
        let changed: Option<HashSet<String>> = if self.git_dir.join("HEAD").exists() {
            let out = self.git_unlocked(&["diff", "--cached", "--name-only", "-z", "HEAD"])?;
            Some(
                out.split('\0')
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect(),
            )
        } else {
            None
        };
        let mut oids: Vec<String> = Vec::new();
        for row in staged.split('\0') {
            let Some((meta, path)) = row.split_once('\t') else {
                continue;
            };
            if changed.as_ref().is_some_and(|set| !set.contains(path)) {
                continue;
            }
            let mut parts = meta.split(' ');
            let _mode = parts.next();
            let Some(oid) = parts.next() else { continue };
            oids.push(oid.to_string());
        }
        oids.sort();
        oids.dedup();
        let mut borrowed: Vec<String> = oids
            .into_iter()
            .filter(|oid| self.project_has(oid))
            .collect();
        if borrowed.is_empty() {
            return Ok(());
        }
        if let Some(tree) = self.project_tree()
            && let Some(out) = self.git_in(
                &self.workdir,
                &["ls-tree", "-r", "-z", "--full-tree", tree.as_str()],
            )
            && out.ok()
        {
            let in_head: HashSet<String> = proc::text(&out.stdout)
                .split('\0')
                .filter_map(|row| row.split_once('\t'))
                .filter_map(|(meta, _)| meta.split(' ').nth(2).map(str::to_string))
                .collect();
            borrowed.retain(|oid| !in_head.contains(oid));
        }
        self.keep_objects(&borrowed)?;
        Ok(())
    }

    /// Pack copies of `oids` here. `git gc` drops an object the project has too, unless its pack is marked.
    fn keep_objects(&self, oids: &[String]) -> Result<Option<PathBuf>, SnapshotError> {
        if oids.is_empty() {
            return Ok(None);
        }
        let packs = self.git_dir.join("objects").join("pack");
        fs::create_dir_all(&packs).map_err(|e| SnapshotError(e.to_string()))?;
        let mut sorted = oids.to_vec();
        sorted.sort();
        let input: String = sorted.iter().map(|oid| format!("{oid}\n")).collect();
        let base = packs.join("pack");
        let name = self
            .git_with_input(
                &["pack-objects", "-q", base.to_str().unwrap_or("pack")],
                &input,
            )?
            .trim()
            .to_string();
        if name.is_empty() {
            return Ok(None);
        }
        let mark = packs.join(format!("pack-{name}.keep"));
        let _ = fs::write(&mark, b"");
        Ok(Some(mark))
    }

    /// A git command in the private repository with its input on stdin.
    fn git_with_input(&self, args: &[&str], input: &str) -> Result<String, SnapshotError> {
        use std::io::Write;
        let mut command = Command::new(GIT[0]);
        command.args(&GIT[1..]);
        command.args(["-c", "core.autocrlf=false"]);
        command
            .arg(format!("--git-dir={}", self.git_dir.display()))
            .arg(format!("--work-tree={}", self.workdir.display()))
            .args(IDENTITY)
            .args(args)
            .current_dir(&self.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        proc::without_git_env(&mut command);
        let mut child = command.spawn().map_err(|e| SnapshotError(e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| SnapshotError(e.to_string()))?;
        if out.status.success() {
            Ok(proc::text(&out.stdout))
        } else {
            let shown = if out.stderr.is_empty() {
                proc::text(&out.stdout)
            } else {
                proc::text(&out.stderr)
            };
            Err(SnapshotError(proc::truncate_chars(shown.trim(), 500)))
        }
    }

    /// Git deletes the file in place before it finds that it cannot read the one to put there.
    fn check_saved(&self, sources: &BTreeMap<&str, Vec<&str>>) -> Result<(), SnapshotError> {
        let mut lost: Vec<String> = Vec::new();
        for (commit, paths) in sources {
            let wanted: Vec<String> = paths.iter().map(|p| (*p).to_string()).collect();
            let saved = self.tree(commit, &wanted)?;
            for (path, version) in saved {
                if let Version::Entry(mode, oid) = version
                    && mode != "160000"
                    && self.git(&["cat-file", "-e", &oid]).is_err()
                {
                    lost.push(path);
                }
            }
        }
        if !lost.is_empty() {
            let shown = if lost.len() > 10 {
                format!("{} and {} more", lost[..10].join(", "), lost.len() - 10)
            } else {
                lost.join(", ")
            };
            return Err(SnapshotError(format!(
                "Cannot restore {shown}: the saved content is gone, probably because Git cleaned up the project's repository. No files were changed; checkpoints were kept."
            )));
        }
        Ok(())
    }

    /// Whether the nested repository at `path` (a folder of the work tree) has a commit yet.
    fn has_commit(&self, path: &str) -> bool {
        self.git_in(
            &self.workdir.join(path),
            &["rev-parse", "--verify", "-q", "HEAD"],
        )
        .is_some_and(|out| out.ok())
    }

    /// Files not in the snapshots yet that are larger than MAX_FILE_BYTES: excluded for good (see above).
    /// Returns the nested git repositories not in the snapshots yet (listed as "name/").
    fn leave_out_large(&self) -> Result<Vec<String>, SnapshotError> {
        let listing = self.git_unlocked(&[
            "ls-files",
            "--modified",
            "--others",
            "--exclude-standard",
            "-z",
        ])?;
        let (mut big, mut nested, mut temporary, mut bytes) =
            (Vec::new(), Vec::new(), Vec::new(), 0u64);
        for path in listing.split('\0') {
            if path.is_empty() {
                continue;
            }
            if path.ends_with('/') {
                nested.push(path.to_string());
                continue;
            }
            let lower = path.to_lowercase();
            if DOWNLOAD_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
                temporary.push(path.to_string());
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(self.workdir.join(path))
                && meta.file_type().is_file()
            {
                if meta.len() > MAX_FILE_BYTES {
                    big.push(path.to_string());
                } else {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
        if bytes > MAX_TURN_BYTES {
            return Err(SnapshotError(
                "Changes exceed the file snapshot budget (100 MB). No partial checkpoint was saved."
                    .to_string(),
            ));
        }
        if !big.is_empty() {
            let text: String = big.iter().map(|p| format!("/{}\n", literal(p))).collect();
            append_text(&self.git_dir.join("info").join("exclude"), &text)?;
        }
        temporary.extend(nested);
        Ok(temporary)
    }

    /// Record the files as they are before a turn. Returns the commit, or None when undo is unavailable.
    pub fn checkpoint(&mut self, label: &str) -> Option<String> {
        if self.permanent_disabled.get() {
            return None;
        }
        let label = proc::truncate_chars(label, 200);
        if crate::cancel::requested() {
            return None;
        }
        let commit = match self.commit(&format!("before: {label}")) {
            Ok(commit) => commit,
            Err(e) if e.is_cancelled() => return None,
            Err(e) if e.is_timeout() => {
                let n = self.consecutive_timeouts.get() + 1;
                self.consecutive_timeouts.set(n);
                if n >= 2 {
                    self.permanent_disabled.set(true);
                    self.disabled = Some(format!("undo is off for this session: {e}"));
                } else {
                    self.disabled = Some(format!(
                        "undo is off until the next checkpoint succeeds: {e}"
                    ));
                }
                return None;
            }
            Err(e) => {
                self.consecutive_timeouts.set(0);
                let reason = if self.permanent_disabled.get() {
                    "for this session"
                } else {
                    "until the next checkpoint succeeds"
                };
                self.disabled = Some(format!("undo is off {reason}: {e}"));
                return None;
            }
        };
        self.consecutive_timeouts.set(0);
        self.disabled = None;
        let saved = self.locked(|| -> Result<(), SnapshotError> {
            let mut entries = self.entry_values(&self.entries());
            let owner = self
                .index
                .parent()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            entries.push(
                json!({"commit": commit, "label": label, "time": home::now(), "owner": owner}),
            );
            self.save(&entries)
        });
        if let Err(e) = saved {
            self.disabled = Some(format!("undo is off for this session: {e}"));
            return None;
        }
        Some(commit)
    }

    /// Record the end of a turn, so undo cannot claim later edits as that turn's work.
    pub fn finish(&self, commit: &str, end: &str) -> Result<(), SnapshotError> {
        self.locked(|| {
            let mut entries = self.entries();
            for entry in entries.iter_mut().filter(|e| e.commit == commit) {
                entry.end = Some(end.to_string());
                entry.end_time = Some(home::now());
            }
            let rows = self.entry_values(&entries);
            self.save(&rows)
        })?;
        schedule_gc(&self.git_dir);
        Ok(())
    }

    /// What going back before `entries` (oldest first) does to each file they changed. The turns' own edits are
    /// taken back newest first, as `git revert` would, so what changed between and after them stays. Also returns
    /// the commit of the files now. None for older checkpoints without an end boundary.
    pub fn plan(&self, entries: &[Entry]) -> Result<Option<(String, Vec<Step>)>, SnapshotError> {
        if entries.is_empty() || !entries.iter().all(|e| e.end.is_some()) {
            // Older snapshots have no end boundary; their original semantics are retained.
            return Ok(None);
        }
        let (first, last) = (&entries[0], &entries[entries.len() - 1]);
        let end_time = |e: &Entry| e.end_time.unwrap_or(f64::INFINITY);
        // Checkpoints can overlap across processes. A whole-folder snapshot cannot establish authorship then.
        let sessions = self
            .index
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        if let Some(sessions) = sessions {
            for (folder, index) in session_indexes(&sessions) {
                if index == self.index {
                    continue;
                }
                let (Some(others), Some(cfg)) = (
                    home::read_json(&index),
                    home::read_json(&folder.join("config.json")),
                ) else {
                    continue;
                };
                let workdir = cfg
                    .get("workdir")
                    .and_then(Value::as_str)
                    .filter(|w| !w.is_empty())
                    .unwrap_or("/");
                if proc::realpath(Path::new(workdir)) != proc::realpath(&self.workdir) {
                    continue;
                }
                let mine: BTreeSet<&str> = entries.iter().map(|e| e.commit.as_str()).collect();
                let owner = folder
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                for other in others.as_array().into_iter().flatten() {
                    let commit = other
                        .get("commit")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let belongs = other
                        .get("owner")
                        .and_then(Value::as_str)
                        .is_some_and(|o| o == owner);
                    if !belongs || mine.contains(commit) {
                        continue;
                    }
                    let time = other.get("time").and_then(Value::as_f64).unwrap_or(0.0);
                    let other_end = other
                        .get("end_time")
                        .and_then(Value::as_f64)
                        .unwrap_or(f64::INFINITY);
                    if time < end_time(last) && other_end > first.time {
                        return Err(SnapshotError(
                            "Another session overlapped this turn in the same folder. Authorship is ambiguous; review the diff and restore individual changes in Git, or use separate worktrees for parallel work."
                                .to_string(),
                        ));
                    }
                }
            }
        }
        let now = self.commit("before safe restore")?;
        let mut owned: BTreeSet<String> = BTreeSet::new();
        for entry in entries {
            let out = self.git(&[
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                &entry.commit,
                entry.end.as_deref().unwrap_or_default(),
            ])?;
            owned.extend(pairs(&out).into_iter().map(|(_, path)| path));
        }
        let mut commits: Vec<String> = vec![now.clone()];
        for entry in entries {
            commits.push(entry.commit.clone());
            if let Some(end) = &entry.end {
                commits.push(end.clone());
            }
        }
        let mut trees: BTreeMap<String, BTreeMap<String, Version>> = BTreeMap::new();
        for commit in commits {
            let paths: Vec<String> = owned.iter().cloned().collect();
            trees.insert(commit.clone(), self.tree(&commit, &paths)?);
        }
        let mut out = Vec::new();
        for path in &owned {
            let mut result = trees[&now].get(path).cloned();
            let (mut how, mut source) = ("restore", now.clone());
            for entry in entries.iter().rev() {
                let before = trees[&entry.commit].get(path).cloned();
                let end = entry.end.clone().unwrap_or_default();
                let after = trees[&end].get(path).cloned();
                if before == after {
                    continue;
                }
                if result == after {
                    result = before;
                    source = entry.commit.clone();
                    continue;
                }
                match self.merge(result.as_ref(), after.as_ref(), before.as_ref())? {
                    Some(merged) => {
                        result = Some(Version::Blob(merged));
                        how = "kept";
                    }
                    None => {
                        how = "conflict";
                        source = first.commit.clone();
                        result = trees[&source].get(path).cloned();
                        break;
                    }
                }
            }
            let unchanged = result == trees[&now].get(path).cloned()
                || match (&result, trees[&now].get(path)) {
                    (Some(Version::Blob(merged)), current) => {
                        self.text(current)?.as_deref() == Some(merged.as_slice())
                    }
                    _ => false,
                };
            if !unchanged {
                out.push(Step {
                    path: path.clone(),
                    how,
                    result,
                    source,
                });
            }
        }
        Ok(Some((now, out)))
    }

    /// path -> its version in `commit`, for those of `paths` it has.
    fn tree(
        &self,
        commit: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, Version>, SnapshotError> {
        let mut found = BTreeMap::new();
        for chunk in paths.chunks(200) {
            let mut args: Vec<&str> = vec!["ls-tree", "-r", "-z", "--full-tree", commit, "--"];
            args.extend(chunk.iter().map(String::as_str));
            for row in self.git(&args)?.split('\0') {
                let Some((meta, path)) = row.split_once('\t') else {
                    continue;
                };
                let Some((mode, oid)) = meta.split_once(' ') else {
                    continue;
                };
                if paths.iter().any(|p| p == path) {
                    found.insert(
                        path.to_string(),
                        Version::Entry(mode.to_string(), oid.to_string()),
                    );
                }
            }
        }
        Ok(found)
    }

    fn blob(&self, oid: &str) -> Result<Vec<u8>, SnapshotError> {
        let mut command = Command::new(GIT[0]);
        command
            .args(&GIT[1..])
            .arg(format!("--git-dir={}", self.git_dir.display()))
            .args(["cat-file", "blob", oid]);
        proc::without_git_env(&mut command);
        match proc::output(command, Duration::from_secs(TIMEOUT_S)) {
            Ok(out) if out.ok() => Ok(out.stdout),
            Ok(out) => Err(SnapshotError(proc::truncate_chars(
                proc::text(&out.stderr).trim(),
                500,
            ))),
            Err(RunError::Timeout) => {
                // The killed git may have left its index.lock behind.
                let _ = fs::remove_file(self.git_dir.join("index.lock"));
                Err(SnapshotError(format!(
                    "snapshot took longer than {TIMEOUT_S}s (too many files?)"
                )))
            }
            Err(RunError::Io(e)) => Err(SnapshotError(e.to_string())),
        }
    }

    /// A version's bytes when lines can be merged: not absent, binary, a link or a nested repository.
    fn text(&self, version: Option<&Version>) -> Result<Option<Vec<u8>>, SnapshotError> {
        let bytes = match version {
            Some(Version::Blob(bytes)) => Some(bytes.clone()),
            Some(Version::Entry(mode, oid)) if mode == "100644" || mode == "100755" => {
                Some(self.blob(oid)?)
            }
            Some(Version::Entry(_, _)) | None => None,
        };
        Ok(bytes.filter(|b| !b.contains(&0)))
    }

    /// `ours` with the change from `base` to `theirs` applied, or None when they overlap.
    fn merge(
        &self,
        ours: Option<&Version>,
        base: Option<&Version>,
        theirs: Option<&Version>,
    ) -> Result<Option<Vec<u8>>, SnapshotError> {
        let (Some(ours), Some(base), Some(theirs)) =
            (self.text(ours)?, self.text(base)?, self.text(theirs)?)
        else {
            return Ok(None);
        };
        let dir = std::env::temp_dir().join(format!(
            "freehand-merge-{}-{}",
            std::process::id(),
            home::random_hex(6)
        ));
        if fs::create_dir_all(&dir).is_err() {
            return Ok(None);
        }
        let mut names = Vec::new();
        for (name, data) in [
            ("current", &ours),
            ("turn-end", &base),
            ("turn-start", &theirs),
        ] {
            let path = dir.join(name);
            if fs::write(&path, data).is_err() {
                let _ = fs::remove_dir_all(&dir);
                return Ok(None);
            }
            names.push(path);
        }
        let mut command = Command::new(GIT[0]);
        command
            .args(&GIT[1..])
            .arg("merge-file")
            .arg("-p")
            .args(&names);
        let merged = proc::output(command, Duration::from_secs(TIMEOUT_S))
            .ok()
            .filter(|out| out.ok())
            .map(|out| out.stdout);
        let _ = fs::remove_dir_all(&dir);
        Ok(merged)
    }

    /// (status, path) for every file that differs between `commit` and the files now: A added, M modified,
    /// D deleted since the checkpoint.
    pub fn changes_since(&self, commit: &str) -> Result<Vec<(String, String)>, SnapshotError> {
        let now = self.commit("now")?;
        let out = self.git(&["diff", "--name-status", "--no-renames", "-z", commit, &now])?;
        Ok(pairs(&out))
    }

    /// What changed between `commit` and `to` (the files now when None): each file with its status and line
    /// counts, and the unified diff (cut at `max_chars`). `path` narrows it to a file or a folder.
    pub fn diff(
        &self,
        commit: &str,
        to: Option<&str>,
        max_chars: usize,
        path: &str,
        paths: Option<&[String]>,
    ) -> Result<Value, SnapshotError> {
        let literals: Vec<String> = paths
            .map(|p| p.iter().map(|p| format!(":(literal){p}")).collect())
            .unwrap_or_default();
        let spec: Vec<&str> = if !path.is_empty() {
            vec!["--", path]
        } else {
            literals.iter().map(String::as_str).collect()
        };
        self.locked(|| {
            let now = match to {
                Some(to) => to.to_string(),
                None => self.commit_impl("now", false)?,
            };
            let mut args: Vec<&str> =
                vec!["diff", "--name-status", "--no-renames", "-z", commit, &now];
            args.extend(spec.iter().copied());
            let mut status: BTreeMap<String, String> = BTreeMap::new();
            for (state, name) in pairs(&self.git_unlocked(&args)?) {
                status.insert(name, state);
            }
            let mut numstat: Vec<&str> =
                vec!["diff", "--numstat", "--no-renames", "-z", commit, &now];
            numstat.extend(spec.iter().copied());
            let mut files = Vec::new();
            for row in self.git_unlocked(&numstat)?.split('\0') {
                let mut parts = row.splitn(3, '\t');
                let (Some(added), Some(deleted), Some(name)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                files.push(json!({
                    "path": name,
                    "status": status.get(name).cloned().unwrap_or_else(|| "M".to_string()),
                    "binary": added == "-",
                    "added": added.parse::<i64>().unwrap_or(0),
                    "deleted": deleted.parse::<i64>().unwrap_or(0),
                }));
            }
            let patch = if max_chars > 0 {
                let mut args: Vec<&str> = vec![
                    "diff",
                    "--no-renames",
                    "--no-color",
                    "--no-ext-diff",
                    "--unified=3",
                    commit,
                    &now,
                ];
                args.extend(spec.iter().copied());
                self.git_unlocked(&args)?
            } else {
                String::new()
            };
            let cut = patch.chars().count() > max_chars;
            Ok(json!({
                "commit": commit,
                "to": now,
                "files": files,
                "patch": proc::truncate_chars(&patch, max_chars),
                "cut": cut,
            }))
        })
    }

    /// Take back the last turn's edits and drop its checkpoint. Returns (checkpoint, changes), or None.
    pub fn undo(&mut self, require_end: bool, force: bool) -> Result<Undo, UndoError> {
        self.locked(|| -> Result<Undo, UndoError> {
            let entries = self.entries();
            let Some(last) = entries.last().cloned() else {
                return Ok(None);
            };
            let kept = self.entry_values(&entries[..entries.len() - 1]);
            let planned = self.plan(std::slice::from_ref(&last))?;
            if require_end && planned.is_none() {
                return Err(UndoError::Snapshot(SnapshotError(
                    "This checkpoint has no recorded turn end. Its authorship cannot be established; inspect the diff and restore individual files in Git instead."
                        .to_string(),
                )));
            }
            let changes = match planned {
                Some((now, steps)) => self.apply(&now, &steps, force)?,
                None => self.restore(&last.commit, None)?,
            };
            self.save(&kept)?;
            Ok(Some((last, changes)))
        })
    }

    /// What rewinding to `commit` would do to each file, without doing it: its status and line counts, and
    /// whether someone else's change in it is "kept" or in "conflict" with the turns' own edits.
    pub fn preview_restore_to(&self, commit: &str) -> Result<Vec<Value>, SnapshotError> {
        self.locked(|| {
            let entries = self.entries();
            let at = self.checkpoint_index(commit, &entries)?;
            let Some((now, steps)) = self.plan(&entries[at..])? else {
                return Err(SnapshotError("These checkpoints have no recorded turn end. Use Git to restore reviewed files.".to_string()));
            };
            let paths: Vec<String> = steps.iter().map(|s| s.path.clone()).collect();
            let current = self.tree(&now, &paths)?;
            let changes: Vec<(String, String)> = steps.iter().map(|s| (status(current.get(&s.path), s.result.as_ref()), s.path.clone())).collect();
            self.check_restore(&changes)?;
            let mut stats: BTreeMap<String, Value> = BTreeMap::new();
            let sources: BTreeSet<&String> = steps.iter().filter(|s| !matches!(s.result, Some(Version::Blob(_)))).map(|s| &s.source).collect();
            for source in sources {
                let paths: Vec<String> = steps.iter().filter(|s| &s.source == source && !matches!(s.result, Some(Version::Blob(_)))).map(|s| s.path.clone()).collect();
                for file in self.diff(&now, Some(source), 0, "", Some(&paths))?["files"].as_array().into_iter().flatten() {
                    if let Some(path) = file.get("path").and_then(Value::as_str) {
                        stats.insert(path.to_string(), file.clone());
                    }
                }
            }
            let mut files = Vec::new();
            for step in &steps {
                let mut row = json!({
                    "path": step.path,
                    "status": status(current.get(&step.path), step.result.as_ref()),
                    "kept": step.how == "kept",
                    "conflict": step.how == "conflict",
                    "binary": false,
                    "added": 0,
                    "deleted": 0,
                });
                match &step.result {
                    Some(Version::Blob(bytes)) => {
                        let old = self.text(current.get(&step.path))?.unwrap_or_default();
                        let (added, deleted) = counts(&old, bytes).unzip();
                        row["added"] = added.map_or(Value::Null, |n| json!(n));
                        row["deleted"] = deleted.map_or(Value::Null, |n| json!(n));
                    }
                    _ => {
                        if let Some(file) = stats.get(&step.path) {
                            for key in ["binary", "added", "deleted"] {
                                row[key] = file.get(key).cloned().unwrap_or(Value::Null);
                            }
                        }
                    }
                }
                files.push(row);
            }
            Ok(files)
        })
    }

    /// Rewind: take back the edits of the turns from `commit` on, which and the later checkpoints are dropped.
    /// A change someone else made to the same lines stops it (SnapshotConflict) unless `force`; the files as they
    /// were are then in `overwritten` for restore_paths().
    pub fn restore_to(
        &self,
        commit: &str,
        require_end: bool,
        force: bool,
    ) -> Result<Vec<(String, String)>, UndoError> {
        self.locked(|| -> Result<Vec<(String, String)>, UndoError> {
            let entries = self.entries();
            let at = self.checkpoint_index(commit, &entries)?;
            let kept = self.entry_values(&entries[..at]);
            let planned = self.plan(&entries[at..])?;
            if require_end && planned.is_none() {
                return Err(UndoError::Snapshot(SnapshotError(
                    "These checkpoints have no recorded turn end. Use Git to restore reviewed files.".to_string(),
                )));
            }
            let changes = match planned {
                Some((now, steps)) => self.apply(&now, &steps, force)?,
                None => self.restore(commit, None)?,
            };
            self.save(&kept)?;
            Ok(changes)
        })
    }

    fn apply(
        &self,
        now: &str,
        steps: &[Step],
        force: bool,
    ) -> Result<Vec<(String, String)>, UndoError> {
        let conflicts: Vec<String> = steps
            .iter()
            .filter(|s| s.how == "conflict")
            .map(|s| s.path.clone())
            .collect();
        if !conflicts.is_empty() && !force {
            return Err(UndoError::Conflict(SnapshotConflict::new(conflicts)));
        }
        let paths: Vec<String> = steps.iter().map(|s| s.path.clone()).collect();
        let current = self.tree(now, &paths)?;
        let changes: Vec<(String, String)> = steps
            .iter()
            .map(|s| {
                (
                    status(current.get(&s.path), s.result.as_ref()),
                    s.path.clone(),
                )
            })
            .collect();
        self.check_restore(&changes)?;
        let mut by_source: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for step in steps {
            match &step.result {
                None => self.remove(&step.path)?,
                Some(Version::Blob(bytes)) => {
                    self.clear_dir(&step.path)?;
                    let target = self.workdir.join(&step.path);
                    crate::safepath::write_bytes(&self.workdir, &target, bytes).map_err(|e| {
                        SnapshotError(format!("cannot write {}: {e}", target.display()))
                    })?;
                }
                Some(Version::Entry(_, _)) => {
                    self.clear_dir(&step.path)?;
                    by_source
                        .entry(step.source.as_str())
                        .or_default()
                        .push(step.path.as_str());
                }
            }
        }
        self.check_saved(&by_source)?;
        for (source, paths) in by_source {
            for chunk in paths.chunks(200) {
                // `:(literal)` before every path: git reads a name with `*` or `?` in it as a glob, and would then
                // check out (and so overwrite) files the turn never touched.
                let mut args: Vec<String> = vec!["checkout".into(), source.into(), "--".into()];
                args.extend(chunk.iter().map(|p| format!(":(literal){p}")));
                self.git_unlocked(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
            }
        }
        // The files as they were, should the person want back what the overwrite replaced.
        *self.overwritten.borrow_mut() =
            (!conflicts.is_empty()).then(|| (now.to_string(), conflicts));
        Ok(changes)
    }

    /// Put back only `paths`, of the files that changed since `commit`; the checkpoint stays.
    pub fn restore_paths(
        &self,
        commit: &str,
        paths: &[String],
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        let wanted: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        self.locked(|| {
            let all = self.changes_since(commit)?;
            let changes: Vec<(String, String)> = all
                .into_iter()
                .filter(|(_, path)| wanted.contains(path.as_str()))
                .collect();
            self.restore(commit, Some(changes))
        })
    }

    /// Put back every file that changed since `commit`. Returns those changes.
    pub fn restore(
        &self,
        commit: &str,
        changes: Option<Vec<(String, String)>>,
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        self.locked(|| {
            let changes = match changes {
                Some(changes) => changes,
                None => self.changes_since(commit)?,
            };
            self.check_restore(&changes)?;
            let mut sources: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            sources.insert(commit, changes.iter().filter(|(state, _)| state != "A").map(|(_, path)| path.as_str()).collect());
            self.check_saved(&sources)?;
            let mut to_checkout: Vec<&str> = Vec::new();
            for (state, path) in &changes {
                if state == "A" {
                    self.remove(path)?;
                } else {
                    self.clear_dir(path)?;
                    to_checkout.push(path);
                }
            }
            for chunk in to_checkout.chunks(200) {
                // `:(literal)` again: a name git reads as a glob would put back files the rewind never touched.
                let mut args: Vec<String> = vec!["checkout".into(), commit.into(), "--".into()];
                args.extend(chunk.iter().map(|p| format!(":(literal){p}")));
                self.git_unlocked(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
            }
            Ok(changes)
        })
    }

    /// Gitlinks save commit IDs, not the repositories that a directory replacement would erase.
    fn check_restore(&self, changes: &[(String, String)]) -> Result<(), SnapshotError> {
        let check = |directory: &Path| -> Result<(), SnapshotError> {
            let dot_git = directory.join(".git");
            if fs::symlink_metadata(&dot_git).is_err() {
                return Ok(());
            }
            let path = directory
                .strip_prefix(&self.workdir)
                .unwrap_or(directory)
                .to_string_lossy()
                .replace('\\', "/");
            Err(SnapshotError(format!(
                "Cannot restore files: nested Git repository at {path}. The checkpoint does not contain its files or history. No files were changed; checkpoints were kept. Restore other files individually or use Git for this repository."
            )))
        };
        let mut checked: BTreeSet<PathBuf> = BTreeSet::new();
        let mut walk = || -> Result<(), UndoError> {
            for (_, path) in changes {
                let target = self.workdir.join(path);
                // Every path is checked before anything changes: a link on the way would carry the restore out of
                // the working folder, so the whole restore is refused rather than done in part.
                if crate::safepath::check_within(&self.workdir, &target, false).is_err() {
                    return Err(SnapshotError(format!(
                        "Cannot restore files: {path} is reached through a link or lies outside {}. No files were changed; checkpoints were kept.",
                        self.workdir.display()
                    ))
                    .into());
                }
                // Old file paths can now be inside a repository, even when that repository is not selected.
                for parent in target.ancestors().skip(1) {
                    if parent == self.workdir || checked.contains(parent) {
                        break;
                    }
                    check(parent)?;
                    checked.insert(parent.to_path_buf());
                }
                let is_dir = fs::metadata(&target).map(|m| m.is_dir()).unwrap_or(false);
                if is_dir
                    && !fs::symlink_metadata(&target)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
                {
                    // Do not follow links: removing a link does not remove the repository it points to.
                    for directory in walk_dirs(&target) {
                        check(&directory)?;
                    }
                }
            }
            Ok(())
        };
        walk().map_err(|e: UndoError| match e {
            UndoError::Snapshot(e) if e.0.starts_with("Cannot restore files") => e,
            other => SnapshotError(format!(
                "Cannot check restore paths: {other}. No files were changed; checkpoints were kept."
            )),
        })
    }

    fn remove(&self, path: &str) -> Result<(), SnapshotError> {
        let target = self.workdir.join(path);
        crate::safepath::remove(&self.workdir, &target)
            .map_err(|e| SnapshotError(format!("cannot remove {}: {e}", target.display())))?;
        // A folder the restored path was the last file of goes too.
        let mut parent = target.parent().map(Path::to_path_buf);
        while let Some(dir) = parent {
            if dir == self.workdir || dir.is_symlink() || !dir.is_dir() {
                break;
            }
            let empty = fs::read_dir(&dir)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
            if !empty || fs::remove_dir(&dir).is_err() {
                break;
            }
            parent = dir.parent().map(Path::to_path_buf);
        }
        Ok(())
    }

    fn clear_dir(&self, path: &str) -> Result<(), SnapshotError> {
        let target = self.workdir.join(path);
        if fs::symlink_metadata(&target)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false)
        {
            crate::safepath::remove(&self.workdir, &target)
                .map_err(|e| SnapshotError(format!("cannot remove {}: {e}", target.display())))?;
        }
        Ok(())
    }
}

/// What an undo or a rewind could not do.
#[derive(Debug, Clone)]
pub enum UndoError {
    Snapshot(SnapshotError),
    Conflict(SnapshotConflict),
}

impl From<SnapshotError> for UndoError {
    fn from(e: SnapshotError) -> UndoError {
        UndoError::Snapshot(e)
    }
}

impl From<UndoError> for SnapshotError {
    fn from(e: UndoError) -> SnapshotError {
        match e {
            UndoError::Snapshot(e) => e,
            UndoError::Conflict(c) => SnapshotError(c.message()),
        }
    }
}

impl std::fmt::Display for UndoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UndoError::Snapshot(e) => e.fmt(f),
            UndoError::Conflict(c) => c.fmt(f),
        }
    }
}

/// As changes_since() says it: A (the file is there now, and goes), D (it is not, and comes back), M.
fn status(now: Option<&Version>, result: Option<&Version>) -> String {
    if now.is_none() {
        "D".to_string()
    } else if result.is_none() {
        "A".to_string()
    } else {
        "M".to_string()
    }
}

/// The `(status, path)` pairs of a `-z` name-status listing, in the order git wrote them.
fn pairs(out: &str) -> Vec<(String, String)> {
    let parts: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
    parts
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (pair[0].to_string(), pair[1].to_string()))
        .collect()
}

/// `bytes.splitlines()`: the lines of `data`, broken at a line feed, a carriage return, or the two together, with
/// no empty line for the line ending the data.
fn splitlines(data: &[u8]) -> Vec<&[u8]> {
    const LF: u8 = 10;
    const CR: u8 = 13;
    let mut out = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < data.len() {
        match data[at] {
            LF => {
                out.push(&data[start..at]);
                at += 1;
                start = at;
            }
            CR => {
                out.push(&data[start..at]);
                at += 1;
                if at < data.len() && data[at] == LF {
                    at += 1;
                }
                start = at;
            }
            _ => at += 1,
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

/// How much looking the comparison may do before the two versions are given up on as too far apart: one for every
/// line of `a` it walks and one for every place in `b` that line stands at. A file of a million lines that repeat
/// is hours of work, and a person waiting on /undo is not.
const COUNTS_BUDGET: usize = 20_000_000;

/// `(added, deleted)` lines between two versions, as `difflib.SequenceMatcher` counts them. None when the two are
/// too far apart to compare in the time a person waits for; the report then leaves the two numbers out, as it does
/// for a binary file.
fn counts(old: &[u8], new: &[u8]) -> Option<(usize, usize)> {
    let (a, b) = (splitlines(old), splitlines(new));
    let (mut added, mut deleted) = (0, 0);
    for block in diff_blocks(&a, &b)? {
        match block {
            Block::Equal => {}
            Block::Delete(n) => deleted += n,
            Block::Insert(n) => added += n,
            Block::Replace(d, i) => {
                deleted += d;
                added += i;
            }
        }
    }
    Some((added, deleted))
}

/// One opcode of `SequenceMatcher.get_opcodes()`, as the lengths it covers on either side.
enum Block {
    Equal,
    Delete(usize),
    Insert(usize),
    Replace(usize, usize),
}

/// The runs of lines the two share while `longest_match` walks: for each place in `b`, how long the run ending
/// there is and which round found it, so that what an earlier round left behind is never taken for this one. This
/// is difflib's `j2len`, kept in two arrays rather than a dict built afresh for every line of `a`.
struct Runs {
    len: Vec<u64>,
    round: Vec<u64>,
    round_now: u64,
}

/// The opcodes of `difflib.SequenceMatcher(None, a, b, autojunk=False)`: the longest run of lines the two share,
/// then the parts on either side of it, until nothing is left to compare. What it keeps is the lines themselves and
/// where each one stands in `b`, so a file of any size costs what its lines do; `None` when more than
/// `COUNTS_BUDGET` would have to be looked at.
fn diff_blocks(a: &[&[u8]], b: &[&[u8]]) -> Option<Vec<Block>> {
    let (n, m) = (a.len(), b.len());
    // b2j: every line of `b` to the places it stands at, in order. Nothing is purged: the junk heuristics only
    // apply with autojunk on, and it is off here.
    let mut b2j: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (j, line) in b.iter().enumerate() {
        b2j.entry(*line).or_default().push(j);
    }
    let mut runs = Runs {
        len: vec![0; m],
        round: vec![0; m],
        round_now: 0,
    };
    let mut budget = COUNTS_BUDGET;
    let mut found: Vec<(usize, usize, usize)> = Vec::new();
    let mut queue = vec![(0usize, n, 0usize, m)];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest_match(a, b, &b2j, (alo, ahi, blo, bhi), &mut runs, &mut budget)?;
        if k > 0 {
            found.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    found.sort();
    // Blocks that touch are one block, and one more stands at the end of both sides.
    let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
    let (mut i1, mut j1, mut k1) = (0usize, 0usize, 0usize);
    for (i2, j2, k2) in found {
        if i1 + k1 == i2 && j1 + k1 == j2 {
            k1 += k2;
        } else {
            if k1 > 0 {
                blocks.push((i1, j1, k1));
            }
            (i1, j1, k1) = (i2, j2, k2);
        }
    }
    if k1 > 0 {
        blocks.push((i1, j1, k1));
    }
    blocks.push((n, m, 0));
    // What lies between two blocks is what changed.
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    for (ai, bj, size) in blocks {
        if i < ai && j < bj {
            out.push(Block::Replace(ai - i, bj - j));
        } else if i < ai {
            out.push(Block::Delete(ai - i));
        } else if j < bj {
            out.push(Block::Insert(bj - j));
        }
        i = ai + size;
        j = bj + size;
        if size > 0 {
            out.push(Block::Equal);
        }
    }
    Some(out)
}

/// `SequenceMatcher.find_longest_match(alo, ahi, blo, bhi)`: the longest run of lines the two share inside the
/// window, the leftmost one when several are as long, grown over the equal lines beside it. None when the budget
/// runs out.
fn longest_match(
    a: &[&[u8]],
    b: &[&[u8]],
    b2j: &HashMap<&[u8], Vec<usize>>,
    (alo, ahi, blo, bhi): (usize, usize, usize, usize),
    runs: &mut Runs,
    budget: &mut usize,
) -> Option<(usize, usize, usize)> {
    let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0u64);
    for (i, line) in a.iter().enumerate().take(ahi).skip(alo) {
        *budget = budget.checked_sub(1)?;
        runs.round_now += 1;
        let previous = runs.round_now - 1;
        if let Some(places) = b2j.get(line) {
            for &j in places {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                *budget = budget.checked_sub(1)?;
                let before = if j > 0 && runs.round[j - 1] == previous {
                    runs.len[j - 1]
                } else {
                    0
                };
                let k = before + 1;
                runs.len[j] = k;
                runs.round[j] = runs.round_now;
                if k > bestsize {
                    (besti, bestj, bestsize) = (i + 1 - k as usize, j + 1 - k as usize, k);
                }
            }
        }
    }
    while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
        besti -= 1;
        bestj -= 1;
        bestsize += 1;
    }
    let mut reach = bestsize as usize;
    while besti + reach < ahi && bestj + reach < bhi && a[besti + reach] == b[bestj + reach] {
        bestsize += 1;
        reach = bestsize as usize;
    }
    Some((besti, bestj, bestsize as usize))
}

/// A path as a gitignore pattern that matches only itself.
fn literal(path: &str) -> String {
    let mut out = String::new();
    for ch in path.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\' | '!' | '#') {
            out.push('\\');
        }
        out.push(ch);
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

/// Every directory under `root`, itself included; a folder that cannot be read ends the walk (its repository is
/// then reported rather than silently restored over).
fn walk_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = vec![root.to_path_buf()];
    let mut at = 0;
    while at < found.len() {
        let dir = found[at].clone();
        at += 1;
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::symlink_metadata(&path)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false)
            {
                found.push(path);
            }
        }
    }
    found
}

/// Every `<session>/snapshots.json` under `root`, with the folder it is in.
fn session_indexes(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .map(|p| (p.clone(), p.join("snapshots.json")))
        .filter(|(_, index)| index.is_file())
        .collect();
    found.sort();
    found
}

/// Appends `text` to a file that may not exist yet.
fn append_text(path: &Path, text: &str) -> Result<(), SnapshotError> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| SnapshotError(e.to_string()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| SnapshotError(e.to_string()))
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    fn scratch(name: &str) -> (crate::settings::test_home::ScratchHome, PathBuf, PathBuf) {
        // The snapshots live under FREEHAND_HOME, which is process-wide: take the same lock the other tests use,
        // or a parallel test's home is the one this one writes into.
        let scratch = crate::settings::test_home::scratch_home(&format!("snap-{name}"));
        let session = scratch.dir.join("sessions").join("s1");
        let workdir = scratch.dir.join("work");
        fs::create_dir_all(&session).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        fs::write(workdir.join("a.txt"), "one\n").unwrap();
        (scratch, session, workdir)
    }

    #[test]
    fn a_case_insensitive_folder_is_recognised_as_such() {
        let (_scratch, _, workdir) = scratch("case");
        let found = ignores_case(&workdir);
        // Windows and macOS are case-insensitive by default; a Linux runner is not.
        #[cfg(any(windows, target_os = "macos"))]
        assert!(found, "a case-insensitive work tree");
        #[cfg(all(unix, not(target_os = "macos")))]
        assert!(!found, "a case-sensitive work tree");
        let _ = fs::remove_dir_all(workdir.parent().unwrap());
    }

    #[test]
    fn a_stale_index_lock_does_not_stop_the_next_checkpoint() {
        let (_scratch, session, workdir) = scratch("stale");
        let mut snaps = Snapshots::new(&session, &workdir);
        fs::create_dir_all(&snaps.git_dir).unwrap();
        let stale = snaps.git_dir.join("index.lock");
        fs::write(&stale, b"").unwrap();

        let commit = snaps.checkpoint("before a turn");

        assert!(
            commit.is_some(),
            "the checkpoint went through: {:?}",
            snaps.disabled
        );
        assert!(!stale.exists(), "the stale lock was cleared");
        let _ = fs::remove_dir_all(workdir.parent().unwrap());
    }

    #[test]
    fn a_checkpoint_can_be_dropped_under_the_lock() {
        let (_scratch, session, workdir) = scratch("drop");
        let mut snaps = Snapshots::new(&session, &workdir);
        let commit = snaps.checkpoint("before").expect("a checkpoint");
        assert!(snaps.has_checkpoint(&commit));
        assert!(snaps.drop_checkpoint(&commit).expect("drop the checkpoint"));
        assert!(!snaps.has_checkpoint(&commit));
        assert!(!snaps.drop_checkpoint(&commit).expect("already gone"));
    }

    #[test]
    fn a_timeout_is_transient_and_a_success_turns_undo_back_on() {
        let (_scratch, session, workdir) = scratch("transient");
        let mut snaps = Snapshots::new(&session, &workdir);
        // One timeout, as a killed git would leave: off until the next checkpoint succeeds, not forever.
        snaps.disabled = Some(
            "undo is off until the next checkpoint succeeds: snapshot took longer than 30s".into(),
        );
        let commit = snaps.checkpoint("again");
        assert!(commit.is_some(), "{:?}", snaps.disabled);
        assert!(snaps.disabled.is_none());
        let _ = fs::remove_dir_all(workdir.parent().unwrap());
    }

    /// A diff against the working tree as it is now commits it first (`diff -> commit -> locked`), so the lock
    /// helper is re-entered on the same thread. It used to take the process mutex before checking `held`, which
    /// deadlocked the thread while it held the snapshot store; the turn after it then blocked forever in its
    /// checkpoint and Stop could not interrupt it.
    #[test]
    fn a_diff_against_the_current_tree_reenters_the_lock_without_deadlock() {
        let (_scratch, session, workdir) = scratch("reentrant");
        let mut snaps = Snapshots::new(&session, &workdir);
        let commit = snaps.checkpoint("before").expect("a checkpoint");
        fs::write(
            workdir.join("a.txt"),
            "two
",
        )
        .expect("edit the watched file");
        let found = snaps
            .diff(&commit, None, 0, "", None)
            .expect("a diff against the tree as it is now");
        let files = found["files"].as_array().cloned().unwrap_or_default();
        assert!(
            files.iter().any(|f| f["path"] == "a.txt"),
            "the edited file is reported: {files:?}"
        );
        let _ = fs::remove_dir_all(workdir.parent().unwrap());
    }
}
