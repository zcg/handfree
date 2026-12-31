//! The person's workbench: files, Git, terminals and app management. No agent tools or context changes.
//!
//! workbench.py plus workbench_state.py. Where FreeHand keeps the page's UI state in a SQLite file
//! (`workbench.sqlite3`), this port keeps the same two tables' worth of data in one JSON file beside it,
//! `workbench_state.json`, written through a temporary file: the page's bootstrap reads it whole and patches
//! individual keys, and the revisions table (which stops an older tab overwriting a newer draft) is kept as a
//! map from `key\x1fclient` to the last sequence number. Every check on keys, sizes and confirmations is the
//! Python's.

use crate::config::truthy;
use crate::control::{ControlError, Controller};
use crate::home::{self, atomic_write_json, read_json};
use crate::terminals::Terminal;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// An error the page is told about: its message, the HTTP status and a code it can act on.
#[derive(Debug, Clone)]
pub struct WorkbenchError {
    pub message: String,
    pub status: u16,
    pub code: String,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>, status: u16) -> WorkbenchError {
        WorkbenchError {
            message: message.into(),
            status,
            code: "workbench".into(),
        }
    }

    pub fn coded(message: impl Into<String>, status: u16, code: &str) -> WorkbenchError {
        WorkbenchError {
            message: message.into(),
            status,
            code: code.into(),
        }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type Result<T> = std::result::Result<T, WorkbenchError>;

fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(WorkbenchError::new(message, 400))
    }
}

fn read_json_object(path: &Path) -> Map<String, Value> {
    read_json(path)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

// ---- the page's own UI state (workbench_state.py) ------------------------------------------------------------- //

const STATE_KEYS: [&str; 8] = [
    "folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside",
];
const STATE_VALUE_MAX: usize = 48_000_000;
const STATE_TOTAL_MAX: u64 = 96_000_000;

fn state_path() -> PathBuf {
    home::home().join("workbench_state.json")
}

/// The two tables in one file: `ui` (key -> value) and `revisions` (key+client -> seq).
fn state_load() -> (Map<String, Value>, Map<String, Value>) {
    let data = read_json_object(&state_path());
    let ui = data
        .get("ui")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let revisions = data
        .get("revisions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    (ui, revisions)
}

fn state_save(ui: &Map<String, Value>, revisions: &Map<String, Value>) -> std::io::Result<()> {
    // The home directory is made private when it is made (Workbench::new), as the Python's
    // `root.mkdir(parents=True, exist_ok=True, mode=0o700)` does: rewriting its ACL on every save took a third
    // of a second here, more while a turn writes in the tree, and a draft is saved on every keystroke.
    if !home::home().is_dir() {
        home::create_private_dir(&home::home())?;
    }
    atomic_write_json(&state_path(), &json!({"ui": ui, "revisions": revisions}))
}

/// Every saved UI state value, as the page's bootstrap script is given it.
pub fn state_read() -> Map<String, Value> {
    state_load().0
}

/// The size of the saved UI state on disk.
pub fn state_size() -> u64 {
    fs::metadata(state_path()).map(|m| m.len()).unwrap_or(0)
}

/// Patches individual keys. A dictionary value patches the drafts inside it (two tabs can save different
/// sessions), and a client with a sequence number that is not newer than the one it sent last does not overwrite.
pub fn state_patch(changes: &Value, client: &Value, seq: &Value) -> Result<Value> {
    let Some(changes) = changes.as_object().filter(|c| c.len() <= 100) else {
        return Err(WorkbenchError::new("Invalid UI state patch.", 400));
    };
    let client = client.as_str().unwrap_or_default();
    if client.len() > 80 || !seq.is_u64() && !seq.as_i64().is_some_and(|n| n >= 0) {
        return Err(WorkbenchError::new("Invalid draft revision.", 400));
    }
    let seq = seq.as_u64().unwrap_or(0);
    let _lock = home::FileLock::acquire(&home::home().join("workbench_state.lock"), true)
        .map_err(|e| WorkbenchError::new(format!("The saved UI state is locked ({e})."), 409))?
        .ok_or_else(|| WorkbenchError::new("The saved UI state is locked.", 409))?;
    let (mut ui, mut revisions) = state_load();
    for (key, value) in changes {
        if key.len() > 200 || !(key.starts_with("freehand.") || STATE_KEYS.contains(&key.as_str()))
        {
            return Err(WorkbenchError::new("Unknown UI state key.", 400));
        }
        let mut value = value.clone();
        if let Value::Object(items) = &value {
            let mut merged = ui
                .get(key)
                .and_then(|old| serde_json::from_str::<Value>(old.as_str().unwrap_or("{}")).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for (name, item) in items {
                let rev_key = format!("{key}\u{1f}{name}");
                if !client.is_empty() {
                    let old = revisions.get(&rev_key).and_then(Value::as_u64).unwrap_or(0);
                    if old >= seq {
                        continue;
                    }
                    revisions.insert(rev_key, json!(seq));
                }
                match item {
                    Value::Null => {
                        merged.shift_remove(name);
                    }
                    other => {
                        merged.insert(name.clone(), other.clone());
                    }
                }
            }
            value = Value::String(crate::pyjson::unicode(&Value::Object(merged)));
        } else if !client.is_empty() {
            let old = revisions.get(key).and_then(Value::as_u64).unwrap_or(0);
            if old >= seq {
                continue;
            }
            revisions.insert(key.clone(), json!(seq));
        }
        match &value {
            Value::Null => {
                ui.shift_remove(key);
            }
            Value::String(text) if text.len() <= STATE_VALUE_MAX => {
                ui.insert(key.clone(), value.clone());
            }
            _ => {
                return Err(WorkbenchError::new(
                    "UI state is too large or invalid.",
                    400,
                ));
            }
        }
    }
    let total: u64 = ui
        .values()
        .map(|v| v.as_str().map_or(0, |s| s.len() as u64))
        .sum();
    if total > STATE_TOTAL_MAX {
        return Err(WorkbenchError::new(
            "Saved drafts exceed 96 MB. Remove some attachments before saving more.",
            400,
        ));
    }
    state_save(&ui, &revisions)
        .map_err(|e| WorkbenchError::new(format!("The UI state could not be saved ({e})."), 409))?;
    Ok(json!({"ok": true}))
}

// ---- paths ------------------------------------------------------------------------------------------------------ //

/// A path inside `root`: no control characters, nothing that resolves outside it, and (unless `exists` is off)
/// something that is there.
pub fn inside(root: &Path, raw: &str, exists: bool) -> Result<PathBuf> {
    require(!raw.is_empty(), "Invalid path.")?;
    require(!raw.chars().any(|c| (c as u32) < 32), "Invalid path.")?;
    let root = root
        .canonicalize()
        .map_err(|_| WorkbenchError::new("That path no longer exists.", 404))?;
    let joined = root.join(raw);
    // `exists: false` is how a path that is about to be created is named, so a path whose last part is not there
    // yet is allowed. What must be resolved is everything above it: the root test below compares text, and a
    // literal `../` starts with the root while pointing outside it.
    let path = resolve_through_existing(&joined);
    let ok = path == root || path.starts_with(&root);
    if !ok {
        return Err(WorkbenchError::new(
            "That path is outside this working folder.",
            403,
        ));
    }
    if exists && !path.exists() {
        return Err(WorkbenchError::new("That path no longer exists.", 404));
    }
    Ok(path)
}

/// A path as Git tracks it: the selected path itself, including a symbolic link, whose target may be missing or
/// outside the repository. The parent is resolved so Git cannot be pointed through a link out of the folder.
fn git_entry(root: &Path, raw: &str) -> Result<PathBuf> {
    let raw = if raw.is_empty() { "." } else { raw };
    require(!raw.chars().any(|c| (c as u32) < 32), "Invalid path.")?;
    let path = root.join(raw);
    let outside = || WorkbenchError::new("That path is outside this working folder.", 403);
    let rel = path.strip_prefix(root).map_err(|_| outside())?;
    if rel
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(outside());
    }
    if path != root {
        let parent = path.parent().unwrap_or(root);
        if resolve_through_existing(parent) != parent {
            return Err(WorkbenchError::new(
                "Git does not traverse symbolic links.",
                403,
            ));
        }
    }
    Ok(path)
}

/// `path` with its deepest existing ancestor resolved, and whatever follows it appended unchanged. A path whose
/// last parts do not exist yet resolves as far as it can, which is what keeps `../` from surviving the root test.
fn resolve_through_existing(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(resolved) = current.canonicalize() {
            let mut out = resolved;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (
            current.file_name().map(|n| n.to_os_string()),
            current.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Total bytes and files under `root`, without following links; the third value says it stopped at 200,000 files.
fn inventory(root: &Path) -> (u64, u64, bool) {
    let mut size = 0u64;
    let mut count = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            size += meta.len();
            count += 1;
            if count >= 200_000 {
                return (size, count, true);
            }
        }
    }
    (size, count, false)
}

fn disk_free(path: &Path) -> u64 {
    #[cfg(windows)]
    {
        let _ = path;
        0
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(text) = CString::new(path.as_os_str().as_bytes()) else {
            return 0;
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(text.as_ptr(), &mut stat) } != 0 {
            return 0;
        }
        stat.f_bavail as u64 * stat.f_frsize as u64
    }
}

/// One record per session directory (or trash entry) that holds a session.json.
pub fn all_records(trash: bool) -> Vec<(PathBuf, crate::session::SessionInfo)> {
    let root = home::home().join(if trash { "trash" } else { "sessions" });
    let mut found: Vec<(PathBuf, crate::session::SessionInfo)> = Vec::new();
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() || !path.join("session.json").is_file() {
            continue;
        }
        if let Some(info) = crate::session::info(&path) {
            found.push((path, info));
        }
    }
    found
}

/// Whether another process holds this session's lock (it is running a turn of it).
pub fn locked(path: &Path) -> bool {
    match home::FileLock::acquire(&path.join(".state").join("session.lock"), false) {
        Ok(Some(lock)) => {
            drop(lock);
            false
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

// ---- running git ----------------------------------------------------------------------------------------------- //

const GIT_ARGS: [&str; 4] = [
    "-c",
    "credential.interactive=false",
    "-c",
    "core.fsmonitor=false",
];
const OUTPUT_MAX: usize = 1_000_000;

fn run(cwd: &Path, args: &[String], timeout: u64) -> Result<String> {
    let program = args.first().map(String::as_str).unwrap_or("git");
    let mut command = Command::new(program);
    command
        .args(&args[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if program == "git" {
        for (key, _) in std::env::vars().filter(|(k, _)| k.starts_with("GIT_")) {
            command.env_remove(key);
        }
        command
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
    }
    crate::platform::detach_process_group(&mut command);
    run_child(command, program, timeout)
}

fn run_child(mut command: Command, program: &str, timeout: u64) -> Result<String> {
    let mut child = command.spawn().map_err(|_| {
        WorkbenchError::new(format!("Could not start {program}. Is it installed?"), 409)
    })?;
    crate::platform::contain(&child);
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                crate::platform::release_tree(&child);
                break;
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    crate::platform::kill_tree(&child);
                    let _ = child.wait();
                    return Err(WorkbenchError::new(
                        "The operation timed out. Check the terminal before trying it again.",
                        409,
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                crate::platform::kill_tree(&child);
                let _ = child.wait();
                return Err(WorkbenchError::new(
                    format!("The operation failed ({e})."),
                    409,
                ));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| WorkbenchError::new(format!("The operation failed ({e})."), 409))?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    if !output.status.success() {
        let detail = {
            let err = text(&output.stderr);
            if err.is_empty() {
                text(&output.stdout)
            } else {
                err
            }
        };
        let detail: String = detail
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(WorkbenchError::new(
            if detail.is_empty() {
                "The operation failed.".to_string()
            } else {
                detail
            },
            409,
        ));
    }
    let mut stdout = text(&output.stdout);
    stdout.truncate(OUTPUT_MAX.min(stdout.len()));
    Ok(stdout)
}

fn git(cwd: &Path, args: &[&str], timeout: u64) -> Result<String> {
    let mut all: Vec<String> = vec!["git".into()];
    all.extend(GIT_ARGS.iter().map(|a| a.to_string()));
    all.extend(args.iter().map(|a| a.to_string()));
    run(cwd, &all, timeout)
}

fn git_owned(cwd: &Path, args: &[String], timeout: u64) -> Result<String> {
    let mut all: Vec<String> = vec!["git".into()];
    all.extend(GIT_ARGS.iter().map(|a| a.to_string()));
    all.extend(args.iter().cloned());
    run(cwd, &all, timeout)
}

/// What reading a repository never needs, and what its own config could otherwise make a read start: hooks (a status
/// that refreshes the index runs post-index-change), a signature check (log.showSignature runs gpg.program), an
/// external diff. A refresh only reads, so it takes no optional lock and writes no index either.
const READ_ONLY: [&str; 5] = [
    "--no-optional-locks",
    "-c",
    if cfg!(windows) {
        "core.hooksPath=nul"
    } else {
        "core.hooksPath=/dev/null"
    },
    "-c",
    "log.showSignature=false",
];

/// The content filters Git is configured with here (`filter.<name>.clean/smudge/process`), from any config file.
pub(crate) fn filters(cwd: &Path) -> Vec<String> {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "credential.interactive=false",
            "config",
            "-z",
            "--includes",
            "--get-regexp",
            r"^filter\.",
        ])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, _) in std::env::vars().filter(|(k, _)| k.starts_with("GIT_")) {
        command.env_remove(key);
    }
    crate::platform::detach_process_group(&mut command);
    let Ok(output) = command.output() else {
        return vec![];
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for entry in text.split('\0') {
        let key = entry.split('\n').next().unwrap_or("");
        if key.starts_with("filter.")
            && key.matches('.').count() >= 2
            && let Some(dot) = key.rfind('.')
        {
            let name = &key["filter.".len()..dot];
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        }
    }
    names.into_iter().collect()
}

fn no_filters(names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        for (var, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            out.push("-c".into());
            out.push(format!("filter.{name}.{var}={value}"));
        }
    }
    out
}

/// Git that only reads, for what the panels show by themselves (opening, switching, refreshing): no command the
/// repository's config names is run. Content filters are turned off, so a file one of them would have to convert
/// may look changed; status_rows() marks such files as not checked rather than guess.
pub(crate) fn read_git(
    cwd: &Path,
    args: &[&str],
    timeout: u64,
    names: Option<&[String]>,
) -> Result<String> {
    let discovered;
    let names: &[String] = match names {
        Some(list) => list,
        None => {
            discovered = filters(cwd);
            &discovered
        }
    };
    let mut all: Vec<String> = vec!["git".into()];
    all.extend(GIT_ARGS.iter().map(|a| a.to_string()));
    all.extend(READ_ONLY.iter().map(|a| a.to_string()));
    all.extend(no_filters(names));
    all.extend(args.iter().map(|a| a.to_string()));
    run(cwd, &all, timeout)
}

pub(crate) fn git_root(cwd: &Path) -> Result<PathBuf> {
    let top = read_git(cwd, &["rev-parse", "--show-toplevel"], 20, Some(&[]))?;
    Ok(PathBuf::from(top.trim())
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(top.trim())))
}

/// The live, registered sibling worktree of cwd's repository that contains `path`, if any.
pub fn related_worktree_root(cwd: &Path, path: &Path) -> Option<PathBuf> {
    let identity = |folder: &Path| -> Option<(PathBuf, PathBuf)> {
        let out = git(
            folder,
            &["rev-parse", "--show-toplevel", "--git-common-dir"],
            2,
        )
        .ok()?;
        let lines: Vec<&str> = out.lines().collect();
        if lines.len() != 2 || lines.iter().any(|l| l.is_empty()) {
            return None;
        }
        let resolve = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        Some((
            resolve(&folder.join(lines[0])),
            resolve(&folder.join(lines[1])),
        ))
    };
    let Ok(listing) = git(cwd, &["worktree", "list", "--porcelain", "-z"], 2) else {
        return None;
    };
    // NUL framing preserves spaces, quotes and Unicode; truncated output must not grant access.
    if !listing.ends_with("\0\0") {
        return None;
    }
    let source = identity(cwd);
    for block in listing.split("\0\0") {
        let mut fields: HashMap<&str, &str> = HashMap::new();
        for field in block.split('\0') {
            match field.split_once(' ') {
                Some((k, v)) => {
                    fields.insert(k, v);
                }
                None => {
                    fields.insert(field, "");
                }
            }
        }
        let Some(raw) = fields.get("worktree").filter(|w| !w.is_empty()) else {
            continue;
        };
        if fields.contains_key("bare") || fields.contains_key("prunable") {
            continue;
        }
        let root = PathBuf::from(raw)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(raw));
        if !path.starts_with(&root) {
            continue;
        }
        let Some(source) = &source else { return None };
        if root == source.0 {
            continue;
        }
        // A stale registration or a replaced/symlinked directory is not an authorization.
        return (identity(&root).as_ref() == Some(&(root.clone(), source.1.clone()))).then_some(root);
    }
    None
}

/// `git status`, read only. Submodules are compared by the commit they are at, not by running a status in each
/// (their own config is not read). A changed file whose attributes name a filter that was turned off is marked
/// `unchecked`: it may not really have changed.
pub(crate) fn status_rows(root: &Path, names: &[String]) -> Result<Vec<Value>> {
    let raw = read_git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
        20,
        Some(names),
    )?;
    let fields: Vec<String> = raw.split('\0').map(str::to_string).collect();
    let mut rows = vec![];
    let mut i = 0;
    while i < fields.len() {
        let row = fields[i].clone();
        i += 1;
        if row.is_empty() {
            continue;
        }
        let bytes: Vec<char> = row.chars().collect();
        if bytes.len() < 3 {
            continue;
        }
        let renamed = matches!(bytes[0], 'R' | 'C') || matches!(bytes[1], 'R' | 'C');
        let old = if renamed && i < fields.len() {
            let old = fields[i].clone();
            i += 1;
            Some(old)
        } else {
            None
        };
        rows.push(
            json!({"index": bytes[0].to_string(), "worktree": bytes[1].to_string(),
                         "path": bytes[3..].iter().collect::<String>(), "from": old}),
        );
    }
    if !names.is_empty() && !rows.is_empty() {
        let wanted: HashSet<&String> = names.iter().collect();
        let mut filtered: HashSet<String> = HashSet::new();
        let paths: Vec<String> = rows
            .iter()
            .filter_map(|r| r["path"].as_str().map(str::to_string))
            .collect();
        for chunk in paths.chunks(200) {
            let mut args: Vec<String> = vec![
                "check-attr".into(),
                "-z".into(),
                "filter".into(),
                "--".into(),
            ];
            args.extend(chunk.iter().cloned());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = read_git(root, &refs, 20, Some(names))?;
            let parts: Vec<&str> = out.split('\0').collect();
            let mut j = 0;
            while j + 2 < parts.len() {
                let value = parts[j + 2].to_string();
                if wanted.contains(&value) {
                    filtered.insert(parts[j].to_string());
                }
                j += 3;
            }
        }
        for row in rows.iter_mut() {
            let path = row["path"].as_str().unwrap_or_default().to_string();
            let wt = row["worktree"].as_str().unwrap_or_default().to_string();
            let untracked_or_deleted = wt.chars().all(|c| "?D".contains(c));
            if let Some(obj) = row.as_object_mut() {
                obj.insert(
                    "unchecked".into(),
                    json!(filtered.contains(&path) && !untracked_or_deleted),
                );
            }
        }
    }
    Ok(rows)
}

/// (remote, remote ref) a push of `branch` that has an upstream goes to: the remote Git pushes to
/// (branch.<name>.pushRemote, remote.pushDefault, else its upstream's remote), and there the branch it tracks
/// when that is the upstream's remote, else the same name. Handfree pushes exactly this one refspec, so it is also
/// what the person is shown before confirming. None without an upstream.
pub(crate) fn push_target(root: &Path, branch: &str) -> Option<(String, String)> {
    if branch.is_empty() || branch.starts_with('-') {
        return None;
    }
    let config = |key: &str| -> String {
        read_git(root, &["config", "--get", key], 20, Some(&[]))
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let upstream_remote = config(&format!("branch.{branch}.remote"));
    if upstream_remote.is_empty() || upstream_remote == "." {
        return None;
    }
    let mut remote = config(&format!("branch.{branch}.pushRemote"));
    if remote.is_empty() {
        remote = config("remote.pushDefault");
    }
    if remote.is_empty() {
        remote = upstream_remote.clone();
    }
    let merge = config(&format!("branch.{branch}.merge"));
    let own = format!("refs/heads/{branch}");
    let tracked = remote == upstream_remote && merge.starts_with("refs/heads/");
    let push_default = config("push.default");
    // A branch started from origin/main tracks main, and must not be pushed onto it.
    let reference =
        if tracked && (merge == own || matches!(push_default.as_str(), "upstream" | "tracking")) {
            merge
        } else {
            own
        };
    Some((remote, reference))
}

fn git_status(cwd: &Path) -> Result<Value> {
    let root = git_root(cwd)?;
    let names = filters(&root);
    let rows = status_rows(&root, &names)?;
    let read = |args: &[&str]| -> Result<String> {
        // Refs and history only: no file contents are converted.
        read_git(&root, args, 20, Some(&[]))
    };
    let branch = read(&["branch", "--show-current"])?.trim().to_string();
    let branches: Vec<String> = read(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])?
        .lines()
        .map(str::to_string)
        .collect();
    let mut worktrees = vec![];
    for block in read(&["worktree", "list", "--porcelain"])?
        .trim()
        .split("\n\n")
    {
        let mut entry = Map::new();
        for line in block.lines() {
            let (k, v) = line.split_once(' ').unwrap_or((line, ""));
            entry.insert(k.to_string(), json!(v));
        }
        if truthy(&entry.get("worktree").cloned().unwrap_or(Value::Null)) {
            worktrees.push(Value::Object(entry));
        }
    }
    let log = if branches.is_empty() {
        String::new()
    } else {
        read(&["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"])?
    };
    let (upstream, ahead, behind) = match read(&["rev-parse", "--abbrev-ref", "@{upstream}"]) {
        Ok(up) => {
            let up = up.trim().to_string();
            let counts = read(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
                .unwrap_or_default();
            let mut parts = counts
                .split_whitespace()
                .map(|n| n.parse::<i64>().unwrap_or(0));
            (up, parts.next().unwrap_or(0), parts.next().unwrap_or(0))
        }
        Err(_) => (String::new(), 0, 0),
    };
    let target = if upstream.is_empty() {
        None
    } else {
        push_target(&root, &branch)
    };
    let push_to = target
        .map(|(remote, reference)| {
            format!(
                "{remote}/{}",
                reference.strip_prefix("refs/heads/").unwrap_or(&reference)
            )
        })
        .unwrap_or_default();
    Ok(json!({
        "root": root.display().to_string(), "branch": branch, "branches": branches, "files": rows, "log": log,
        "upstream": upstream, "ahead": ahead, "behind": behind, "worktrees": worktrees, "push_to": push_to,
        "remotes": read(&["remote"])?.lines().map(str::to_string).collect::<Vec<_>>(),
        "stashes": read(&["stash", "list"])?.lines().map(str::to_string).collect::<Vec<_>>(),
    }))
}

// ---- small parsers and validators ------------------------------------------------------------------------------ //

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    if host.starts_with('[') {
        return host
            .split(']')
            .next()
            .unwrap_or(host)
            .trim_start_matches('[')
            .to_string();
    }
    host.split(':').next().unwrap_or("").to_string()
}

/// An http(s) endpoint without credentials, query or fragment; plain HTTP only on loopback.
pub fn endpoint(value: &Value) -> Result<String> {
    let Some(text) = value.as_str() else {
        return Err(WorkbenchError::new("An endpoint must be a URL.", 400));
    };
    let bad = || {
        WorkbenchError::new(
            "Use an http(s) endpoint without credentials, query parameters or fragments.",
            400,
        )
    };
    let scheme = if let Some(rest) = text.strip_prefix("https://") {
        Some(("https", rest))
    } else {
        text.strip_prefix("http://").map(|rest| ("http", rest))
    };
    let Some((scheme, rest)) = scheme else {
        return Err(bad());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host_of(text);
    if authority.is_empty()
        || host.is_empty()
        || authority.contains('@')
        || rest.contains('?')
        || rest.contains('#')
    {
        return Err(bad());
    }
    if scheme == "http" && !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(WorkbenchError::new(
            "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
            400,
        ));
    }
    Ok(text.trim_end_matches('/').to_string())
}

/// `shlex.split` for the command line and the NAME=VALUE pairs.
pub fn parse_mcp(command: &str, pairs: &str) -> Result<(Vec<String>, Map<String, Value>)> {
    let argv = shlex(command).ok_or_else(|| {
        WorkbenchError::new(
            "Check the quotes: the command line has an unclosed quote.",
            400,
        )
    })?;
    let entries = shlex(pairs).ok_or_else(|| {
        WorkbenchError::new("Check the quotes: the pairs have an unclosed quote.", 400)
    })?;
    if !entries
        .iter()
        .all(|item| item.split_once('=').is_some_and(|(k, _)| !k.is_empty()))
    {
        return Err(WorkbenchError::new("Use NAME=VALUE for each entry.", 400));
    }
    let map = entries
        .iter()
        .filter_map(|item| item.split_once('='))
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    Ok((argv, map))
}

/// Python's `shlex.split` with POSIX rules; `None` on an unterminated quote.
fn shlex(text: &str) -> Option<Vec<String>> {
    let mut out = vec![];
    let mut word = String::new();
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                started = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' if matches!(chars.peek(), Some('"') | Some('\\')) => {
                            word.push(chars.next()?)
                        }
                        '\\' => word.push('\\'),
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                word.push(chars.next()?);
            }
            other => {
                started = true;
                word.push(other);
            }
        }
    }
    if started {
        out.push(word);
    }
    Some(out)
}

/// An MCP server's name as the page may add one: a letter or digit, then letters, digits, `_`, `.` and `-`.
pub fn is_server_name(name: &str) -> bool {
    full_match_name(
        name,
        |c| c.is_ascii_alphanumeric(),
        |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'),
    )
}

fn full_match_name(text: &str, first: impl Fn(char) -> bool, rest: impl Fn(char) -> bool) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(&first) && chars.all(rest)
}

const ADVANCED: [&str; 26] = [
    "provider",
    "model",
    "api_base",
    "api_key_env",
    "auth",
    "reasoning_effort",
    "gateway",
    "request_extra",
    "bash_timeout_s",
    "retry_budget_s",
    "shell_environment_policy",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "service_tier",
    "web_theme",
    "show_thinking",
    "notify",
    "progress_updates",
    "next_question",
];

/// What one Advanced setting may hold: `connections::validate_advanced`, the one copy of the rule (a connection
/// profile and this panel are checked the same way).
pub fn validate_advanced(values: &Map<String, Value>) -> Result<()> {
    crate::connections::validate_advanced(values).map_err(|e| WorkbenchError {
        message: e.message,
        status: e.status,
        code: e.code.to_string(),
    })
}

fn scripts(project: Option<&str>) -> Vec<Value> {
    let saved = crate::settings::load_settings();
    let items = project.and_then(|p| {
        saved
            .get("project_scripts")
            .and_then(|s| s.get(p))
            .and_then(Value::as_array)
    });
    items
        .map(|list| list.iter().filter(|i| i.is_object()).cloned().collect())
        .unwrap_or_default()
}

fn save_scripts(project: &str, items: &Value) -> Result<Vec<Value>> {
    let Some(items) = items.as_array().filter(|l| l.len() <= 30) else {
        return Err(WorkbenchError::new("Save up to 30 scripts.", 400));
    };
    let mut clean = vec![];
    for item in items {
        let Some(item) = item.as_object() else {
            return Err(WorkbenchError::new("Invalid script.", 400));
        };
        let name = item
            .get("name")
            .map(crate::export::pystr)
            .unwrap_or_default()
            .trim()
            .to_string();
        let command = item
            .get("command")
            .map(crate::export::pystr)
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty()
            || command.is_empty()
            || name.len() > 60
            || command.len() > 4000
            || command.contains('\n')
        {
            return Err(WorkbenchError::new(
                "Each script needs a name (up to 60 characters) and one command line.",
                400,
            ));
        }
        clean.push(json!({"name": name, "command": command, "setup": truthy(item.get("setup").unwrap_or(&Value::Null))}));
    }
    let settings = crate::settings::load_settings();
    let mut saved = settings
        .get("project_scripts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if clean.is_empty() {
        saved.shift_remove(project);
    } else {
        saved.insert(project.to_string(), Value::Array(clean.clone()));
    }
    crate::settings::save_setting("project_scripts", Value::Object(saved))
        .map_err(|e| WorkbenchError::new(e, 409))?;
    Ok(clean)
}

// ---- the workbench ---------------------------------------------------------------------------------------------- //

/// What the workbench needs of the server: the open conversations, the sidebar's projects, and the launch folder.
pub trait HubApi: Send + Sync {
    fn controller(&self, sid: &str) -> Result<Arc<Controller>>;
    fn controllers(&self) -> Vec<Arc<Controller>>;
    fn listed_sessions(&self) -> Vec<crate::session::SessionInfo>;
    fn projects(&self, cwd: &Path) -> Vec<Value>;
    fn list_project(&self, path: &str, listed: bool) -> Result<String>;
    fn cwd(&self) -> PathBuf;
    fn credentials(&self) -> Vec<Value>;
    fn build(&self) -> String;
    fn busy(&self) -> bool;
}

pub struct Workbench {
    hub: Arc<dyn HubApi>,
    started: f64,
    terminals: Mutex<HashMap<String, Arc<Terminal>>>,
    lock: Mutex<()>,
}

fn lock_guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Workbench {
    pub fn new(hub: Arc<dyn HubApi>) -> Workbench {
        let _ = home::create_private_dir(&home::home());
        Workbench {
            hub,
            started: home::now(),
            terminals: Mutex::new(HashMap::new()),
            lock: Mutex::new(()),
        }
    }

    /// A conversation's folder and project, or (before there is one) a project of the sidebar.
    fn context(&self, data: &Value) -> Result<(Arc<Controller>, PathBuf)> {
        let sid = data
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(sid) = sid else {
            return Err(WorkbenchError::new(
                "Open or create a conversation first.",
                409,
            ));
        };
        let controller = self.hub.controller(sid)?;
        let cwd = controller.workdir();
        if !cwd.is_dir() {
            return Err(WorkbenchError::new(
                "The working folder is missing. Restore it or start a conversation in another folder.",
                409,
            ));
        }
        Ok((controller, cwd))
    }

    fn place(&self, data: &Value) -> Result<(Option<Arc<Controller>>, PathBuf, Option<String>)> {
        if data
            .get("session")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            let (controller, cwd) = self.context(data)?;
            let project = controller.project();
            return Ok((Some(controller), cwd, project));
        }
        let raw = data
            .get("folder")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(raw) = raw else {
            return Err(WorkbenchError::new("Choose a project first.", 409));
        };
        let folder = expand_user(raw)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(raw));
        let listed: HashSet<String> = self
            .hub
            .projects(&self.hub.cwd())
            .iter()
            .filter_map(|p| {
                p.get("path").and_then(Value::as_str).map(|p| {
                    PathBuf::from(p)
                        .canonicalize()
                        .unwrap_or_else(|_| PathBuf::from(p))
                        .display()
                        .to_string()
                })
            })
            .collect();
        if !listed.contains(&folder.display().to_string()) || !folder.is_dir() {
            return Err(WorkbenchError::new(
                "That folder is not a project of the sidebar.",
                404,
            ));
        }
        Ok((None, folder.clone(), Some(folder.display().to_string())))
    }

    /// No conversation of this server and no session of any process may be working in `cwd`.
    pub fn idle_folder(&self, cwd: &Path, terminals: bool) -> Result<()> {
        let here = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        if terminals {
            let running = lock_guard(&self.terminals).values().any(|t| {
                t.running()
                    && PathBuf::from(&t.cwd)
                        .canonicalize()
                        .unwrap_or_else(|_| PathBuf::from(&t.cwd))
                        == here
            });
            if running {
                return Err(WorkbenchError::new(
                    "Close terminals in this working folder before moving or removing it.",
                    409,
                ));
            }
        }
        for controller in self.hub.controllers() {
            if controller
                .workdir()
                .canonicalize()
                .unwrap_or_else(|_| controller.workdir())
                == here
            {
                controller.idle()?;
            }
        }
        for (path, record) in all_records(false) {
            let recorded = record
                .cwd()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/"));
            if recorded.canonicalize().unwrap_or(recorded) == here && locked(&path) {
                return Err(WorkbenchError::new(
                    "A session is working in this folder.",
                    409,
                ));
            }
        }
        Ok(())
    }

    /// Why the settings cannot be read, if they cannot.
    pub fn config_problem() -> Option<String> {
        crate::settings::read_settings().err()
    }

    pub fn terminals_running(&self) -> bool {
        lock_guard(&self.terminals).values().any(|t| t.running())
    }

    pub fn terminals_count(&self) -> usize {
        lock_guard(&self.terminals).len()
    }

    /// Terminals that belong to a conversation, by id.
    pub fn owned_terminals(&self, owner: &str) -> Vec<Arc<Terminal>> {
        lock_guard(&self.terminals)
            .values()
            .filter(|t| t.owner == owner)
            .cloned()
            .collect()
    }

    pub fn forget_terminal(&self, id: &str) {
        lock_guard(&self.terminals).remove(id);
    }

    pub fn close(&self) {
        for term in lock_guard(&self.terminals).values() {
            term.close();
        }
        lock_guard(&self.terminals).clear();
    }

    pub fn get(&self, action: &str, data: &Value) -> Result<Value> {
        match action {
            "connections" => {
                return crate::connections::overview()
                    .map_err(|e| WorkbenchError::coded(e.message, e.status, e.code));
            }
            "state" => return Ok(Value::Object(state_read())),
            "health" => {
                return Ok(json!({
                    "version": crate::cli::VERSION, "pid": std::process::id(), "started": self.started,
                    "busy": self.hub.busy(), "build": self.hub.build(), "home": home::home().display().to_string(),
                    "git": crate::platform::which("git").is_some(), "disk_free": disk_free(&home::home()),
                    "ui_bytes": state_size(), "terminals": self.terminals_count(),
                    "config_ok": Self::config_problem().is_none(), "config_error": Self::config_problem(),
                }));
            }
            "trash" => {
                return Ok(
                    json!({"items": all_records(true).into_iter().map(|(path, s)| json!({
                    "id": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    "title": s.data.get("title"), "cwd": s.cwd(), "updated": s.updated,
                })).collect::<Vec<_>>()}),
                );
            }
            "workspaces" => {
                let records: Vec<(PathBuf, crate::session::SessionInfo, bool)> = all_records(false)
                    .into_iter()
                    .map(|(p, s)| (p, s, false))
                    .chain(all_records(true).into_iter().map(|(p, s)| (p, s, true)))
                    .collect();
                let mut rows = vec![];
                let mut dirs: Vec<PathBuf> = fs::read_dir(home::home().join("workspaces"))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .collect();
                dirs.sort();
                for path in dirs {
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        continue;
                    }
                    let (bytes, files, partial) = inventory(&path);
                    let owners: Vec<Value> = records
                        .iter()
                        .filter(|(_, s, _)| s.cwd().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/")).canonicalize().ok() == path.canonicalize().ok())
                        .map(|(p, s, trash)| json!({"id": p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "title": s.data.get("title"), "trash": trash}))
                        .collect();
                    rows.push(json!({"id": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                                     "path": path.display().to_string(), "bytes": bytes, "files": files, "partial": partial, "owners": owners}));
                }
                return Ok(json!({"items": rows, "free": disk_free(&home::home())}));
            }
            "usage" | "tasks" => return self.usage(),
            "limits" => {
                let fresh = data.get("fresh").and_then(Value::as_str) == Some("1");
                let mut rows = vec![];
                for cred in self.hub.credentials() {
                    // A service nothing can report on has no row: none is made up.
                    if !truthy(&cred["present"]) {
                        continue;
                    }
                    let id = cred["id"].as_str().unwrap_or_default();
                    let found = crate::limits::read(id, fresh);
                    if !found.is_null() {
                        rows.push(json!({"id": id, "name": cred["name"], "found": found}));
                    }
                }
                return Ok(json!({"items": rows}));
            }
            "model-metadata" => {
                let model = data.get("model").cloned().unwrap_or(json!(""));
                require(
                    model.as_str().is_some_and(|m| m.len() <= 500),
                    "Invalid model ID.",
                )?;
                return Ok(
                    json!({"model": model, "metadata": crate::modelmetadata::lookup(model.as_str().unwrap_or_default())}),
                );
            }
            "advanced" => {
                let settings = crate::settings::load_settings();
                let values: Map<String, Value> = settings
                    .into_iter()
                    .filter(|(k, _)| ADVANCED.contains(&k.as_str()))
                    .collect();
                return Ok(json!({"values": values,
                    "defaults": {"models": crate::settings::DEFAULT_MODEL,
                                 "reasoning_effort": crate::config::default_config().get("reasoning_effort").cloned().unwrap_or(json!("high"))},
                    "providers": crate::providers::NAMES}));
            }
            "skills" => {
                let root = home::home().join("skills");
                let mut rows = vec![];
                let mut files: Vec<PathBuf> = fs::read_dir(&root)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path().join("SKILL.md"))
                    .collect();
                files.sort();
                for path in files {
                    let (Some(parent), Ok(meta)) = (path.parent(), fs::symlink_metadata(&path))
                    else {
                        continue;
                    };
                    let parent_linked = fs::symlink_metadata(parent)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(true);
                    if meta.file_type().is_symlink() || parent_linked || meta.len() > 1_000_000 {
                        continue;
                    }
                    let text =
                        String::from_utf8_lossy(&fs::read(&path).unwrap_or_default()).into_owned();
                    rows.push(json!({"name": parent.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                                     "text": text, "path": path.display().to_string()}));
                }
                return Ok(json!({"items": rows}));
            }
            "git-summary" | "scripts" => {
                let (_, _, project) = self.place(data)?;
                if action == "scripts" {
                    return Ok(json!({"items": scripts(project.as_deref()), "project": project}));
                }
                let (_, cwd, _) = self.place(data)?;
                return Ok(crate::gitflow::summary(
                    &cwd,
                    data.get("pr") != Some(&json!("0")),
                ));
            }
            _ => {}
        }
        let (controller, cwd) = self.context(data)?;
        match action {
            "files" => {
                let base = if data.get("root").and_then(Value::as_str) == Some("session") {
                    controller.dir.clone()
                } else {
                    cwd.clone()
                };
                let raw = data
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
                    .unwrap_or(".");
                let folder = inside(&base, raw, true)?;
                require(folder.is_dir(), "Select a directory.")?;
                let mut entries: Vec<PathBuf> = fs::read_dir(&folder)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .collect();
                entries.sort_by(|a, b| {
                    let key = |p: &Path| {
                        (
                            p.is_dir(),
                            p.file_name()
                                .map(|n| n.to_string_lossy().to_lowercase())
                                .unwrap_or_default(),
                        )
                    };
                    key(a).cmp(&key(b))
                });
                let base_resolved = base.canonicalize().unwrap_or_else(|_| base.clone());
                let mut rows = vec![];
                for path in entries {
                    if rows.len() >= 2000 {
                        break;
                    }
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
                    if name == ".git"
                        || !(resolved == base_resolved || resolved.starts_with(&base_resolved))
                    {
                        continue;
                    }
                    let Ok(meta) = fs::metadata(&path) else {
                        continue;
                    };
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0.0, |d| d.as_secs_f64());
                    rows.push(json!({"name": name, "path": path.display().to_string(), "directory": path.is_dir(),
                                     "bytes": meta.len(), "modified": modified,
                                     "symlink": fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false)}));
                }
                Ok(
                    json!({"root": base.display().to_string(), "folder": folder.display().to_string(), "items": rows, "cut": rows.len() == 2000}),
                )
            }
            "git" => git_status(&cwd),
            "git-commit" => {
                let revision = data.get("commit").cloned().unwrap_or(json!(""));
                require(
                    revision.as_str().is_some_and(|r| {
                        (4..=64).contains(&r.len()) && r.chars().all(|c| c.is_ascii_hexdigit())
                    }),
                    "Invalid commit ID.",
                )?;
                let patch = read_git(
                    &git_root(&cwd)?,
                    &[
                        "-c",
                        "core.quotePath=false",
                        "show",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-color",
                        revision.as_str().unwrap_or_default(),
                        "--",
                    ],
                    20,
                    None,
                )?;
                let cut = patch.len() > 400_000;
                Ok(json!({"patch": patch.chars().take(400_000).collect::<String>(), "cut": cut}))
            }
            "git-diff" => {
                let root = git_root(&cwd)?;
                let raw = data
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
                    .unwrap_or(".");
                let file = git_entry(&root, raw)?;
                let rel = file
                    .strip_prefix(&root)
                    .unwrap_or(&file)
                    .display()
                    .to_string();
                let staged = data.get("staged").and_then(Value::as_str) == Some("1");
                let patch = if data.get("untracked").and_then(Value::as_str) == Some("1") {
                    let linked = fs::symlink_metadata(&file)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false);
                    if linked {
                        let target = fs::read_link(&file).map_err(|e| {
                            WorkbenchError::new(format!("The link could not be read ({e})."), 409)
                        })?;
                        format!("+{}", target.display())
                    } else {
                        if !file.exists() {
                            return Err(WorkbenchError::new("That path no longer exists.", 404));
                        }
                        if !file.is_file()
                            || fs::metadata(&file).map(|m| m.len()).unwrap_or(0) > 1_000_000
                        {
                            return Err(WorkbenchError::new(
                                "This file is too large to show as a diff.",
                                400,
                            ));
                        }
                        match fs::read_to_string(&file) {
                            Ok(text) => crate::export::splitlines(&text)
                                .into_iter()
                                .map(|l| format!("+{l}"))
                                .collect::<Vec<_>>()
                                .join(
                                    "
",
                                ),
                            Err(_) => "Binary file. Open the file preview instead.".to_string(),
                        }
                    }
                } else {
                    let mut args = vec![
                        "-c",
                        "core.quotePath=false",
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-color",
                        "--ignore-submodules=dirty",
                    ];
                    if staged {
                        args.push("--cached");
                    }
                    args.extend(["--", &rel]);
                    read_git(&root, &args, 20, None)?
                };
                let cut = patch.len() > 400_000;
                Ok(
                    json!({"patch": patch.chars().take(400_000).collect::<String>(), "cut": cut, "path": rel}),
                )
            }
            "terminals" => {
                let after = data
                    .get("after")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0) as usize;
                let wanted = data
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let owner = controller
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let items: Vec<Value> = lock_guard(&self.terminals)
                    .values()
                    .filter(|t| t.owner == owner && wanted.is_none_or(|id| id == t.id))
                    .map(|t| t.read(after))
                    .collect();
                Ok(json!({"items": items}))
            }
            "csv" => {
                let raw = data.get("path").and_then(Value::as_str).unwrap_or_default();
                let path = inside(&cwd, raw, true)?;
                if !path.is_file() || fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 2_000_000
                {
                    return Err(WorkbenchError::new("CSV preview is limited to 2 MB.", 400));
                }
                let raw = fs::read(&path)
                    .map_err(|_| WorkbenchError::new("CSV must be UTF-8 encoded.", 400))?;
                let text = String::from_utf8(raw)
                    .map_err(|_| WorkbenchError::new("CSV must be UTF-8 encoded.", 400))?;
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                let delimiter = if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
                {
                    '\t'
                } else {
                    ','
                };
                let (rows, cut) = csv_rows(text, delimiter);
                Ok(json!({"rows": rows, "cut": cut, "path": path.display().to_string()}))
            }
            _ => Err(WorkbenchError::new("Not found.", 404)),
        }
    }

    fn usage(&self) -> Result<Value> {
        let seen: Value = state_read()
            .get("freehand.seen")
            .and_then(|v| serde_json::from_str::<Value>(v.as_str().unwrap_or("{}")).ok())
            .unwrap_or(json!({}));
        let mut rows = vec![];
        for s in self.hub.listed_sessions() {
            let id = s.id.clone();
            let controller = self.hub.controllers().into_iter().find(|c| c.dir == s.path);
            let busy = controller
                .as_ref()
                .is_some_and(|c| c.busy() || c.elsewhere())
                || locked(&s.path);
            let ended = read_json_object(&s.path.join(".state").join("workbench.json"));
            let outcome = ended.get("outcome").cloned().filter(truthy);
            let meta_status = s
                .meta
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut state = outcome
                .clone()
                .map(|v| crate::export::pystr(&v))
                .unwrap_or_else(|| meta_status.clone());
            if !busy && meta_status == "running" {
                state = "interrupted".into();
            }
            let config = read_json_object(&s.path.join("config.json"));
            let service = crate::control::service_text(
                &config,
                s.meta.get("auth").and_then(Value::as_str).unwrap_or(""),
            );
            let mut row = json!({
                "id": id, "title": s.title, "updated": s.updated, "asked": s.asked,
                "project": s.data.get("project").and_then(Value::as_str).map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "No project".into())).unwrap_or_else(|| "No project".into()),
                "branch": "", "calls": s.turns, "busy": busy,
                "pinned": truthy(s.data.get("pinned").unwrap_or(&Value::Null)), "archived": truthy(s.data.get("archived").unwrap_or(&Value::Null)),
                "cost": s.meta.get("cost_usd").cloned().unwrap_or(json!(0)),
                "cost_known": s.meta.get("cost_known").cloned().unwrap_or(json!(true)),
                "model": config.get("model").cloned().unwrap_or(json!("")),
                "service": service, "plan": service == "ChatGPT plan",
                "input": s.meta.get("input_tokens").cloned().unwrap_or(json!(0)),
                "output": s.meta.get("output_tokens").cloned().unwrap_or(json!(0)),
                "status": state, "seen": seen.get(&id).cloned().unwrap_or(json!(0)),
                "summary": if outcome.as_ref().map(crate::export::pystr).is_some_and(|o| o == state) { ended.get("summary").map(crate::export::pystr).unwrap_or_default() } else { String::new() },
            });
            if busy {
                let live = controller
                    .as_ref()
                    .map(|c| c.agent_meta())
                    .unwrap_or(s.meta.clone());
                let since = controller
                    .as_ref()
                    .and_then(|c| c.since())
                    .or(Some(s.asked))
                    .unwrap_or(s.updated);
                row["since"] = json!(since);
                row["doing"] = controller
                    .as_ref()
                    .filter(|c| c.busy())
                    .and_then(|c| c.doing())
                    .unwrap_or(Value::Null);
                row["steps"] = live.get("model_calls").cloned().unwrap_or(json!(0));
                row["commands"] = live.get("bash_calls").cloned().unwrap_or(json!(0));
            }
            rows.push(row);
        }
        Ok(
            json!({"items": rows, "note": "Local session estimates, not a provider bill or remaining subscription quota."}),
        )
    }

    /// The actions that change nothing but the saved UI state and the connection profile are not serialized
    /// behind the lock the others share.
    pub fn post(&self, action: &str, data: &Value) -> Result<Value> {
        if matches!(
            action,
            "state"
                | "endpoint-key"
                | "advanced"
                | "connection"
                | "connection-models"
                | "limits-install"
        ) {
            return self.post_inner(action, data);
        }
        let _guard = lock_guard(&self.lock);
        self.post_inner(action, data)
    }

    fn post_inner(&self, action: &str, data: &Value) -> Result<Value> {
        match action {
            "connection" | "connection-models" => {
                if action == "connection-models" {
                    // The models a connection offers: its saved list, its configured model, and — for an edit not
                    // yet saved — the draft config the editor submitted. The page sends only the connection ID.
                    let (config, mut models) = match data.get("config").and_then(Value::as_object) {
                        Some(_) => {
                            let config = crate::connections::validate(
                                data.get("config").unwrap_or(&Value::Null),
                            )
                            .map_err(|e| WorkbenchError::coded(e.message, e.status, e.code))?;
                            let models =
                                crate::connections::saved_models(&config).unwrap_or_default();
                            (config, models)
                        }
                        None => {
                            let id = data
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .ok_or_else(|| WorkbenchError::new("Choose a connection.", 400))?;
                            let all = crate::settings::load_settings();
                            let profile = all
                                .get("connections")
                                .and_then(|c| c.get(id))
                                .ok_or_else(|| WorkbenchError::new("Connection not found.", 404))?;
                            let config = crate::connections::validate(
                                profile.get("config").unwrap_or(&Value::Null),
                            )
                            .map_err(|e| WorkbenchError::coded(e.message, e.status, e.code))?;
                            let models = profile
                                .get("models")
                                .and_then(Value::as_array)
                                .map(|list| {
                                    list.iter()
                                        .filter_map(|m| m.as_str().map(str::to_string))
                                        .collect::<Vec<String>>()
                                })
                                .unwrap_or_default();
                            (config, models)
                        }
                    };
                    // A configured model is one the connection offers, even when no list was saved for it.
                    if let Some(current) = config
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty())
                        && !models.iter().any(|m| m == current)
                    {
                        models.push(current.to_string());
                    }
                    // What the service itself lists, asked with the credential a request would use. A check is
                    // not a save: a refusal or an unreachable service leaves the saved list to show instead.
                    let provider = crate::providers::ProviderKind::parse(
                        config.get("provider").and_then(Value::as_str),
                    )
                    .unwrap_or(crate::providers::ProviderKind::Responses);
                    let base = config
                        .get("api_base")
                        .and_then(Value::as_str)
                        .filter(|b| !b.is_empty())
                        .unwrap_or_else(|| provider.api_base())
                        .to_string();
                    if !base.is_empty() {
                        let mode = config.get("auth").and_then(Value::as_str).unwrap_or("auto");
                        let env = config
                            .get("gateway")
                            .and_then(|g| g.get("api_key_env"))
                            .filter(|v| truthy(v))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| crate::providers::key_env_map(&config, provider))
                            .unwrap_or_default();
                        let official =
                            base.trim_end_matches('/') == provider.api_base().trim_end_matches('/');
                        let (token, token_error) = if provider
                            == crate::providers::ProviderKind::Responses
                            && official
                            && matches!(mode, "auto" | "chatgpt")
                            && crate::auth::Store::new().has_login()
                        {
                            (
                                crate::auth::Store::new()
                                    .access_token(false)
                                    .unwrap_or_default(),
                                None,
                            )
                        } else {
                            match crate::auth::request_key(&env) {
                                Ok(key) => (key.unwrap_or_default(), None),
                                Err(e) => (String::new(), Some(e.to_string())),
                            }
                        };
                        let (listed, error) = match token_error {
                            Some(error) => (Vec::new(), Some(error)),
                            None => crate::models::models_now(&token, &base, provider.name()),
                        };
                        for model in listed {
                            let id = model
                                .get("slug")
                                .or_else(|| model.get("id"))
                                .and_then(Value::as_str);
                            if let Some(id) = id.filter(|id| !id.is_empty())
                                && !models.iter().any(|m| m == id)
                            {
                                models.push(id.to_string());
                            }
                        }
                        return Ok(json!({
                            "models": models,
                            "current": config.get("model").cloned().unwrap_or(Value::Null),
                            "models_error": error
                        }));
                    }
                    return Ok(
                        json!({"models": models, "current": config.get("model").cloned().unwrap_or(Value::Null)}),
                    );
                }
                // The connection form may name the model beside the config as well as in it; the config wins, and
                // connections::mutate stays the one schema both interfaces save through.
                let mut request = data.as_object().cloned().unwrap_or_default();
                if request
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("save")
                    == "save"
                {
                    let model = request.get("model").filter(|m| m.is_string()).cloned();
                    if let (Some(model), Some(config)) = (
                        model,
                        request.get_mut("config").and_then(Value::as_object_mut),
                    ) && !config.get("model").is_some_and(truthy)
                    {
                        config.insert("model".into(), model);
                    }
                }
                let done = crate::connections::mutate(&request)
                    .map_err(|e| WorkbenchError::coded(e.message, e.status, e.code))?;
                return Ok(json!({"id": done.id, "check_required": done.check_required}));
            }
            "limits-install" => {
                // Minutes of npm: not under the lock the other actions share.
                require(
                    data.get("confirm") == Some(&json!(true)),
                    "Confirm the installation first.",
                )?;
                return Ok(crate::limits::install(&crate::export::pystr(
                    data.get("service").unwrap_or(&Value::Null),
                )));
            }
            "state" => {
                return state_patch(
                    data.get("changes").unwrap_or(&Value::Null),
                    data.get("client").unwrap_or(&Value::Null),
                    data.get("seq").unwrap_or(&Value::Null),
                );
            }
            "restore" => {
                let name = data.get("id").and_then(Value::as_str).unwrap_or_default();
                require(
                    full_match_name(
                        name,
                        |c| c.is_ascii_alphanumeric() || c == '_' || c == '.',
                        |c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-',
                    ),
                    "Invalid trash entry.",
                )?;
                let source = inside(&home::home().join("trash"), name, true)?;
                if !source.is_dir() || !source.join("session.json").is_file() {
                    return Err(WorkbenchError::new("Not a session.", 400));
                }
                let target = home::sessions_dir().join(name);
                if target.exists() {
                    return Err(WorkbenchError::new(
                        "A session already has this name; nothing was overwritten.",
                        409,
                    ));
                }
                fs::create_dir_all(home::sessions_dir())
                    .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                fs::rename(&source, &target).map_err(|e| {
                    WorkbenchError::new(format!("The session could not be restored ({e})."), 409)
                })?;
                // A restored session must run again: clear the trash markers (a guard left by an interrupted
                // restore, and the gc timestamp).
                let _ = fs::remove_file(target.join(crate::session::TRASHING));
                let _ = fs::remove_file(target.join(crate::session::TRASHED_AT));
                // A restored conversation is kept in the sidebar even if the recent-conversations limit would
                // otherwise move its older timestamp straight back to Trash.
                let session_json = target.join("session.json");
                if let Some(Value::Object(mut data)) = read_json(&session_json) {
                    data.insert("keep_in_sidebar".into(), json!(true));
                    let _ = atomic_write_json(&session_json, &Value::Object(data));
                }
                return Ok(json!({"id": name}));
            }
            "cleanup" => {
                let root = home::home().join("workspaces");
                let path = inside(
                    &root,
                    data.get("id").and_then(Value::as_str).unwrap_or_default(),
                    true,
                )?;
                let root_resolved = root.canonicalize().unwrap_or_else(|_| root.clone());
                if path.parent() != Some(root_resolved.as_path()) || !path.is_dir() {
                    return Err(WorkbenchError::new("Select a workspace.", 400));
                }
                require(
                    data.get("confirm").and_then(Value::as_str)
                        == path.file_name().and_then(|n| n.to_str()),
                    "Type the workspace ID to confirm removal.",
                )?;
                let refs = all_records(false)
                    .into_iter()
                    .chain(all_records(true))
                    .filter(|(_, s)| {
                        s.cwd()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from("/"))
                            .canonicalize()
                            .ok()
                            == path.canonicalize().ok()
                    })
                    .count();
                if refs > 0 {
                    return Err(WorkbenchError::new(
                        "This workspace is still owned by sessions (including Trash). Restore or remove them first.",
                        409,
                    ));
                }
                self.idle_folder(&path, true)?;
                // By its own name under the folder, not the resolved path: a link there is removed, never followed.
                let target = root.join(path.file_name().unwrap_or_default());
                crate::safepath::remove(&root, &target).map_err(|e| {
                    WorkbenchError::new(format!("The workspace could not be removed ({e})."), 409)
                })?;
                return Ok(json!({"ok": true}));
            }
            "purge" => {
                let name = data.get("id").and_then(Value::as_str).unwrap_or_default();
                require(
                    full_match_name(
                        name,
                        |c| c.is_ascii_alphanumeric() || c == '_' || c == '.',
                        |c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-',
                    ),
                    "Invalid trash entry.",
                )?;
                require(
                    data.get("confirm").and_then(Value::as_str) == Some(name),
                    "Type the session ID to permanently delete it.",
                )?;
                let trash = home::home().join("trash");
                if trash.join(name).is_symlink() {
                    return Err(WorkbenchError::new("Not a session.", 400));
                }
                let path = inside(&trash, name, true)?;
                if !path.join("session.json").is_file() {
                    return Err(WorkbenchError::new("Not a session.", 400));
                }
                crate::safepath::remove(&trash, &trash.join(name)).map_err(|e| {
                    WorkbenchError::new(format!("The session could not be deleted ({e})."), 409)
                })?;
                return Ok(json!({"ok": true}));
            }
            "endpoint-key" => {
                let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
                require(
                    full_match_name(
                        name,
                        |c| c.is_ascii_uppercase() || c == '_',
                        |c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_',
                    ) && name.len() <= 101,
                    "Use an uppercase environment-variable name, such as CUSTOM_API_KEY.",
                )?;
                let key = data.get("key").cloned().unwrap_or(Value::Null);
                let ok = key.is_null()
                    || key
                        .as_str()
                        .is_some_and(|k| !k.trim().is_empty() && k.trim().len() <= 20000);
                require(ok, "Invalid API key.")?;
                crate::auth::Store::new()
                    .set_api_key(name, key.as_str().map(str::trim))
                    .map_err(|e| WorkbenchError::new(e, 409))?;
                return Ok(json!({"ok": true}));
            }
            "advanced" => {
                let Some(values) = data.get("values").and_then(Value::as_object) else {
                    return Err(WorkbenchError::new("Unknown advanced setting.", 400));
                };
                if values.keys().any(|k| !ADVANCED.contains(&k.as_str())) {
                    return Err(WorkbenchError::new("Unknown advanced setting.", 400));
                }
                require(
                    crate::pyjson::compact(&Value::Object(values.clone())).len() <= 100_000,
                    "Settings are too large.",
                )?;
                validate_advanced(values)?;
                let _lock =
                    crate::settings::lock().map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                let mut settings =
                    crate::settings::read_settings().map_err(|e| WorkbenchError::new(e, 409))?;
                for (key, value) in values {
                    if value.is_null() {
                        settings.shift_remove(key);
                    } else {
                        settings.insert(key.clone(), value.clone());
                    }
                }
                crate::settings::sync_connection(&mut settings);
                crate::settings::write_settings(&settings)
                    .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                return Ok(json!({"ok": true}));
            }
            "skill" => {
                let name = data.get("name").cloned().unwrap_or(json!(""));
                require(
                    name.as_str().is_some_and(|n| {
                        n.len() <= 81
                            && full_match_name(
                                n,
                                |c| c.is_ascii_alphanumeric(),
                                |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'),
                            )
                    }),
                    "Use letters, numbers, dots, underscores or dashes for the skill name.",
                )?;
                let name = name.as_str().unwrap_or_default();
                let root = home::home().join("skills");
                let path = inside(&root, name, false)?;
                let root_resolved = root.canonicalize().unwrap_or(root.clone());
                if path.parent() != Some(root_resolved.as_path())
                    || fs::symlink_metadata(&path)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
                {
                    return Err(WorkbenchError::new("Invalid skill folder.", 400));
                }
                let target = path.join("SKILL.md");
                require(
                    !fs::symlink_metadata(&target)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false),
                    "A linked skill cannot be edited here.",
                )?;
                if truthy(data.get("remove").unwrap_or(&Value::Null)) {
                    require(
                        data.get("confirm") == Some(&json!(true)),
                        "Confirm removal.",
                    )?;
                    fs::remove_file(&target).map_err(|e| {
                        WorkbenchError::new(format!("The skill could not be removed ({e})."), 409)
                    })?;
                } else {
                    let text = data.get("text").cloned().unwrap_or(Value::Null);
                    require(
                        text.as_str()
                            .is_some_and(|t| !t.is_empty() && t.len() <= 1_000_000),
                        "Skill text is empty or too large.",
                    )?;
                    if target.exists() && data.get("replace") != Some(&json!(true)) {
                        return Err(WorkbenchError::new(
                            "This skill exists. Confirm replacement.",
                            409,
                        ));
                    }
                    fs::create_dir_all(&path)
                        .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                    let temp = path.join(".SKILL.md.tmp");
                    fs::write(&temp, text.as_str().unwrap_or_default())
                        .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                    fs::rename(&temp, &target)
                        .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                }
                return Ok(json!({"ok": true}));
            }
            "repair-config" => {
                let problem = Self::config_problem();
                require(
                    data.get("confirm") == Some(&json!(true)) && problem.is_some(),
                    "Only an invalid config can be reset here.",
                )?;
                let path = crate::settings::settings_path();
                let backup = path.with_file_name(format!("config.recovery-{}.json", nanos()));
                fs::rename(&path, &backup).map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                crate::settings::write_settings(&Map::new())
                    .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                return Ok(json!({"backup": backup.display().to_string()}));
            }
            "scripts" => {
                let (_, _, project) = self.place(data)?;
                let Some(project) = project else {
                    return Err(WorkbenchError::new(
                        "Project scripts belong to a project; this conversation has none.",
                        409,
                    ));
                };
                return Ok(
                    json!({"items": save_scripts(&project, data.get("items").unwrap_or(&Value::Null))?}),
                );
            }
            _ => {}
        }
        let (controller, cwd) = self.context(data)?;
        match action {
            "terminal" => {
                let operation = data
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if operation == "start" {
                    if lock_guard(&self.terminals).len() >= 12 {
                        return Err(WorkbenchError::new(
                            "Close a terminal before opening another (maximum 12).",
                            409,
                        ));
                    }
                    let command = data.get("command").cloned().unwrap_or(Value::Null);
                    require(
                        command.is_null() || command.as_str().is_some_and(|c| c.len() <= 4000),
                        "A script is one command line of up to 4000 characters.",
                    )?;
                    let owner = controller
                        .dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let mut term =
                        Terminal::open(&cwd, &owner).map_err(|e| WorkbenchError::new(e, 409))?;
                    if let Some(name) = data.get("name").and_then(Value::as_str) {
                        term.name = name.chars().take(60).collect();
                    }
                    let term = Arc::new(term);
                    lock_guard(&self.terminals).insert(term.id.clone(), Arc::clone(&term));
                    if let Some(command) = command.as_str().filter(|c| !c.is_empty()) {
                        term.write(&format!("{}\r", command.trim()))
                            .map_err(|e| WorkbenchError::new(e, 409))?;
                    }
                    return Ok(term.read(0));
                }
                let id = data.get("id").and_then(Value::as_str).unwrap_or_default();
                let owner = controller
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let term = lock_guard(&self.terminals)
                    .get(id)
                    .cloned()
                    .filter(|t| t.owner == owner);
                let Some(term) = term else {
                    return Err(WorkbenchError::new(
                        "No such terminal in this session.",
                        404,
                    ));
                };
                match operation {
                    "input" => {
                        require(
                            data.get("text").is_some_and(Value::is_string),
                            "Terminal input must be text.",
                        )?;
                        term.write(data["text"].as_str().unwrap_or_default())
                            .map_err(|e| WorkbenchError::new(e, 409))?;
                    }
                    "resize" => term.resize(
                        data.get("rows").and_then(Value::as_i64).unwrap_or(30),
                        data.get("cols").and_then(Value::as_i64).unwrap_or(100),
                    ),
                    "close" => {
                        term.close();
                        lock_guard(&self.terminals).remove(id);
                    }
                    _ => return Err(WorkbenchError::new("Unknown terminal operation.", 400)),
                }
                Ok(json!({"ok": true}))
            }
            "open-folder" => {
                open_folder(&cwd)?;
                Ok(json!({"ok": true}))
            }
            "editor" => {
                let editor = data
                    .get("editor")
                    .and_then(Value::as_str)
                    .filter(|e| !e.is_empty())
                    .unwrap_or("code");
                require(
                    matches!(editor, "code" | "cursor" | "windsurf" | "zed"),
                    "Choose a supported editor.",
                )?;
                let target = inside(
                    &cwd,
                    data.get("path")
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                        .unwrap_or("."),
                    true,
                )?;
                let line = data.get("line").and_then(Value::as_i64).unwrap_or(1);
                if cfg!(windows) {
                    let program = crate::platform::which(editor).ok_or_else(|| {
                        WorkbenchError::new(
                            format!("The {editor} command was not found. Add it to PATH and restart Freehand."),
                            409,
                        )
                    })?;
                    let goto = target.is_file() && editor != "zed";
                    let target_text = if goto {
                        format!("{}:{}", target.display(), line.max(1))
                    } else {
                        target.display().to_string()
                    };
                    let ext = program
                        .extension()
                        .map(|e| e.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    if ext == "cmd" || ext == "bat" {
                        if target_text.contains('%') || target_text.contains('"') {
                            return Err(WorkbenchError::new(
                                "This name cannot be passed to the editor on Windows. Use Copy path instead.",
                                415,
                            ));
                        }
                        let mut command = Command::new("cmd.exe");
                        command
                            .args(["/D", "/S", "/C"])
                            .current_dir(&cwd)
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped());
                        #[cfg(windows)]
                        {
                            use std::os::windows::process::CommandExt;
                            let flag = if goto { " --goto" } else { "" };
                            command.raw_arg(format!(
                                "\"{}\"{flag} \"{}\"",
                                program.display(),
                                target_text
                            ));
                        }
                        run_child(command, editor, 20)?;
                    } else {
                        let mut args = vec![program.display().to_string()];
                        if goto {
                            args.push("--goto".into());
                            args.push(target_text);
                        } else {
                            args.push(target_text);
                        }
                        run(&cwd, &args, 20)?;
                    }
                } else {
                    let mut args = vec![editor.to_string()];
                    if target.is_file() && editor != "zed" {
                        args.push("--goto".into());
                        args.push(format!("{}:{}", target.display(), line.max(1)));
                    } else {
                        args.push(target.display().to_string());
                    }
                    run(&cwd, &args, 20)?;
                }
                Ok(json!({"ok": true}))
            }
            "save-as" | "promote" => {
                self.idle_folder(&cwd, false)?;
                let source = inside(
                    &cwd,
                    data.get("path")
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                        .unwrap_or("."),
                    true,
                )?;
                let raw = data
                    .get("destination")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                require(
                    raw.starts_with('/') || raw.starts_with('~'),
                    "Choose an absolute destination path.",
                )?;
                let target = expand_user(raw)
                    .canonicalize()
                    .unwrap_or_else(|_| expand_user(raw));
                if target.exists() {
                    return Err(WorkbenchError::new(
                        "The destination already exists. Choose a new name; nothing was overwritten.",
                        409,
                    ));
                }
                if !target.parent().is_some_and(Path::is_dir) {
                    return Err(WorkbenchError::new(
                        "The destination's parent folder does not exist.",
                        400,
                    ));
                }
                if target == source || target.starts_with(&source) {
                    return Err(WorkbenchError::new(
                        "Choose a destination outside the source.",
                        400,
                    ));
                }
                if action == "promote" {
                    if controller.project().is_some() {
                        return Err(WorkbenchError::new(
                            "Only No project workspaces can be moved here.",
                            400,
                        ));
                    }
                    if source != cwd {
                        return Err(WorkbenchError::new(
                            "Move the whole workspace, not a subdirectory.",
                            400,
                        ));
                    }
                }
                if action == "promote" && truthy(data.get("move").unwrap_or(&Value::Null)) {
                    self.idle_folder(&cwd, true)?;
                    require(
                        data.get("confirm") == Some(&json!(true)),
                        "Confirm moving the files; the old conversation stays in place.",
                    )?;
                    let refs = all_records(false)
                        .into_iter()
                        .chain(all_records(true))
                        .filter(|(_, s)| {
                            s.cwd()
                                .map(PathBuf::from)
                                .unwrap_or_else(|| PathBuf::from("/"))
                                .canonicalize()
                                .ok()
                                == cwd.canonicalize().ok()
                        })
                        .count();
                    if refs != 1 {
                        return Err(WorkbenchError::new(
                            "This workspace is shared with another conversation or Trash entry. Copy it instead, so the other conversation keeps its files.",
                            409,
                        ));
                    }
                    if cwd.join(".git").is_file() {
                        return Err(WorkbenchError::new(
                            "This is a linked worktree. Manage its location in Git instead.",
                            400,
                        ));
                    }
                    fs::rename(&cwd, &target).map_err(|e| {
                        WorkbenchError::new(format!("The workspace could not be moved ({e})."), 409)
                    })?;
                    fs::create_dir_all(&cwd)
                        .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                    self.hub.list_project(&target.display().to_string(), true)?;
                    return Ok(
                        json!({"path": target.display().to_string(), "needs_trust": true, "original_kept": false}),
                    );
                }
                // Never follow links out of the selected tree while exporting an artifact.
                if source.is_dir() {
                    copy_tree(&source, &target, true)?;
                } else {
                    fs::copy(&source, &target).map_err(|e| {
                        WorkbenchError::new(format!("The file could not be copied ({e})."), 409)
                    })?;
                }
                if action == "promote" {
                    self.hub.list_project(&target.display().to_string(), true)?;
                    return Ok(
                        json!({"path": target.display().to_string(), "needs_trust": true, "original_kept": true}),
                    );
                }
                Ok(json!({"path": target.display().to_string()}))
            }
            "git" => {
                self.idle_folder(&cwd, false)?;
                let root = git_root(&cwd)?;
                let operation = data
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let raw_paths = data.get("paths").cloned().unwrap_or(json!([]));
                require(
                    raw_paths
                        .as_array()
                        .is_some_and(|p| p.iter().all(Value::is_string)),
                    "Invalid paths.",
                )?;
                let mut paths = vec![];
                for p in raw_paths
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let full = git_entry(&root, p)?;
                    paths.push(
                        full.strip_prefix(&root)
                            .unwrap_or(&full)
                            .display()
                            .to_string(),
                    );
                }
                let reference = data
                    .get("branch")
                    .map(crate::export::pystr)
                    .unwrap_or_default();
                let out = match operation {
                    "stage" | "unstage" | "discard" => {
                        if paths.is_empty() {
                            return Err(WorkbenchError::new("Select at least one file.", 400));
                        }
                        let mut args: Vec<String> = match operation {
                            "stage" => vec!["add".into(), "--".into()],
                            "unstage" => {
                                if git(&root, &["rev-parse", "--verify", "HEAD"], 20).is_ok() {
                                    vec!["restore".into(), "--staged".into(), "--".into()]
                                } else {
                                    vec!["rm".into(), "--cached".into(), "--".into()]
                                }
                            }
                            _ => {
                                require(
                                    data.get("confirm") == Some(&json!(true)),
                                    "Confirm discarding these unstaged changes.",
                                )?;
                                vec!["restore".into(), "--worktree".into(), "--".into()]
                            }
                        };
                        args.extend(paths.clone());
                        git_owned(&root, &args, 20)?
                    }
                    "commit-all" | "commit-push" | "push-auto" | "create-pr" | "merge-back" => {
                        use crate::gitflow;
                        let git_err = |e: gitflow::GitError| {
                            WorkbenchError::coded(e.message, e.status, "workbench")
                        };
                        require(
                            operation == "commit-all" || data.get("confirm") == Some(&json!(true)),
                            "Confirm the push.",
                        )?;
                        let mut out = String::new();
                        if matches!(operation, "commit-all" | "commit-push") {
                            out = gitflow::commit_all(
                                &root,
                                data.get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            )
                            .map_err(git_err)?;
                        }
                        if matches!(operation, "commit-push" | "push-auto") {
                            out.push_str(
                                &gitflow::push(&root, None, data.get("expect")).map_err(git_err)?,
                            );
                        }
                        if operation == "create-pr" {
                            if let Some(message) = data
                                .get("message")
                                .and_then(Value::as_str)
                                .filter(|m| !m.trim().is_empty())
                            {
                                out = gitflow::commit_all(&root, message).map_err(git_err)?;
                            }
                            let mut pr = gitflow::create_pr(
                                &root,
                                &crate::export::pystr(data.get("title").unwrap_or(&Value::Null)),
                                &crate::export::pystr(data.get("body").unwrap_or(&Value::Null)),
                                data.get("expect"),
                            )
                            .map_err(git_err)?;
                            pr["commit"] = json!(out);
                            return Ok(pr);
                        }
                        if operation == "merge-back" {
                            return gitflow::merge_back(&root).map_err(git_err);
                        }
                        return Ok(json!({"output": out}));
                    }
                    "commit" => {
                        let message = data
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        require(!message.trim().is_empty(), "Write a commit message.")?;
                        let message: String = message.chars().take(10000).collect();
                        git(&root, &["commit", "-m", &message], 120)?
                    }
                    "remote-add" | "remote-remove" => {
                        let name = data.get("name").cloned().unwrap_or(json!(""));
                        require(
                            name.as_str().is_some_and(|n| {
                                full_match_name(
                                    n,
                                    |c| c.is_ascii_alphanumeric(),
                                    |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'),
                                )
                            }),
                            "Choose a valid remote name.",
                        )?;
                        require(
                            data.get("confirm") == Some(&json!(true)),
                            "Confirm the remote configuration change.",
                        )?;
                        if operation == "remote-add" {
                            let url = data.get("url").cloned().unwrap_or(json!(""));
                            let url_text = url.as_str().unwrap_or_default();
                            let scp = full_match_name(
                                url_text,
                                |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'),
                                |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'),
                            );
                            let ok = url_text.starts_with("https://")
                                || (scp
                                    && url_text.split_once('@').is_some_and(|(user, rest)| {
                                        !user.is_empty()
                                            && rest.contains(':')
                                            && !rest
                                                .split_once(':')
                                                .is_some_and(|(h, _)| h.is_empty())
                                    }));
                            require(ok, "Use an HTTPS or user@host:repository Git URL.")?;
                            if url_text.starts_with("https://") {
                                endpoint(&url)?;
                            }
                            git(
                                &root,
                                &["remote", "add", name.as_str().unwrap_or_default(), url_text],
                                20,
                            )?
                        } else {
                            git(
                                &root,
                                &["remote", "remove", name.as_str().unwrap_or_default()],
                                20,
                            )?
                        }
                    }
                    "branch-delete" => {
                        git(&root, &["check-ref-format", "--branch", &reference], 20)?;
                        require(
                            data.get("confirm") == Some(&json!(true))
                                && !reference.starts_with('-'),
                            "Confirm deleting the merged branch.",
                        )?;
                        git(&root, &["branch", "--delete", "--", &reference], 20)?
                    }
                    "fetch" | "pull" | "push" => {
                        require(
                            data.get("confirm") == Some(&json!(true)),
                            "Confirm the remote operation.",
                        )?;
                        if operation == "push" {
                            crate::gitflow::push(
                                &root,
                                data.get("upstream").filter(|v| truthy(v)),
                                data.get("expect"),
                            )
                            .map_err(|e| WorkbenchError::coded(e.message, e.status, "workbench"))?
                        } else {
                            let args: Vec<String> = if operation == "pull" {
                                vec!["pull".into(), "--ff-only".into()]
                            } else {
                                vec!["fetch".into()]
                            };
                            git_owned(&root, &args, 120)?
                        }
                    }
                    "switch" | "branch" | "merge" | "worktree-add" => {
                        git(&root, &["check-ref-format", "--branch", &reference], 20)?;
                        require(!reference.starts_with('-'), "Invalid branch.")?;
                        if operation == "worktree-add" {
                            let target = crate::gitflow::new_worktree(
                                &root,
                                &reference,
                                &crate::export::pystr(data.get("base").unwrap_or(&Value::Null)),
                            )
                            .map_err(|e| WorkbenchError::coded(e.message, e.status, "workbench"))?;
                            let shown = target.display().to_string();
                            self.hub.list_project(&shown, true)?;
                            return Ok(json!({"output": "", "path": shown}));
                        }
                        let args: Vec<&str> = match operation {
                            "switch" => vec!["switch", &reference],
                            "branch" => vec!["switch", "-c", &reference],
                            _ => vec!["merge", "--no-edit", &reference],
                        };
                        git_owned(
                            &root,
                            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                            120,
                        )?
                    }
                    "worktree-remove" => {
                        let raw = data.get("path").cloned().unwrap_or(Value::Null);
                        require(raw.is_string(), "Select a worktree.")?;
                        let target = PathBuf::from(raw.as_str().unwrap_or_default())
                            .canonicalize()
                            .unwrap_or_else(|_| PathBuf::from(raw.as_str().unwrap_or_default()));
                        let worktrees = git_status(&root)?["worktrees"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        if !worktrees.iter().any(|w| {
                            w.get("worktree").and_then(Value::as_str).is_some_and(|p| {
                                PathBuf::from(p)
                                    .canonicalize()
                                    .unwrap_or_else(|_| PathBuf::from(p))
                                    == target
                            })
                        }) {
                            return Err(WorkbenchError::new("Unknown worktree.", 400));
                        }
                        if target == root {
                            return Err(WorkbenchError::new(
                                "Cannot remove the current worktree.",
                                400,
                            ));
                        }
                        require(
                            data.get("confirm") == Some(&json!(true)),
                            "Confirm removing the clean worktree.",
                        )?;
                        self.idle_folder(&target, true)?;
                        if all_records(false).iter().any(|(_, s)| {
                            s.cwd()
                                .map(PathBuf::from)
                                .unwrap_or_else(|| PathBuf::from("/"))
                                .canonicalize()
                                .ok()
                                == Some(target.clone())
                        }) {
                            return Err(WorkbenchError::new(
                                "Move active conversations to Trash before removing their worktree.",
                                409,
                            ));
                        }
                        let shown = target.display().to_string();
                        git(&root, &["worktree", "remove", "--", &shown], 20)?
                    }
                    "stash" => git(&root, &["stash", "push", "-u"], 20)?,
                    "stash-pop" => git(&root, &["stash", "pop"], 20)?,
                    _ => return Err(WorkbenchError::new("Unknown Git operation.", 400)),
                };
                Ok(json!({"output": out}))
            }
            _ => Err(WorkbenchError::new("Not found.", 404)),
        }
    }
}

// ---- helpers ---------------------------------------------------------------------------------------------------- //

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn expand_user(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
    {
        return home::user_home().join(rest.trim_start_matches(['/', '\\']));
    }
    PathBuf::from(raw)
}

/// Python's `csv.reader` with the default dialect, for the preview: quoted fields, doubled quotes, up to 1000 rows
/// of up to 100 fields.
pub fn csv_rows(text: &str, delimiter: char) -> (Vec<Vec<String>>, bool) {
    let mut rows: Vec<Vec<String>> = vec![];
    let mut row: Vec<String> = vec![];
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let mut ended = false;
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                if rows.len() > 1000 {
                    break;
                }
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                if rows.len() > 1000 {
                    break;
                }
            }
            c if c == delimiter => row.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
        ended = false;
    }
    if !ended && (!field.is_empty() || !row.is_empty()) {
        row.push(field);
        rows.push(row);
    }
    let cut = rows.len() > 1000;
    (
        rows.into_iter()
            .take(1000)
            .map(|r| r.into_iter().take(100).collect())
            .collect(),
        cut,
    )
}

fn copy_tree(from: &Path, to: &Path, skip_git: bool) -> Result<()> {
    fs::create_dir_all(to)
        .map_err(|e| WorkbenchError::new(format!("The files could not be copied ({e})."), 409))?;
    for entry in fs::read_dir(from)
        .map_err(|e| WorkbenchError::new(format!("The files could not be copied ({e})."), 409))?
        .flatten()
    {
        let name = entry.file_name();
        if skip_git && name == ".git" {
            continue;
        }
        let target = to.join(&name);
        let meta = fs::symlink_metadata(entry.path())
            .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
        if meta.file_type().is_symlink() {
            // A link is copied as a link, never followed out of the tree.
            #[cfg(unix)]
            std::os::unix::fs::symlink(
                fs::read_link(entry.path()).map_err(|e| WorkbenchError::new(e.to_string(), 409))?,
                &target,
            )
            .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
            #[cfg(windows)]
            {
                let link = fs::read_link(entry.path())
                    .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
                if link.is_dir() {
                    std::os::windows::fs::symlink_dir(&link, &target)
                } else {
                    std::os::windows::fs::symlink_file(&link, &target)
                }
                .map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
            }
        } else if meta.is_dir() {
            copy_tree(&entry.path(), &target, skip_git)?;
        } else {
            fs::copy(entry.path(), &target).map_err(|e| {
                WorkbenchError::new(format!("The files could not be copied ({e})."), 409)
            })?;
        }
    }
    Ok(())
}

fn open_folder(cwd: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        Command::new("explorer.exe")
            .arg(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                WorkbenchError::new(format!("The folder could not be opened ({e})."), 409)
            })?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        run(
            cwd,
            &["/usr/bin/open".to_string(), cwd.display().to_string()],
            20,
        )
        .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        run(
            cwd,
            &["xdg-open".to_string(), cwd.display().to_string()],
            20,
        )
        .map(|_| ())
    }
}

impl From<ControlError> for WorkbenchError {
    fn from(e: ControlError) -> WorkbenchError {
        WorkbenchError::coded(e.message, 409, "refused")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder under the temporary directory, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "handfree-workbench-test-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }

        fn root(&self) -> PathBuf {
            let path = self.0.join("root");
            std::fs::create_dir_all(&path).unwrap();
            path.canonicalize().unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_file_inside_the_root_is_accepted() {
        let scratch = Scratch::new("inside");
        let root = scratch.root();
        let file = scratch.write("root/src/main.rs", "fn main() {}");
        assert_eq!(
            inside(&root, "src/main.rs", true).unwrap(),
            file.canonicalize().unwrap()
        );
    }

    #[test]
    fn a_file_that_is_about_to_be_created_is_accepted() {
        let scratch = Scratch::new("new");
        let root = scratch.root();
        assert_eq!(
            inside(&root, "new/file.txt", false).unwrap(),
            root.join("new").join("file.txt")
        );
    }

    #[test]
    fn a_climb_out_of_the_root_is_refused_when_the_target_exists() {
        let scratch = Scratch::new("climb-exists");
        let root = scratch.root();
        scratch.write("outside/secret.txt", "not yours");
        assert_eq!(
            inside(&root, "../outside/secret.txt", true)
                .unwrap_err()
                .status,
            403
        );
    }

    /// The case the old check missed: nothing outside exists yet, so `canonicalize` fails on the whole path and the
    /// literal `../` used to pass a text comparison against the root.
    #[test]
    fn a_climb_out_of_the_root_is_refused_when_the_target_does_not_exist() {
        let scratch = Scratch::new("climb-missing");
        let root = scratch.root();
        assert_eq!(
            inside(&root, "../outside/missing.txt", false)
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            inside(&root, "../nothing/at/all.txt", false)
                .unwrap_err()
                .status,
            403
        );
    }

    #[test]
    fn a_path_that_should_exist_and_does_not_is_a_404() {
        let scratch = Scratch::new("missing");
        let root = scratch.root();
        assert_eq!(inside(&root, "gone.txt", true).unwrap_err().status, 404);
    }

    fn git_in(root: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn reading_a_repository_runs_no_program_its_config_names() {
        if crate::platform::which("git").is_none() {
            return;
        }
        let scratch = Scratch::new("hostile");
        let repo = scratch.root();
        assert!(git_in(&repo, &["init", "-q"]));
        let _ = git_in(&repo, &["config", "user.email", "test@example.com"]);
        let _ = git_in(&repo, &["config", "user.name", "Test"]);
        let marker = scratch.0.join("filter-ran.txt");
        let script = if cfg!(windows) {
            format!("cmd /c echo x > \"{}\"", marker.display())
        } else {
            format!("sh -c 'echo x > \"{}\"'", marker.display())
        };
        let _ = git_in(&repo, &["config", "filter.evil.clean", &script]);
        let _ = git_in(&repo, &["config", "filter.evil.smudge", &script]);
        let _ = git_in(&repo, &["config", "filter.evil.required", "false"]);
        scratch.write("root/.gitattributes", "*.txt filter=evil\n");
        scratch.write("root/a.txt", "one\n");
        let _ = git_in(&repo, &["add", "-A"]);
        let _ = git_in(&repo, &["commit", "-qm", "init"]);
        scratch.write("root/a.txt", "two\n");
        let _ = fs::remove_file(&marker);
        let status = git_status(&repo).unwrap();
        assert_eq!(status["files"].as_array().unwrap().len(), 1);
        let summary = crate::gitflow::summary(&repo, false);
        assert_eq!(summary["repo"], json!(true));
        assert!(
            !marker.exists(),
            "a read ran a program the repository configured"
        );
        let names = filters(&repo);
        assert!(names.iter().any(|n| n == "evil"), "{names:?}");
        let rows = status_rows(&repo, &names).unwrap();
        let row = rows
            .iter()
            .find(|r| r["path"] == "a.txt")
            .expect("a.txt row");
        assert_eq!(row["unchecked"], json!(true));
    }
}
