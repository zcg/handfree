//! `handfree web`: the sessions of this machine in a browser window.
//!
//! A small HTTP/1.1 server on the loopback interface, standard library only. It serves the page in src/web/ and a
//! JSON API over the same sessions the command line uses (control.rs runs them), with one stream of events per
//! session (server-sent events).
//!
//! Whoever can call this API can run commands as you, so three things keep it to the person who started it:
//! - it listens on 127.0.0.1 only;
//! - every API request needs the token made at startup. The address `handfree web` opens carries it once; the page
//!   keeps it in this origin's storage and sends it in an Authorization header. URLs the browser loads itself
//!   (images, PDFs, EventSource, the UI bootstrap) use short-lived, path-scoped tickets instead;
//! - the Host header must be this server's own, so a foreign name that was pointed at 127.0.0.1 (DNS rebinding) is
//!   refused, and a request that changes something must come from this server's own page (Origin).

use crate::config::truthy;
use crate::control::{self, ControlError, Controller, IMAGES_MAX};
use crate::home;
use crate::platform;
use crate::pyjson;
use crate::session;
use crate::settings;
use crate::workbench::{self, HubApi, Workbench, WorkbenchError};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Every file of the page, read once at startup: the page a server hands out is the one it was started with, so an
/// update on disk does not pair a new page with the old API until the server restarts.
struct Assets {
    files: HashMap<String, (&'static str, &'static [u8])>,
}

const TYPES: [(&str, &str); 4] = [
    ("html", "text/html; charset=utf-8"),
    ("js", "text/javascript; charset=utf-8"),
    ("css", "text/css; charset=utf-8"),
    ("svg", "image/svg+xml"),
];

/// The page and its assets, **embedded**: a binary that reads them from `CARGO_MANIFEST_DIR` only works on the
/// machine that compiled it, and a release is compiled on a runner whose paths are not on your disk.
macro_rules! page {
    ($name:literal, $kind:literal) => {
        (
            $name,
            $kind,
            include_bytes!(concat!("web/", $name)).as_slice(),
        )
    };
}

const PAGE_FILES: [(&str, &str, &[u8]); 38] = [
    page!("index.html", "html"),
    page!("auth.js", "js"),
    page!("app.js", "js"),
    page!("app.css", "css"),
    page!("favicon.svg", "svg"),
    page!("file-icons.css", "css"),
    page!("file-icons.js", "js"),
    page!("i18n.js", "js"),
    page!("locale-de.js", "js"),
    page!("locale-es.js", "js"),
    page!("locale-fr.js", "js"),
    page!("locale-id.js", "js"),
    page!("locale-it.js", "js"),
    page!("locale-ja.js", "js"),
    page!("locale-ko.js", "js"),
    page!("locale-pl.js", "js"),
    page!("locale-pt-BR.js", "js"),
    page!("locale-ru.js", "js"),
    page!("locale-tr.js", "js"),
    page!("locale-uk.js", "js"),
    page!("locale-vi.js", "js"),
    page!("locale-zh-TW.js", "js"),
    page!("logo-on-dark.svg", "svg"),
    page!("logo-on-light.svg", "svg"),
    page!("md.js", "js"),
    page!("panels.css", "css"),
    page!("panels.js", "js"),
    page!("pen.js", "js"),
    page!("splash.js", "js"),
    page!("splash.svg", "svg"),
    page!("state.js", "js"),
    page!("suggestions.js", "js"),
    page!("terminal.js", "js"),
    page!("timeline.js", "js"),
    page!("welcome-motion.js", "js"),
    page!("welcome-tagline.svg", "svg"),
    page!("workbench.css", "css"),
    page!("workbench.js", "js"),
];

impl Assets {
    fn load() -> Assets {
        let mut files = HashMap::new();
        for (name, kind, data) in PAGE_FILES {
            let path = if name == "index.html" {
                "/".to_string()
            } else {
                format!("/{name}")
            };
            let kind = TYPES
                .iter()
                .find(|(ext, _)| *ext == kind)
                .map(|(_, t)| *t)
                .unwrap_or("application/octet-stream");
            files.insert(path, (kind, data));
        }
        Assets { files }
    }

    fn get(&self, path: &str) -> Option<(&'static str, &'static [u8])> {
        self.files.get(path).copied()
    }
}

/// The page with the chosen theme already on it: the opening animation and the first paint come before the
/// script that asks for the settings, and would otherwise be in the system's colours.
fn themed(page: &[u8]) -> Vec<u8> {
    let theme = settings::load_settings()
        .get("web_theme")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or("dark")
        .to_string();
    if !matches!(theme.as_str(), "light" | "dark") {
        return page.to_vec();
    }
    let needle = b"<html lang=\"en\">";
    let replacement = format!("<html lang=\"en\" data-theme=\"{theme}\">");
    match page.windows(needle.len()).position(|w| w == needle) {
        Some(at) => {
            let mut out = page[..at].to_vec();
            out.extend_from_slice(replacement.as_bytes());
            out.extend_from_slice(&page[at + needle.len()..]);
            out
        }
        None => page.to_vec(),
    }
}

const PING: Duration = Duration::from_secs(15);
/// Connections handled at once. A page keeps an event stream open for as long as it is open, so the ceiling is far
/// above what a person's windows need and well below what a local process can ask for: every connection is a
/// thread, and nothing about asking for one says the token is right.
const CONNECTIONS_MAX: usize = 256;
const BODY_MAX: u64 = 64_000_000;
/// The request line and every header line together may not exceed this. `read_line` grows its string until a
/// newline arrives, so without a bound a client that never sends one buys the process unbounded memory — and
/// `read_request` runs before the token is checked, so a local process without the token can reach it.
const HEAD_MAX: usize = 64 * 1024;
/// One request line, or one header line.
const LINE_MAX: usize = 8 * 1024;
/// Prepared attachments and local file previews: what one image may be once it is ready to send.
const IMAGE_MAX: usize = crate::attachments::OUTPUT_MAX;
const FILES_MAX: usize = 20000;
const MAX_LISTED: usize = 60;
/// Keep recently viewed histories warm without polling every chat ever opened.
const MAX_IDLE_CONTROLLERS: usize = 8;
const DOWNLOAD_MAX: u64 = 100_000_000;
const TEXT_PREVIEW_MAX: u64 = 2_000_000;
const PREVIEW_MAX: u64 = 30_000_000;

/// The page's own slash commands: a command file or skill of the same name does not take their place.
const PAGE_COMMANDS: [&str; 17] = [
    "new", "model", "effort", "diff", "undo", "rewind", "context", "rename", "export", "copy",
    "mcp", "skills", "login", "settings", "help", "pin", "archive",
];

/// What the page may change in config.json, and the values each takes (null: back to the default).
fn setting_choices(key: &str) -> Option<Vec<Value>> {
    let choices: &[Value] = match key {
        "show_thinking" => &[Value::Null, json!("titles"), json!("full"), json!("off")],
        "web_theme" => &[Value::Null, json!("system"), json!("light"), json!("dark")],
        "notify" => &[Value::Null, json!("bell"), json!("system"), json!("off")],
        "progress_updates" | "next_question" | "request_user_input" => {
            &[Value::Null, json!(false), json!(true)]
        }
        _ => return None,
    };
    Some(choices.to_vec())
}

const PREVIEW_FILES: [&str; 10] = [
    "pdf", "png", "jpg", "jpeg", "gif", "webp", "tif", "tiff", "bmp", "heic",
];
const OPEN_FILES: [&str; 24] = [
    "pdf", "png", "jpg", "jpeg", "gif", "webp", "tif", "tiff", "bmp", "heic", "txt", "md", "csv",
    "tsv", "json", "log", "rtf", "docx", "xlsx", "pptx", "odt", "ods", "odp", "svg",
];
const EDITOR_FILES: [&str; 46] = [
    "txt", "md", "markdown", "json", "jsonl", "log", "csv", "tsv", "yaml", "yml", "toml", "ini",
    "cfg", "xml", "svg", "css", "scss", "less", "js", "mjs", "cjs", "jsx", "ts", "tsx", "py",
    "pyi", "rb", "go", "rs", "java", "c", "h", "cpp", "hpp", "cs", "swift", "kt", "sh", "bash",
    "zsh", "sql", "r", "vue", "svelte", "html", "htm",
];

/// An error the page is told about: its status and its JSON payload.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub payload: Value,
}

impl ApiError {
    pub fn new(status: u16, message: &str) -> ApiError {
        ApiError {
            status,
            payload: json!({"error": message, "code": "error"}),
        }
    }

    pub fn coded(status: u16, message: &str, code: &str) -> ApiError {
        ApiError {
            status,
            payload: json!({"error": message, "code": code}),
        }
    }

    pub fn with(status: u16, message: &str, code: &str, extra: &[(&str, Value)]) -> ApiError {
        let mut payload = json!({"error": message, "code": code});
        if let Some(map) = payload.as_object_mut() {
            for (k, v) in extra {
                map.insert((*k).to_string(), v.clone());
            }
        }
        ApiError { status, payload }
    }
}

type Api<T> = std::result::Result<T, ApiError>;

impl From<WorkbenchError> for ApiError {
    fn from(e: WorkbenchError) -> ApiError {
        ApiError {
            status: e.status,
            payload: json!({"error": e.message, "code": e.code}),
        }
    }
}

impl From<String> for ApiError {
    fn from(message: String) -> ApiError {
        ApiError::coded(409, &message, "refused")
    }
}

impl From<ControlError> for ApiError {
    fn from(e: ControlError) -> ApiError {
        ApiError {
            status: 409,
            payload: json!({"error": e.message, "code": "refused", "detail": e.detail}),
        }
    }
}

fn service_text(cfg: &Map<String, Value>, auth_kind: &str) -> String {
    control::service_text(cfg, auth_kind)
}

/// The saved connections, by id, under the names the picker and the composer show them by.
fn connection_names(settings: &Map<String, Value>) -> Value {
    let mut names = Map::new();
    if let Some(profiles) = settings.get("connections").and_then(Value::as_object) {
        for (id, profile) in profiles {
            if let Some(name) = profile.get("name").and_then(Value::as_str) {
                names.insert(id.clone(), json!(name));
            }
        }
    }
    Value::Object(names)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a name is one of the images kept with a session (`0001.png`): four digits and a known extension.
fn is_picture(name: &str) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    stem.len() == 4
        && stem.chars().all(|c| c.is_ascii_digit())
        && matches!(ext, "png" | "jpg" | "gif" | "webp")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = vec![];
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(text: &str, keep: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || b"-_.~".contains(&byte)
            || keep.as_bytes().contains(&byte)
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---- files a reply links to -------------------------------------------------------------------------------------- //

/// Use the session's actual cwd (also for No project), never the server's launch directory.
///
/// Resolve symlinks before checking the same roots and registered Git worktrees used for reply images.
/// A link in a reply is not permission to read or open unrelated files elsewhere on the machine.
pub(crate) fn linked_file(controller: &Controller, raw: &str) -> Api<PathBuf> {
    resolve_linked(&controller.workdir(), &controller.dir, raw)
}

/// What a reply link is told when it resolves outside every root, and when a path inside one is not there.
fn outside() -> ApiError {
    ApiError::new(
        404,
        "This file is outside the session's working directory, its Git worktrees, and the session or temporary directories.",
    )
}

fn missing() -> ApiError {
    ApiError::new(404, "This file no longer exists, or is not a regular file.")
}

/// The roots a reply may reach: the workdir, the session's own directory and the temporary directory, which is
/// where a screenshot the model just took lives.
fn resolve_linked(workdir: &Path, session_dir: &Path, raw: &str) -> Api<PathBuf> {
    let workdir = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let roots = [
        workdir.clone(),
        session_dir
            .canonicalize()
            .unwrap_or_else(|_| session_dir.to_path_buf()),
        std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir()),
        PathBuf::from("/tmp"),
    ];
    resolve_linked_in(&workdir, &roots, raw)
}

/// Recheck the canonical path from the authorized root, without following any further links.
fn checked_reply_file(root: &Path, path: &Path) -> Option<PathBuf> {
    let checked = crate::safepath::check_within(root, path, false).ok()?;
    if checked != path {
        return None;
    }
    let info = fs::symlink_metadata(&checked).ok()?;
    info.file_type().is_file().then_some(checked)
}

fn realpath_loose(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(real) = parent.canonicalize()
    {
        return real.join(name);
    }
    path.to_path_buf()
}

/// `resolve_linked` with the roots spelled out, so the check itself can be exercised without a session.
fn resolve_linked_in(workdir: &Path, roots: &[PathBuf], raw: &str) -> Api<PathBuf> {
    let bad = || ApiError::new(400, "That is not a local file path.");
    if raw.is_empty() || raw.chars().any(|c| (c as u32) < 32) {
        return Err(bad());
    }
    let mut raw = raw.to_string();
    if raw.to_lowercase().starts_with("file:") {
        let rest = &raw[5..];
        let after = rest.trim_start_matches('/');
        let (netloc, path) = match after.find('/') {
            Some(at) => (&after[..at], format!("/{}", &after[at + 1..])),
            None => (after, String::new()),
        };
        if !matches!(netloc, "" | "localhost") || !path.starts_with('/') {
            return Err(bad());
        }
        raw = path;
        let bytes = raw.as_bytes();
        if cfg!(windows)
            && bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && bytes[3] == b'/'
        {
            raw = raw[1..].to_string();
        }
    } else if let Some(colon) = raw.find(':') {
        let scheme = &raw[..colon];
        let drive = cfg!(windows)
            && scheme.len() == 1
            && scheme.chars().all(|c| c.is_ascii_alphabetic())
            && raw[colon + 1..].starts_with(['/', char::from(92)]);
        let looks_like_scheme = !scheme.is_empty()
            && scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
        if looks_like_scheme && !drive {
            return Err(bad());
        }
    }
    let raw = percent_decode(&raw);
    if raw.starts_with("//") || raw.starts_with('\\') || raw.chars().any(|c| (c as u32) < 32) {
        return Err(bad());
    }
    let source = workbench::expand_user(&raw);
    let path = if source.is_absolute() {
        source.clone()
    } else {
        workdir.join(&source)
    };
    let canonical = realpath_loose(&path);
    let root = roots
        .iter()
        .find(|r| canonical == **r || canonical.starts_with(r))
        .cloned()
        .or_else(|| workbench::related_worktree_root(workdir, &canonical));
    if let Some(root) = &root
        && let Some(checked) = checked_reply_file(root, &canonical)
    {
        return Ok(checked);
    }
    // Relative reply links fall back to the session directory, preferring the working directory above.
    if !source.is_absolute()
        && roots.len() >= 2
        && let Some(session) = roots.get(1)
    {
        use std::path::Component;
        let mut parts: Vec<Component> = source.components().collect();
        if parts.len() >= 2
            && parts[0] == Component::ParentDir
            && let Component::Normal(name) = parts[1]
            && Some(name) == session.file_name()
        {
            parts.drain(0..2);
        }
        if !parts.is_empty()
            && parts
                .iter()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        {
            let mut candidate = session.clone();
            for part in parts {
                if let Component::Normal(name) = part {
                    candidate.push(name);
                }
            }
            let candidate = realpath_loose(&candidate);
            if let Some(checked) = checked_reply_file(session, &candidate) {
                return Ok(checked);
            }
        }
    }
    if root.is_some() {
        return Err(missing());
    }
    Err(outside())
}

fn suffix_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The executable bit is not meaningful on Windows; the extension allowlist still applies there.
fn linked_file_info(path: &Path) -> Value {
    let suffix = suffix_of(path);
    let can_open = OPEN_FILES.contains(&suffix.as_str());
    json!({
        "path": path.display().to_string(),
        "name": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        "can_open": can_open,
        "can_browse": matches!(suffix.as_str(), "html" | "htm"),
        "can_edit": EDITOR_FILES.contains(&suffix.as_str()) || matches!(path.file_name().and_then(|n| n.to_str()), Some("Makefile" | "Dockerfile")),
        "can_preview": can_open && cfg!(target_os = "macos") && PREVIEW_FILES.contains(&suffix.as_str()),
        "reveal_label": if cfg!(target_os = "macos") { "Show in Finder" } else { "Show in folder" },
    })
}

/// Only data; executable documents are served separately by the preview origin.
fn file_preview(path: &Path) -> Api<Value> {
    let info = linked_file_info(path);
    let suffix = suffix_of(path);
    let with = |extra: Value| -> Value {
        let mut out = info.clone();
        if let (Some(map), Value::Object(extra)) = (out.as_object_mut(), extra) {
            map.extend(extra);
        }
        out
    };
    let image = matches!(suffix.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
    if matches!(
        suffix.as_str(),
        "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "zip"
    ) {
        return Err(ApiError::with(
            415,
            "This document type has no inline preview. Download it or open it with an app instead.",
            "error",
            &[("file", info)],
        ));
    }
    if suffix == "pdf" {
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > PREVIEW_MAX {
            return Err(ApiError::with(
                413,
                "PDF preview is limited to 30 MB. Use Download or Open in app.",
                "error",
                &[("file", info)],
            ));
        }
        let mut head = [0u8; 5];
        let ok = fs::File::open(path)
            .and_then(|mut f| f.read_exact(&mut head))
            .is_ok_and(|_| head.starts_with(b"%PDF-"));
        if !ok {
            return Err(ApiError::with(
                415,
                "This file does not look like a PDF.",
                "error",
                &[("file", info)],
            ));
        }
        return Ok(with(json!({"kind": "pdf", "size": size})));
    }
    let limit = if image {
        IMAGE_MAX as u64
    } else {
        TEXT_PREVIEW_MAX
    };
    let size = fs::metadata(path).map(|m| m.len()).map_err(|_| {
        ApiError::with(
            404,
            "This file could not be found or read.",
            "error",
            &[("file", info.clone())],
        )
    })?;
    if size > limit {
        return Err(ApiError::with(
            413,
            &format!(
                "This file is too large to preview (limit {} MB). Download it or open it with an app instead.",
                limit / 1_000_000
            ),
            "error",
            &[("file", info)],
        ));
    }
    if image {
        return Ok(with(json!({"kind": "image", "size": size})));
    }
    let data = fs::read(path).map_err(|_| {
        ApiError::with(
            404,
            "This file could not be found or read.",
            "error",
            &[("file", info.clone())],
        )
    })?;
    if data.len() as u64 > limit {
        return Err(ApiError::with(
            413,
            "This file grew beyond the preview limit. Download it instead.",
            "error",
            &[("file", info)],
        ));
    }
    let text = match String::from_utf8(data.clone()) {
        Ok(text) => text,
        Err(_) => {
            return Err(ApiError::with(
                415,
                "This is a binary file or not UTF-8 text. Download it or open it with an app instead.",
                "error",
                &[("file", info)],
            ));
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
    if text
        .chars()
        .any(|c| (c as u32) < 32 && !matches!(c, '\n' | '\r' | '\t' | '\u{c}'))
    {
        return Err(ApiError::with(
            415,
            "This is a binary file or not UTF-8 text. Download it or open it with an app instead.",
            "error",
            &[("file", info)],
        ));
    }
    if matches!(suffix.as_str(), "csv" | "tsv") {
        let (rows, cut) = workbench::csv_rows(&text, if suffix == "tsv" { '\t' } else { ',' });
        return Ok(with(
            json!({"kind": "csv", "size": data.len(), "rows": rows, "cut": cut}),
        ));
    }
    Ok(with(
        json!({"kind": if matches!(suffix.as_str(), "html" | "htm") { "html" } else { "text" }, "size": data.len(), "text": text}),
    ))
}

fn linked_file_action(path: &Path, action: &str, browser_url: &str, editor: &str) -> Api<()> {
    let info = linked_file_info(path);
    if !matches!(action, "open" | "reveal" | "preview" | "browser" | "editor") {
        return Err(ApiError::new(400, "Unknown file action."));
    }
    if action == "open" && !truthy(&info["can_open"]) {
        return Err(ApiError::new(
            415,
            "This type of file is not opened automatically. Use Show in folder or Download instead.",
        ));
    }
    if action == "preview" && !truthy(&info["can_preview"]) {
        return Err(ApiError::new(
            415,
            "Preview is available for PDFs and images on macOS.",
        ));
    }
    if action == "browser" && (!truthy(&info["can_browse"]) || browser_url.is_empty()) {
        return Err(ApiError::new(
            415,
            "Open in browser is available for HTML pages.",
        ));
    }
    if action == "editor"
        && (!truthy(&info["can_edit"]) || !matches!(editor, "code" | "cursor" | "windsurf" | "zed"))
    {
        return Err(ApiError::new(
            415,
            "Choose a supported editor and a text or code file.",
        ));
    }
    let target = if action == "browser" {
        browser_url.to_string()
    } else {
        path.display().to_string()
    };
    let refuse = || {
        ApiError::new(
            409,
            "The system could not open this file. Use Download or Copy path instead.",
        )
    };
    if cfg!(windows) && matches!(action, "open" | "browser") {
        return platform::open_with_default(&target).map_err(|_| refuse());
    }
    if cfg!(windows) && action == "reveal" {
        // One argument, as Explorer reads it: after "/select, " with a space it opens the Documents folder instead.
        let mut command = std::process::Command::new("explorer.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.raw_arg(format!("/select,\"{}\"", path.display()));
        }
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().map_err(|_| refuse())?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                // Explorer hands the request to the running shell and exits with 1 whether or not it opened.
                Ok(Some(_)) => return Ok(()),
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    return Err(refuse());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => return Err(refuse()),
            }
        }
    }
    let args: Vec<String> = if action == "editor" {
        vec![editor.to_string(), target]
    } else if cfg!(target_os = "macos") {
        let mut args = vec!["/usr/bin/open".to_string()];
        if action == "reveal" {
            args.push("-R".into());
        } else if action == "preview" {
            args.extend(["-a".into(), "Preview".into()]);
        }
        args.push(target);
        args
    } else if cfg!(windows) {
        vec!["explorer.exe".into(), "/select,".into(), target]
    } else {
        let shown = if action == "reveal" {
            path.parent()
                .map(|p| p.display().to_string())
                .unwrap_or(target)
        } else {
            target
        };
        vec!["xdg-open".into(), shown]
    };
    // Paths are absolute, separate argv entries: spaces, quotes and shell syntax are just filename characters.
    let mut command = std::process::Command::new(&args[0]);
    command
        .args(&args[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn().map_err(|_| refuse())?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                return Err(ApiError::new(
                    409,
                    "The system could not open this file. Check that a suitable application is installed.",
                ));
            }
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                return Err(refuse());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return Err(refuse()),
        }
    }
}

// ---- the hub: what one server process holds ---------------------------------------------------------------------- //

/// A short-lived value for one GET scope, so an image/PDF/EventSource URL need not carry the session token.
const TICKET_TTL: Duration = Duration::from_secs(1800);
const TICKET_ROUTES: [&str; 5] = ["images", "queued-images", "file", "pdf", "events"];

#[derive(Default)]
struct Tickets {
    inner: Mutex<HashMap<String, (String, std::time::Instant)>>,
}

impl Tickets {
    fn issue(&self, scope: &str, held: &str) -> String {
        self.issue_for(scope, held, TICKET_TTL)
    }

    fn issue_for(&self, scope: &str, held: &str, ttl: Duration) -> String {
        let now = std::time::Instant::now();
        let mut tickets = lock(&self.inner);
        tickets.retain(|_, (_, expires)| *expires > now);
        let ticket = if !held.is_empty() && tickets.get(held).is_some_and(|(s, _)| s == scope) {
            held.to_string()
        } else {
            token_urlsafe(24)
        };
        tickets.insert(ticket.clone(), (scope.to_string(), now + ttl));
        ticket
    }

    fn allows(&self, ticket: &str, path: &str) -> bool {
        let now = std::time::Instant::now();
        let scope = {
            let mut tickets = lock(&self.inner);
            match tickets.get(ticket) {
                Some((scope, expires)) if *expires > now => scope.clone(),
                Some(_) => {
                    tickets.remove(ticket);
                    return false;
                }
                None => return false,
            }
        };
        if scope == "/api/workbench/bootstrap.js" {
            return path == scope;
        }
        let Some(sid) = scope
            .strip_prefix("/api/sessions/")
            .and_then(|s| s.strip_suffix('/'))
        else {
            return false;
        };
        if sid.is_empty() {
            return false;
        }
        let Some(rest) = path.strip_prefix(&scope) else {
            return false;
        };
        let route = rest.split('/').next().unwrap_or_default();
        TICKET_ROUTES.contains(&route)
    }
}

fn valid_ticket_scope(scope: &str) -> bool {
    scope == "/api/workbench/bootstrap.js"
        || scope
            .strip_prefix("/api/sessions/")
            .and_then(|s| s.strip_suffix('/'))
            .is_some_and(|sid| {
                !sid.is_empty()
                    && sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            })
}

#[derive(Default)]
struct UpdateState {
    pending_replies: usize,
    update_epoch: i64,
    update_users: usize,
    updating: bool,
}

struct UpdateGate {
    state: Mutex<UpdateState>,
    cv: Condvar,
}

impl UpdateGate {
    fn new() -> UpdateGate {
        UpdateGate { state: Mutex::new(UpdateState::default()), cv: Condvar::new() }
    }
}

/// Admitted a request while an update is not replacing the service.
struct ServiceUse<'a>(&'a UpdateGate);

impl Drop for ServiceUse<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.update_users = state.update_users.saturating_sub(1);
        self.0.cv.notify_all();
    }
}

/// Reserves a reply before work starts so shutdown cannot slip between the two.
struct PendingReply<'a>(&'a UpdateGate);

impl Drop for PendingReply<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.pending_replies = state.pending_replies.saturating_sub(1);
        if state.pending_replies == 0 {
            self.0.cv.notify_all();
        }
    }
}

pub struct Hub {
    cwd: PathBuf,
    token: String,
    tickets: Tickets,
    shared: Arc<HubShared>,
    signin: Mutex<Map<String, Value>>,
    build: Arc<Mutex<String>>,
    workbench: Arc<Workbench>,
    updates: UpdateGate,
    previews: Mutex<HashMap<String, PathBuf>>,
    preview_url: Mutex<Option<String>>,
    stopping: AtomicBool,
}

/// What the workbench needs of the hub, shared by reference so the two always see the same sessions.
struct HubShared {
    cwd: PathBuf,
    controllers: Mutex<HashMap<String, Arc<Controller>>>,
    /// Sessions held by a request being handled on each thread; never evicted while it runs.
    requests: Mutex<HashMap<std::thread::ThreadId, HashSet<String>>>,
    seq_floor: Mutex<i64>,
    build: Arc<Mutex<String>>,
    busy: AtomicBool,
}

fn mark_held(shared: &HubShared, sid: &str) {
    let id = std::thread::current().id();
    let mut requests = lock(&shared.requests);
    if let Some(held) = requests.get_mut(&id) {
        held.insert(sid.to_string());
    }
}

/// Called under no controller lock. Never blocks a request waiting on another session's turn.
fn trim_idle(shared: &HubShared) {
    let held: HashSet<String> = lock(&shared.requests).values().flatten().cloned().collect();
    let mut controllers = lock(&shared.controllers);
    if controllers.len() <= MAX_IDLE_CONTROLLERS {
        return;
    }
    let ids: Vec<String> = controllers.keys().cloned().collect();
    for sid in ids {
        if controllers.len() <= MAX_IDLE_CONTROLLERS {
            break;
        }
        if held.contains(&sid) {
            continue;
        }
        let Some(c) = controllers.get(&sid).cloned() else { continue };
        if !c.can_evict() {
            continue;
        }
        // An EventSource reconnecting with an old Last-Event-ID must get a snapshot, not an empty replay.
        let next = c.seq().saturating_add(1);
        let mut floor = lock(&shared.seq_floor);
        if *floor < next {
            *floor = next;
        }
        drop(floor);
        c.close();
        controllers.remove(&sid);
    }
}

/// Marks the request thread in flight and evicts idle controllers when it ends.
struct RequestHold<'a>(&'a Hub);

impl Drop for RequestHold<'_> {
    fn drop(&mut self) {
        lock(&self.0.shared.requests).remove(&std::thread::current().id());
        trim_idle(&self.0.shared);
    }
}

impl HubApi for HubShared {
    fn controller(&self, sid: &str) -> workbench::Result<Arc<Controller>> {
        let found = lock(&self.controllers).get(sid).cloned();
        if let Some(c) = found {
            mark_held(self, sid);
            return Ok(c);
        }
        Err(WorkbenchError::coded("No such session.", 404, "error"))
    }

    fn controllers(&self) -> Vec<Arc<Controller>> {
        lock(&self.controllers).values().cloned().collect()
    }

    fn listed_sessions(&self) -> Vec<session::SessionInfo> {
        session::all_sessions()
    }

    fn projects(&self, cwd: &Path) -> Vec<Value> {
        hub_projects(&self.controllers, cwd, 1_000_000, &[], None)
    }

    fn list_project(&self, path: &str, listed: bool) -> workbench::Result<String> {
        hub_list_project(path, listed).map_err(|e| {
            WorkbenchError::coded(
                e.payload["error"].as_str().unwrap_or_default().to_string(),
                e.status,
                e.payload["code"].as_str().unwrap_or("error"),
            )
        })
    }

    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }

    fn credentials(&self) -> Vec<Value> {
        credentials()
    }

    fn build(&self) -> String {
        lock(&self.build).clone()
    }

    fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

impl Hub {
    pub fn new(cwd: &Path) -> Arc<Hub> {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let shared = Arc::new(HubShared {
            cwd: cwd.clone(),
            controllers: Mutex::new(HashMap::new()),
            requests: Mutex::new(HashMap::new()),
            seq_floor: Mutex::new(0),
            build: Arc::new(Mutex::new(String::new())),
            busy: AtomicBool::new(false),
        });
        Arc::new(Hub {
            cwd,
            token: token_urlsafe(24),
            tickets: Tickets::default(),
            shared: Arc::clone(&shared),
            signin: Mutex::new(Map::new()),
            build: Arc::clone(&shared.build),
            workbench: Arc::new(Workbench::new(Arc::clone(&shared) as Arc<dyn HubApi>)),
            updates: UpdateGate::new(),
            previews: Mutex::new(HashMap::new()),
            preview_url: Mutex::new(None),
            stopping: AtomicBool::new(false),
        })
    }

    fn controllers(&self) -> &Mutex<HashMap<String, Arc<Controller>>> {
        &self.shared.controllers
    }

    fn issue_ticket(&self, scope: &str, held: &str) -> String {
        self.tickets.issue(scope, held)
    }

    fn ticket_allows(&self, ticket: &str, path: &str) -> bool {
        self.tickets.allows(ticket, path)
    }

    pub fn busy(&self) -> bool {
        lock(self.controllers()).values().any(|c| c.busy())
    }

    fn using_service(&self, activity: bool) -> Api<ServiceUse<'_>> {
        let mut state = lock(&self.updates.state);
        if state.updating {
            return Err(ApiError::new(409, "Handfree is restarting for an update."));
        }
        state.update_users += 1;
        if activity {
            state.update_epoch += 1;
        }
        drop(state);
        Ok(ServiceUse(&self.updates))
    }

    fn pending_reply(&self) -> PendingReply<'_> {
        lock(&self.updates.state).pending_replies += 1;
        PendingReply(&self.updates)
    }

    /// Only work owned by this service can be interrupted by replacing it.
    fn update_status(&self, stop: Option<&str>) -> (Option<String>, String) {
        let mut state = lock(&self.updates.state);
        // The client may already have read a reply whose writer has not returned. Only shutdown drains those.
        if stop.is_some() && state.pending_replies > 0 && state.update_users == 0 {
            let (guard, _) = self
                .updates
                .cv
                .wait_timeout_while(state, Duration::from_secs(1), |s| s.pending_replies > 0)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if state.pending_replies > 0 {
                return (None, "work".into());
            }
        }
        if state.updating || state.update_users > 0 {
            return (None, "work".into());
        }
        if self.workbench.terminals_running() {
            return (None, "terminal".into());
        }
        {
            let signin = lock(&self.signin);
            let active = signin
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|u| !u.is_empty())
                && !truthy(signin.get("done").unwrap_or(&Value::Null))
                && !truthy(signin.get("error").unwrap_or(&Value::Null));
            if active {
                return (None, "work".into());
            }
        }
        if lock(self.controllers()).values().any(|c| c.has_work()) {
            return (None, "work".into());
        }
        let ticket = state.update_epoch.to_string();
        if let Some(stop) = stop {
            if stop != ticket {
                return (None, "work".into());
            }
            state.updating = true;
        }
        (Some(ticket), String::new())
    }

    fn folder(&self, raw: Option<&Value>) -> Api<PathBuf> {
        let path = match raw.filter(|v| truthy(v)) {
            Some(v) => workbench::expand_user(&crate::export::pystr(v)),
            None => self.cwd.clone(),
        };
        if !path.exists() {
            return Err(ApiError::new(
                400,
                &format!("{} does not exist.", path.display()),
            ));
        }
        if !path.is_dir() {
            return Err(ApiError::new(
                400,
                &format!("{} is not a folder.", path.display()),
            ));
        }
        Ok(path.canonicalize().unwrap_or(path))
    }

    /// An explicit No project selection is different from omitting cwd (the server's launch folder).
    fn location(&self, data: &Value) -> Api<Option<PathBuf>> {
        if matches!(
            data.get("no_project"),
            Some(Value::Bool(true)) | Some(Value::String(_))
        ) && data
            .get("no_project")
            .is_some_and(|v| v == &json!(true) || v == &json!("1"))
            || data.get("project").is_some_and(Value::is_null)
        {
            return Ok(None);
        }
        Ok(Some(self.folder(data.get("cwd"))?))
    }

    fn controller(&self, sid: &str) -> Api<Arc<Controller>> {
        if let Some(found) = lock(self.controllers()).get(sid).cloned() {
            mark_held(&self.shared, sid);
            trim_idle(&self.shared);
            return Ok(found);
        }
        let d = home::sessions_dir().join(sid);
        if sid.contains('/')
            || sid.contains('\\')
            || sid == "."
            || sid == ".."
            || !d.join("session.json").is_file()
        {
            return Err(ApiError::new(404, "No such session."));
        }
        let cwd = session::info(&d)
            .and_then(|s| s.cwd().map(PathBuf::from))
            .unwrap_or_else(|| self.cwd.clone());
        // The map is not held while a session is opened: that reads its files and starts its watcher.
        let controller = Controller::open_with_questions(&d, &cwd, true)?;
        let mut controllers = lock(self.controllers());
        // Another request may have opened it in the meantime: one controller per session.
        if let Some(found) = controllers.get(sid).cloned() {
            drop(controllers);
            mark_held(&self.shared, sid);
            trim_idle(&self.shared);
            return Ok(found);
        }
        let floor = *lock(&self.shared.seq_floor);
        controller.set_seq(floor);
        controllers.insert(sid.to_string(), Arc::clone(&controller));
        drop(controllers);
        mark_held(&self.shared, sid);
        trim_idle(&self.shared);
        Ok(controller)
    }

    fn listed_sessions(&self) -> Vec<session::SessionInfo> {
        let mut found = session::all_sessions();
        let known: HashSet<String> = found.iter().map(|s| s.id.clone()).collect();
        let starting: Vec<Arc<Controller>> = lock(self.controllers())
            .values()
            .filter(|c| {
                c.busy()
                    && !known.contains(
                        &c.dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )
            })
            .cloned()
            .collect();
        for c in starting {
            if let Some(mut s) = session::info(&c.dir) {
                if c.asked_at() != 0.0 {
                    s.asked = c.asked_at();
                }
                found.push(s);
            }
        }
        found.sort_by(|a, b| b.asked.total_cmp(&a.asked));
        found
    }

    fn row(&self, s: &session::SessionInfo) -> Value {
        let c = lock(self.controllers()).get(&s.id).cloned();
        let folder = s
            .data
            .get("project")
            .or_else(|| s.data.get("cwd"))
            .and_then(Value::as_str);
        json!({
            "id": s.id, "title": s.title, "updated": s.updated, "asked": s.asked,
            "project": folder.map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())).unwrap_or_else(|| "No project".into()),
            "branch": s.data.get("worktree").and_then(|w| w.get("branch")).and_then(Value::as_str).unwrap_or_default(),
            "calls": s.turns,
            "busy": c.as_ref().is_some_and(|c| c.busy() || c.elsewhere()),
            "pinned": truthy(s.data.get("pinned").unwrap_or(&Value::Null)),
            "archived": truthy(s.data.get("archived").unwrap_or(&Value::Null)),
        })
    }

    /// Page one sidebar list independently of the polled overview. Filter before slicing, even for older titles.
    fn sidebar(&self, query: &HashMap<String, String>) -> Api<Value> {
        let kind = query.get("kind").map(String::as_str).unwrap_or("");
        let needle = query
            .get("q")
            .cloned()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let rows: Vec<Value> = if kind == "projects" {
            let data = Value::Object(query.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
            let location = self.location(&data)?;
            let projects = hub_projects(
                self.controllers(),
                location.as_deref().unwrap_or(&self.cwd),
                1_000_000,
                &[],
                None,
            );
            projects
                .into_iter()
                .map(|p| {
                    json!({"name": p["name"], "path": p["path"], "count": p["count"],
                           "missing": p["missing"], "archived": p["archived"]})
                })
                .collect()
        } else if kind == "conversations"
            || (kind == "sessions" && query.get("path").is_some_and(|p| !p.is_empty()))
        {
            let project = if kind == "sessions" {
                query.get("path").map(String::as_str)
            } else {
                None
            };
            let mut listed: Vec<Value> = self
                .listed_sessions()
                .iter()
                .filter(|s| {
                    s.interactive()
                        && !truthy(s.data.get("archived").unwrap_or(&Value::Null))
                        && project_path(s) == project
                })
                .map(|s| self.row(s))
                .collect();
            listed.sort_by_key(|r| !truthy(&r["pinned"]));
            listed
        } else {
            return Err(ApiError::new(400, "Choose a sidebar list."));
        };
        let key = if kind == "projects" { "name" } else { "title" };
        let matches: Vec<Value> = if needle.is_empty() {
            rows.clone()
        } else {
            rows.iter()
                .filter(|r| {
                    r[key]
                        .as_str()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&needle)
                })
                .cloned()
                .collect()
        };
        let offset = query
            .get("offset")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let pages = query
            .get("pages")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let page: Vec<Value> = matches
            .iter()
            .skip(offset)
            .take(pages.saturating_mul(MAX_LISTED))
            .cloned()
            .collect();
        Ok(json!({"rows": page, "total": rows.len(), "matches": matches.len()}))
    }

    fn overview(&self, cwd: Option<&Path>, limit: usize, every: &[Value]) -> Api<Value> {
        let found = self.listed_sessions();
        let projects = hub_projects(
            self.controllers(),
            &self.cwd,
            1_000_000,
            every,
            Some(&found),
        );
        let listed: HashSet<String> = projects
            .iter()
            .filter_map(|p| p["path"].as_str().map(str::to_string))
            .collect();
        let loose: Vec<&session::SessionInfo> = found
            .iter()
            .filter(|s| {
                s.interactive()
                    && s.data
                        .get("project")
                        .or_else(|| s.data.get("cwd"))
                        .is_none_or(Value::is_null)
            })
            .collect();
        let archived = loose
            .iter()
            .filter(|s| truthy(s.data.get("archived").unwrap_or(&Value::Null)))
            .count();
        let mut rows: Vec<Value> = loose
            .iter()
            .filter(|s| !truthy(s.data.get("archived").unwrap_or(&Value::Null)))
            .map(|s| self.row(s))
            .collect();
        rows.sort_by_key(|r| !truthy(&r["pinned"]));
        let all = every.iter().any(Value::is_null);
        let no_project = json!({"path": Value::Null, "name": "No project", "missing": false,
                                "sessions": if all { rows.clone() } else { rows.iter().take(MAX_LISTED).cloned().collect::<Vec<_>>() },
                                "count": rows.len(), "archived": archived});
        let pinned: Vec<Value> = found
            .iter()
            .filter(|s| {
                s.interactive()
                    && truthy(s.data.get("pinned").unwrap_or(&Value::Null))
                    && !truthy(s.data.get("archived").unwrap_or(&Value::Null))
            })
            .filter(|s| {
                s.data
                    .get("project")
                    .or_else(|| s.data.get("cwd"))
                    .and_then(Value::as_str)
                    .is_none_or(|p| listed.contains(p))
            })
            .map(|s| self.row(s))
            .collect();
        let total = projects.len();
        let projects: Vec<Value> = projects.into_iter().take(limit.max(1)).collect();
        let rows = match cwd {
            Some(cwd) => projects
                .iter()
                .find(|p| p["path"].as_str() == Some(&cwd.display().to_string()))
                .and_then(|p| p["sessions"].as_array().cloned())
                .unwrap_or_default(),
            None => no_project["sessions"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        };
        let settings = settings::load_settings();
        let fresh = settings::new_config(cwd.unwrap_or(&self.cwd), true, &Map::new())
            .map_err(ApiError::from)?;
        Ok(json!({
            "version": crate::cli::VERSION, "message_modes": ["steer", "queue"],
            "cwd": cwd.map(|c| c.display().to_string()), "no_project": no_project,
            "home": home::user_home().display().to_string(), "sessions": rows,
            "image_input_max": crate::attachments::INPUT_MAX,
            "image_max_bytes": crate::attachments::budget_of(&fresh),
            "model": fresh.get("model"), "reasoning_effort": fresh.get("reasoning_effort"),
            "models_scope": Value::Null, "service": service_text(&fresh, ""),
            "connection": fresh.get("connection_id").cloned().unwrap_or(json!("current")),
            // An open conversation can still use a different connection from the new-session default.
            "connection_names": connection_names(&settings),
            "projects": projects, "projects_total": total, "pinned": pinned,
            "trust": cwd.and_then(settings::trust), "project": cwd.map(settings::project_key),
            "efforts": ["low", "medium", "high", "xhigh", "max"],
            "default_efforts": ["low", "medium", "high", "xhigh", "max"],
            "theme": settings.get("web_theme").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("dark"),
            "show_thinking": settings.get("show_thinking").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("full"),
            "ready": control::ready(&settings),
            "git": cwd.is_some_and(|c| settings::git_root(c).is_some()),
        }))
    }

    fn flag(&self, sid: &str, name: &str, on: bool) -> Api<()> {
        let c = self.controller(sid)?;
        let path = c.dir.join("session.json");
        let mut data = home::read_json(&path)
            .and_then(|v| v.as_object().cloned())
            .ok_or_else(|| ApiError::new(404, "No such session."))?;
        if on {
            data.insert(name.to_string(), json!(true));
        } else {
            data.shift_remove(name);
        }
        if name == "archived" && on {
            data.shift_remove("pinned"); // an archived session is out of the list, pins too
        }
        home::atomic_write_json(&path, &Value::Object(data))
            .map_err(|e| ApiError::new(409, &e.to_string()))?;
        c.emit(json!({"type": "flags", "state": c.state()})); // the other tabs
        Ok(())
    }

    /// The sessions whose name, project or conversation has *q* in it, newest first, with the line it is in.
    fn search(&self, q: &str, limit: usize) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return vec![];
        }
        let mut hits = vec![];
        for s in session::all_sessions() {
            if !s.interactive() || s.cwd().is_none() {
                continue;
            }
            let title = s.title.clone();
            let mut line = String::new();
            let project = self.row(&s)["project"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if !title.to_lowercase().contains(&needle) && !project.to_lowercase().contains(&needle)
            {
                let Ok(raw) = fs::read_to_string(s.path.join("log").join("journal.jsonl")) else {
                    continue;
                };
                if !raw.to_lowercase().contains(&needle) {
                    continue; // most sessions are passed over without parsing
                }
                let said: Vec<String> = timeline_texts(&s.path);
                let Some(found) = said
                    .iter()
                    .flat_map(|t| t.lines())
                    .find(|l| l.to_lowercase().contains(&needle))
                else {
                    continue;
                };
                let lower = found.to_lowercase();
                let at = lower.find(&needle).unwrap_or(0);
                let chars: Vec<char> = found.chars().collect();
                let start = at.saturating_sub(40);
                let prefix = if at > 40 { "…" } else { "" };
                line = format!(
                    "{prefix}{}",
                    chars[start..(at + 80).min(chars.len())]
                        .iter()
                        .collect::<String>()
                );
            }
            let mut row = self.row(&s);
            row["line"] = json!(line);
            hits.push(row);
            if hits.len() >= limit {
                break;
            }
        }
        hits
    }

    fn found_projects(&self, q: &str, cwd: Option<&Path>) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return vec![];
        }
        hub_projects(
            self.controllers(),
            cwd.unwrap_or(&self.cwd),
            1_000_000,
            &[],
            None,
        )
        .into_iter()
        .filter(|p| {
            p["name"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .contains(&needle)
                && !truthy(&p["missing"])
        })
        .take(10)
        .map(|p| json!({"path": p["path"], "name": p["name"], "count": p["count"]}))
        .collect()
    }

    /// Paths in *cwd* that match what was typed after an @, best first: git's own list where there is one.
    fn files(&self, cwd: &Path, q: &str) -> Vec<String> {
        let mut names: Option<Vec<String>> = None;
        let mut command = std::process::Command::new("git");
        command
            .args([
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::platform::detach_process_group(&mut command);
        if let Ok(out) = command.output()
            && out.status.success()
        {
            names = Some(
                String::from_utf8_lossy(&out.stdout)
                    .split('\0')
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
                    .collect(),
            );
        }
        let names = names.unwrap_or_else(|| {
            let mut all = vec![];
            let mut stack = vec![cwd.to_path_buf()];
            while let Some(folder) = stack.pop() {
                for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if path.is_dir() {
                        if !name.starts_with('.') && name != "node_modules" && name != "__pycache__"
                        {
                            stack.push(path);
                        }
                    } else {
                        all.push(
                            path.strip_prefix(cwd)
                                .unwrap_or(&path)
                                .display()
                                .to_string(),
                        );
                        if all.len() > FILES_MAX {
                            return all;
                        }
                    }
                }
            }
            all
        });
        let q = q.to_lowercase();
        let mut hits: Vec<String> = names
            .into_iter()
            .take(FILES_MAX)
            .filter(|n| n.to_lowercase().contains(&q))
            .collect();
        hits.sort_by_key(|n| {
            let base = Path::new(n)
                .file_name()
                .map(|b| b.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            (!base.contains(&q), !base.starts_with(&q), n.len())
        });
        hits.truncate(30);
        hits
    }

    fn commands(&self, cwd: Option<&Path>, c: Option<&Controller>) -> Vec<Value> {
        let (folder, project) = match c {
            Some(c) => (c.cwd.clone(), c.workdir() != c.cwd && true),
            None => (
                cwd.map(Path::to_path_buf).unwrap_or_else(home::home),
                cwd.is_some_and(|c| settings::trust(c) == Some(true)),
            ),
        };
        let _ = project;
        let project = match c {
            Some(c) => crate::config::truthy(
                &home::read_json(&c.dir.join("config.json")).unwrap_or(json!({}))["project_instructions"],
            ),
            None => cwd.is_some_and(|c| settings::trust(c) == Some(true)),
        };
        crate::usercommands::available(&folder, project, &PAGE_COMMANDS)
            .into_iter()
            .map(|cmd| json!({"name": cmd.name, "description": cmd.description, "kind": match cmd.kind { crate::usercommands::Kind::Builtin => "builtin", crate::usercommands::Kind::File => "file", crate::usercommands::Kind::Skill => "skill" }}))
            .collect()
    }

    fn expand(&self, c: &Controller, text: &str) -> String {
        let project = truthy(
            &home::read_json(&c.dir.join("config.json")).unwrap_or(json!({}))["project_instructions"],
        );
        crate::usercommands::expand(&c.cwd, text, project, &PAGE_COMMANDS)
            .unwrap_or_else(|| text.to_string())
    }

    /// Images kept with the session, by name, to send again (a message tried again or edited).
    fn pictures(&self, c: &Controller, names: Option<&Value>) -> Api<Vec<(String, Vec<u8>)>> {
        let mut found = vec![];
        for name in names
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(IMAGES_MAX)
        {
            let name = crate::export::pystr(name);
            let path = c.dir.join("images").join(&name);
            if !is_picture(&name) || !path.is_file() {
                return Err(ApiError::new(
                    404,
                    "An image of that message is no longer there.",
                ));
            }
            let data = fs::read(&path)
                .map_err(|_| ApiError::new(404, "An image of that message is no longer there."))?;
            found.push((name, data));
        }
        Ok(found)
    }

    /// A new session in *cwd*, started as the terminal interface starts one: whether the folder's AGENTS.md and
    /// skills are loaded follows whether it is trusted, and a folder nobody has decided about is asked about first
    /// (code "needs_trust").
    fn create(&self, cwd: Option<&Path>, worktree: Option<&Value>) -> Api<Arc<Controller>> {
        if Workbench::config_problem().is_some() {
            return Err(ApiError::new(
                409,
                "Fix the invalid configuration in Service health before starting a conversation.",
            ));
        }
        if let Some(cwd) = cwd
            && settings::trust(cwd).is_none()
        {
            return Err(ApiError::with(
                409,
                "Do you trust the files in this folder?",
                "needs_trust",
                &[("project", json!(settings::project_key(cwd)))],
            ));
        }
        if worktree.is_some_and(truthy) {
            return Err(ApiError::coded(
                501,
                "Git worktrees are not part of handfree.",
                "unsupported",
            ));
        }
        let d = session::create(cwd.unwrap_or(&self.cwd), true, &Map::new(), cwd.is_some())
            .map_err(ApiError::from)?;
        let hidden = settings::load_settings()
            .get("web_projects")
            .and_then(|p| p.get("hidden"))
            .and_then(Value::as_array)
            .is_some_and(|h| {
                h.iter()
                    .any(|p| p.as_str() == cwd.map(|c| c.display().to_string()).as_deref())
            });
        if hidden && let Some(cwd) = cwd {
            let _ = hub_list_project(&cwd.display().to_string(), true);
        }
        let info = session::info(&d)
            .ok_or_else(|| ApiError::new(409, "The session could not be created."))?;
        let cwd = info
            .cwd()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.cwd.clone());
        let controller = Controller::open_with_questions(&d, &cwd, true)?;
        let sid = d
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        lock(self.controllers()).insert(sid.clone(), Arc::clone(&controller));
        self.controller(&sid)
    }

    /// Take a session out of the list. Its directory is moved to trash/ under Freehand's home, not deleted.
    fn remove(&self, sid: &str) -> Api<()> {
        let c = self.controller(sid)?;
        c.idle()?;
        if c.locked_elsewhere(c.busy()) {
            return Err(ApiError::new(
                409,
                "This session is working in another process. Stop it before deleting it.",
            ));
        }
        let owned = self.workbench.owned_terminals(sid);
        if owned.iter().any(|t| t.running()) {
            return Err(ApiError::new(
                409,
                "Close this conversation's integrated terminals before deleting it.",
            ));
        }
        // Move it first: another process may still be finishing a checkpoint, and a refused delete must leave
        // the session open, its terminals alone and its trace in place.
        crate::session::trash(&c.dir).map_err(|e| ApiError::new(409, &e))?;
        for terminal in owned {
            self.workbench.forget_terminal(&terminal.id);
        }
        c.emit(json!({"type": "deleted"})); // a page open on it elsewhere moves on, and says why
        c.close();
        lock(self.controllers()).remove(sid);
        Ok(())
    }

    fn settings(&self, cwd: Option<&Path>) -> Api<Value> {
        let s = settings::load_settings();
        let user = home::home().join("AGENTS.md");
        Ok(json!({
            "credentials": credentials(),
            "signin": {"url": lock(&self.signin).get("url").cloned().unwrap_or(Value::Null),
                       "error": lock(&self.signin).get("error").cloned().unwrap_or(Value::Null),
                       "done": lock(&self.signin).get("done").cloned().unwrap_or(Value::Null),
                       "code": lock(&self.signin).get("code").cloned().unwrap_or(Value::Null),
                       "service": lock(&self.signin).get("service").cloned().unwrap_or(Value::Null)},
            "provider": s.get("provider").cloned().unwrap_or(json!("openai-responses")),
            "model": settings::new_config(cwd.unwrap_or(&self.cwd), true, &Map::new()).ok().and_then(|c| c.get("model").cloned()),
            "current": self.current_service(&s),
            "gateway": truthy(s.get("gateway").unwrap_or(&Value::Null)),
            "api_base": s.get("api_base").cloned().unwrap_or(Value::Null),
            "connection_name": s.get("connections").and_then(|c| c.get(s.get("active_connection").and_then(Value::as_str).unwrap_or_default())).and_then(|p| p.get("name")).cloned().unwrap_or(Value::Null),
            "connection_credential": crate::connections::credential(&s),
            "values": setting_keys().iter().map(|k| ((*k).to_string(), s.get(*k).cloned().unwrap_or(Value::Null))).collect::<Map<String, Value>>(),
            "mcp": crate::mcp::servers(&s).into_iter().map(|(n, spec)| json!({"name": n, "target": crate::mcp::describe(&spec), "kind": if truthy(&spec["url"]) { "url" } else { "command" }})).collect::<Vec<_>>(),
            "skills": crate::skills::skills(cwd.unwrap_or(&home::home()), cwd.is_some_and(|c| settings::trust(c) == Some(true))).into_iter().map(|s| json!({"name": s.name, "description": s.description, "path": s.path.display().to_string()})).collect::<Vec<_>>(),
            "instructions": if user.is_file() { json!(user.display().to_string()) } else { Value::Null },
            "home": home::home().display().to_string(),
            "version": crate::cli::VERSION,
            "paths": {"config": settings::settings_path().display().to_string(), "sessions": home::sessions_dir().display().to_string()},
        }))
    }

    /// Which row of credentials() new sessions use: None for a gateway or an endpoint of the person's own.
    fn current_service(&self, s: &Map<String, Value>) -> Value {
        if truthy(s.get("gateway").unwrap_or(&Value::Null)) {
            return Value::Null;
        }
        let name = s
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openai-responses");
        let Ok(kind) = crate::providers::ProviderKind::parse(Some(name)) else {
            return Value::Null;
        };
        let own = kind.api_base().trim_end_matches('/');
        let base = s
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or(own)
            .trim_end_matches('/')
            .to_string();
        if name == "openai-responses" && base == own {
            return json!(if crate::auth::Store::new().has_login() {
                "chatgpt"
            } else {
                "openai"
            });
        }
        crate::connections::services()
            .find(|svc| svc.provider == name && svc.api_base.trim_end_matches('/') == base)
            .map(|svc| json!(svc.name))
            .unwrap_or(Value::Null)
    }

    /// An API key typed into the page: kept in auth.json like `handfree login <service>` keeps it.
    fn save_key(&self, service: &str, key: &str, make_default: bool) -> Api<()> {
        let Some(spec) = crate::connections::service(service) else {
            return Err(ApiError::new(400, "No key was given."));
        };
        if key.trim().is_empty() {
            return Err(ApiError::new(400, "No key was given."));
        }
        let store = crate::auth::Store::new();
        let others = store.has_login()
            || crate::auth::api_key(spec.api_key_env).is_some()
            || crate::connections::services()
                .any(|s| crate::auth::api_key(s.api_key_env).is_some());
        let preset = if make_default || !others {
            Some(self.preset(service)?)
        } else {
            None
        };
        store
            .set_api_key(spec.api_key_env, Some(key.trim()))
            .map_err(|e| ApiError::new(409, &e))?;
        if let Some(preset) = preset {
            let _ = crate::connections::set_default_provider(spec.provider, &preset);
        }
        Ok(())
    }

    fn preset(&self, service: &str) -> Api<Map<String, Value>> {
        let mut preset = Map::new();
        match service {
            "chatgpt" => {
                preset.insert("auth".into(), json!("auto"));
            }
            "openai" => {
                preset.insert("auth".into(), json!("api_key"));
            }
            other => {
                let Some(spec) = crate::connections::service(other) else {
                    return Err(ApiError::new(
                        400,
                        &format!("Unknown service {}.", pyjson::py_repr(other)),
                    ));
                };
                if !spec.api_base.is_empty() {
                    preset.insert("api_base".into(), json!(spec.api_base));
                }
                preset.insert("api_key_env".into(), json!(spec.api_key_env));
                preset.insert("model".into(), json!(spec.model));
            }
        }
        Ok(preset)
    }

    fn use_service(&self, service: &str) -> Api<()> {
        let (provider, preset) = match service {
            "chatgpt" => ("openai-responses", self.preset("chatgpt")?),
            other => {
                let Some(spec) = crate::connections::service(other) else {
                    return Err(ApiError::new(
                        400,
                        &format!("Unknown service {}.", pyjson::py_repr(other)),
                    ));
                };
                (spec.provider, self.preset(other)?)
            }
        };
        crate::connections::set_default_provider(provider, &preset)
            .map_err(|e| ApiError::new(409, &e))?;
        Ok(())
    }

    fn sign_out(&self, service: &str) -> Api<()> {
        let store = crate::auth::Store::new();
        if let Some(spec) = crate::connections::service(service) {
            store
                .set_api_key(spec.api_key_env, None)
                .map_err(|e| ApiError::new(409, &e))?;
        } else if service == "chatgpt" {
            crate::auth::logout(&store).map_err(|e| ApiError::new(409, &e))?;
        } else {
            return Err(ApiError::new(400, "There is no such credential."));
        }
        Ok(())
    }

    /// Start the ChatGPT sign-in: the browser part happens at the address returned, and settings() says when it is
    /// done.
    fn sign_in(self: Arc<Self>) -> Value {
        let state = Arc::new(Mutex::new(Map::new()));
        {
            let mut s = lock(&state);
            s.insert("url".into(), Value::Null);
            s.insert("error".into(), Value::Null);
            s.insert("done".into(), json!(false));
        }
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let me = Arc::clone(&self);
        let opened = Arc::clone(&state);
        let in_thread = Arc::clone(&state);
        std::thread::spawn(move || {
            let store = crate::auth::Store::new();
            let opts = crate::auth::LoginOptions {
                new_account: false,
                port: 0,
                open_browser: &|url: &str| {
                    let _ = tx.send(url.to_string());
                    if let Ok(mut s) = opened.lock() {
                        s["url"] = json!(url);
                    }
                },
                notify: &|_| {},
                timeout: Duration::from_secs(300),
            };
            let result = crate::auth::login(&store, &opts);
            let mut s = lock(&in_thread);
            match result {
                Ok(_) => s["done"] = json!(true),
                Err(e) => s["error"] = json!(e.to_string()),
            }
            me.publish_signin(&s);
        });
        let _ = rx.recv_timeout(Duration::from_secs(20));
        let s = lock(&state).clone();
        json!({"url": s.get("url").cloned().unwrap_or(Value::Null), "error": s.get("error").cloned().unwrap_or(Value::Null), "done": s.get("done").cloned().unwrap_or(json!(false)), "code": Value::Null, "service": Value::Null})
    }

    fn publish_signin(&self, state: &Map<String, Value>) {
        *lock(&self.signin) = state.clone();
    }

    /// Read-only web documents on a separate loopback origin, never on the authenticated application origin.
    fn preview_url(self: &Arc<Self>, path: &Path) -> String {
        let mut url = lock(&self.preview_url).clone();
        if url.is_none() {
            let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
                return String::new();
            };
            let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
            let me = Arc::clone(self);
            let live = Arc::new(AtomicUsize::new(0));
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    if live.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS_MAX {
                        live.fetch_sub(1, Ordering::SeqCst);
                        let _ = stream.write_all(TOO_MANY_CONNECTIONS);
                        continue;
                    }
                    let me = Arc::clone(&me);
                    let slot = Live(Arc::clone(&live));
                    std::thread::spawn(move || {
                        let _slot = slot;
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                        preview_request(&me, stream, port);
                    });
                }
            });
            url = Some(format!("http://127.0.0.1:{port}"));
            *lock(&self.preview_url) = url.clone();
        }
        let base = url.unwrap_or_default();
        let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut previews = lock(&self.previews);
        let grant = match previews.iter().find(|(_, v)| **v == root) {
            Some((k, _)) => k.clone(),
            None => {
                let grant = token_urlsafe(24);
                if previews.len() >= 128
                    && let Some(first) = previews.keys().next().cloned()
                {
                    previews.remove(&first);
                }
                previews.insert(grant.clone(), root);
                grant
            }
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{base}/{grant}/{}", percent_encode(&name, ""))
    }
}

fn setting_keys() -> [&'static str; 6] {
    [
        "show_thinking",
        "web_theme",
        "notify",
        "progress_updates",
        "next_question",
        "request_user_input",
    ]
}

/// Every credential handfree could use; never the credentials themselves.
fn credentials() -> Vec<Value> {
    let store = crate::auth::Store::new();
    let acct = store.active().unwrap_or_default();
    let signed_in = truthy(acct.get("refresh_token").unwrap_or(&Value::Null));
    let mut rows = vec![
        json!({"id": "chatgpt", "label": "ChatGPT", "name": "ChatGPT", "present": signed_in,
                              "source": if signed_in { "sign-in" } else { "" },
                              "detail": if signed_in { crate::export::pystr(acct.get("email").or_else(|| acct.get("plan")).unwrap_or(&json!(""))) } else { String::new() },
                              "primary": true}),
    ];
    for spec in crate::connections::services() {
        let env = spec.api_key_env;
        let source = if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
            "environment"
        } else if store.api_keys().iter().any(|(k, _)| k == env) {
            "saved"
        } else {
            ""
        };
        rows.push(json!({"id": spec.name, "label": format!("{} API key", spec.label), "name": spec.label, "present": !source.is_empty(),
                         "source": source, "detail": env, "provider": spec.provider, "primary": matches!(spec.name, "openai" | "anthropic")}));
    }
    rows
}

/// The selected folder, not the working directory; older sessions were always started in a project.
fn project_path(s: &session::SessionInfo) -> Option<&str> {
    match s.data.get("project") {
        Some(Value::String(p)) => Some(p.as_str()),
        Some(_) => None,
        None => s.cwd(),
    }
}

/// The sidebar's projects, each a folder with its sessions.
fn hub_projects(
    controllers: &Mutex<HashMap<String, Arc<Controller>>>,
    cwd: &Path,
    limit: usize,
    every: &[Value],
    found: Option<&[session::SessionInfo]>,
) -> Vec<Value> {
    let saved = settings::load_settings()
        .get("web_projects")
        .cloned()
        .unwrap_or(json!({}));
    let mut rows: Vec<(String, Vec<Value>)> = vec![];
    let mut archived: HashMap<String, usize> = HashMap::new();
    let found: Vec<session::SessionInfo> = match found {
        Some(f) => f
            .iter()
            .map(|s| session::SessionInfo {
                id: s.id.clone(),
                path: s.path.clone(),
                data: s.data.clone(),
                meta: s.meta.clone(),
                turns: s.turns,
                updated: s.updated,
                asked: s.asked,
                has_messages: s.has_messages,
                title: s.title.clone(),
            })
            .collect(),
        None => session::all_sessions(),
    };
    let row_of = |s: &session::SessionInfo| -> Value {
        let c = lock(controllers).get(&s.id).cloned();
        let folder = s
            .data
            .get("project")
            .or_else(|| s.data.get("cwd"))
            .and_then(Value::as_str);
        json!({
            "id": s.id, "title": s.title, "updated": s.updated, "asked": s.asked,
            "project": folder.map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())).unwrap_or_else(|| "No project".into()),
            "branch": s.data.get("worktree").and_then(|w| w.get("branch")).and_then(Value::as_str).unwrap_or_default(),
            "calls": s.turns, "busy": c.as_ref().is_some_and(|c| c.busy() || c.elsewhere()),
            "pinned": truthy(s.data.get("pinned").unwrap_or(&Value::Null)),
            "archived": truthy(s.data.get("archived").unwrap_or(&Value::Null)),
        })
    };
    for s in &found {
        let folder = s
            .data
            .get("project")
            .or_else(|| s.data.get("cwd"))
            .and_then(Value::as_str);
        if !s.interactive() {
            continue;
        }
        let Some(folder) = folder else { continue };
        if truthy(s.data.get("archived").unwrap_or(&Value::Null)) {
            *archived.entry(folder.to_string()).or_insert(0) += 1;
            if !rows.iter().any(|(p, _)| p == folder) {
                rows.push((folder.to_string(), vec![]));
            }
            continue;
        }
        match rows.iter_mut().find(|(p, _)| p == folder) {
            Some((_, list)) => list.push(row_of(s)),
            None => rows.push((folder.to_string(), vec![row_of(s)])),
        }
    }
    for (_, list) in rows.iter_mut() {
        list.sort_by_key(|r| !truthy(&r["pinned"]));
    }
    let mut fresh: Vec<String> = vec![];
    let mut candidates: Vec<String> = vec![cwd.display().to_string()];
    candidates.extend(
        saved
            .get("added")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
            .filter_map(Value::as_str)
            .map(str::to_string),
    );
    for p in candidates {
        if !rows.iter().any(|(known, _)| *known == p)
            && !fresh.contains(&p)
            && Path::new(&p).is_dir()
        {
            fresh.push(p);
        }
    }
    let hidden: HashSet<String> = saved
        .get("hidden")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let here = cwd.display().to_string();
    let hidden: HashSet<String> = hidden.into_iter().filter(|h| *h != here).collect();
    let every: HashSet<String> = every
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let mut shown: Vec<String> = rows.iter().map(|(p, _)| p.clone()).collect();
    shown.extend(fresh.into_iter().filter(|p| !hidden.contains(p)));
    shown.retain(|p| !hidden.contains(p));
    let names: Vec<String> = shown
        .iter()
        .map(|p| {
            Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.clone())
        })
        .collect();
    let twice: HashSet<String> = names
        .iter()
        .filter(|n| names.iter().filter(|m| *m == *n).count() > 1)
        .cloned()
        .collect();
    shown
        .into_iter()
        .zip(names)
        .take(limit.max(1))
        .map(|(p, name)| {
            let parent = Path::new(&p).parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let shown_name = if twice.contains(&name) && !parent.is_empty() { format!("{parent}/{name}") } else { name.clone() };
            let sessions = rows.iter().find(|(known, _)| *known == p).map(|(_, list)| list.clone()).unwrap_or_default();
            json!({
                "path": p, "name": shown_name, "missing": !Path::new(&p).is_dir(),
                "sessions": if every.contains(&p) { sessions.clone() } else { sessions.iter().take(MAX_LISTED).cloned().collect::<Vec<_>>() },
                "count": sessions.len(), "archived": archived.get(&p).copied().unwrap_or(0),
            })
        })
        .collect()
}

/// Put a folder on the sidebar's list of projects, or take it off. Its sessions are not touched.
fn hub_list_project(raw: &str, listed: bool) -> Api<String> {
    let path = if listed {
        let p = PathBuf::from(raw);
        if !p.exists() {
            return Err(ApiError::new(
                400,
                &format!("{} does not exist.", p.display()),
            ));
        }
        if !p.is_dir() {
            return Err(ApiError::new(
                400,
                &format!("{} is not a folder.", p.display()),
            ));
        }
        p.canonicalize().unwrap_or(p).display().to_string()
    } else {
        raw.to_string()
    };
    if path.is_empty() {
        return Err(ApiError::new(400, "Which folder?"));
    }
    let saved = settings::load_settings()
        .get("web_projects")
        .cloned()
        .unwrap_or(json!({}));
    let added: Vec<String> = saved
        .get("added")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|p| *p != path)
        .map(str::to_string)
        .collect();
    let hidden: Vec<String> = saved
        .get("hidden")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|p| *p != path)
        .map(str::to_string)
        .collect();
    let mut next = Map::new();
    if listed {
        next.insert(
            "added".into(),
            json!(
                added
                    .into_iter()
                    .chain(std::iter::once(path.clone()))
                    .collect::<Vec<_>>()
            ),
        );
        next.insert("hidden".into(), json!(hidden));
    } else {
        next.insert("added".into(), json!(added));
        next.insert(
            "hidden".into(),
            json!(
                hidden
                    .into_iter()
                    .chain(std::iter::once(path.clone()))
                    .collect::<Vec<_>>()
            ),
        );
    }
    settings::save_setting("web_projects", Value::Object(next)).map_err(ApiError::from)?;
    Ok(path)
}

/// The texts a session's journal holds as the person's messages and the replies, for the search's line.
fn timeline_texts(dir: &Path) -> Vec<String> {
    let mut out = vec![];
    for ev in crate::export::journal(dir) {
        if matches!(ev["kind"].as_str(), Some("user" | "assistant")) {
            out.push(crate::export::pystr(&ev["text"]));
        }
    }
    out
}

fn token_urlsafe(bytes: usize) -> String {
    base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        home::random_bytes(bytes),
    )
}

/// A model list for the browser: fetched from the connection when the picker opens (the TUI's `/model` does the
/// same), merged with the saved list and the current model. On a failed fetch the cached list is returned with
/// `models_error` so the picker still opens and can say what went wrong.
fn models_reply(cfg: &Map<String, Value>) -> Api<Value> {
    let config = crate::config::Config(cfg.clone());
    let provider = config.text_or("provider", "openai-responses");
    let kind = crate::providers::ProviderKind::parse(Some(&provider))
        .unwrap_or(crate::providers::ProviderKind::Responses);
    let base = config.text_or("api_base", kind.api_base());
    let (fresh, error) = match crate::agent::list_token_for(&config) {
        Ok(token) => crate::models::models_now(token.as_deref().unwrap_or(""), &base, &provider),
        Err(error) => (Vec::new(), Some(error)),
    };
    let mut models = crate::connections::saved_models(cfg).unwrap_or_default();
    for model in &fresh {
        let name = model["slug"]
            .as_str()
            .or_else(|| model["id"].as_str())
            .or_else(|| model["name"].as_str())
            .unwrap_or_default();
        if !name.is_empty() && !models.iter().any(|m| m == name) {
            models.push(name.to_string());
        }
    }
    // The model a connection is set to is one it offers, even when no list could be fetched.
    if let Some(current) = cfg
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        && !models.iter().any(|m| m == current)
    {
        models.push(current.to_string());
    }
    let mut efforts = Map::new();
    for name in &models {
        efforts.insert(
            name.clone(),
            json!(control::model_efforts(&config, Some(name))),
        );
    }
    Ok(
        json!({"models": models, "current": cfg.get("model").cloned().unwrap_or(Value::Null),
               "models_scope": Value::Null, "efforts": efforts, "models_error": error}),
    )
}

/// What a panic carried, as text. Never shown as the message: the technical detail is kept apart.
fn panic_text(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    if let Some(text) = panic.downcast_ref::<String>() {
        return text.clone();
    }
    "a failure the server did not plan for".to_string()
}

fn unexpected(detail: &str) -> Value {
    json!({"error": "Something went wrong in Freehand's local service. Try again; if it happens again, Service health in Settings has diagnostics to copy.",
           "detail": detail.chars().take(2000).collect::<String>(), "code": "error"})
}

// ---- HTTP -------------------------------------------------------------------------------------------------------- //

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    /// The connection cannot carry another request (the body was not read, or the stream is an event stream).
    close: bool,
}

struct Response {
    status: u16,
    kind: String,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Response {
    fn new(status: u16, kind: &str, body: Vec<u8>) -> Response {
        Response {
            status,
            kind: kind.to_string(),
            body,
            headers: vec![],
        }
    }

    fn json(payload: &Value, status: u16) -> Response {
        Response::new(
            status,
            "application/json; charset=utf-8",
            pyjson::unicode(payload).into_bytes(),
        )
    }

    fn text(status: u16, body: &str) -> Response {
        Response::new(
            status,
            "text/plain; charset=utf-8",
            body.as_bytes().to_vec(),
        )
    }

    fn header(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

/// A constant-time comparison of two secrets.
fn same_secret(given: &str, wanted: &str) -> bool {
    let (a, b) = (given.as_bytes(), wanted.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

struct Server {
    hub: Arc<Hub>,
    workbench: Arc<Workbench>,
    assets: Arc<Assets>,
    port: u16,
}

impl Server {
    fn own_origin(&self) -> [String; 2] {
        [
            format!("http://127.0.0.1:{}", self.port),
            format!("http://localhost:{}", self.port),
        ]
    }

    /// The Host header must be this server's own, before any static file is served too (DNS rebinding).
    fn own_host(&self, request: &Request) -> bool {
        let host = request
            .headers
            .get("host")
            .map(String::as_str)
            .unwrap_or_default();
        self.own_origin()
            .iter()
            .any(|o| o == &format!("http://{host}"))
    }

    /// The checks that keep the API to the person who started it.
    fn allowed(&self, request: &Request, changing: bool) -> bool {
        if !self.own_host(request) {
            return false;
        }
        if let Some(origin) = request.headers.get("origin")
            && !self.own_origin().contains(origin)
        {
            return false;
        }
        if changing
            && request
                .headers
                .get("content-type")
                .map(|c| c.split(';').next().unwrap_or("").trim())
                .unwrap_or_default()
                != "application/json"
        {
            return false; // a plain form posted from another page cannot be JSON
        }
        if !changing
            && let Some(ticket) = request.query.get("ticket")
            && self.hub.ticket_allows(ticket, &request.path)
        {
            return true; // EventSource, images, PDF frames and downloads cannot set headers
        }
        let mut given = String::new();
        if let Some(bearer) = request
            .headers
            .get("authorization")
            .filter(|b| b.starts_with("Bearer "))
        {
            given = bearer[7..].to_string();
        }
        same_secret(&given, &self.hub.token)
    }

    fn reply(&self, stream: &mut TcpStream, response: Response, close: bool) {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\n",
            response.status,
            reason(response.status)
        );
        head.push_str(&format!(
            "Server: handfree\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            response.kind,
            response.body.len()
        ));
        head.push_str("Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n");
        if close {
            head.push_str("Connection: close\r\n");
        }
        for (k, v) in &response.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&response.body);
        let _ = stream.flush();
    }

    fn handle(&self, stream: &mut TcpStream, request: Request) {
        lock(&self.hub.shared.requests).insert(std::thread::current().id(), HashSet::new());
        let _hold = RequestHold(&self.hub);
        if request.method == "GET" {
            self.get(stream, request);
        } else {
            self.post(stream, request);
        }
    }

    fn get(&self, stream: &mut TcpStream, request: Request) {
        // The Host check comes before every static file too: a foreign name pointed at loopback must not read them.
        if !self.own_host(&request) {
            self.reply(
                stream,
                Response::text(403, "Not this server's host.\n"),
                request.close,
            );
            return;
        }
        if request.path == "/"
            && let Some(token) = request.query.get("token")
            && !same_secret(token, &self.hub.token)
        {
            self.reply(
                stream,
                Response::text(403, "This link is not valid for the running server.\n"),
                request.close,
            );
            return;
        }
        if let Some((kind, data)) = self.assets.get(&request.path) {
            let data: Vec<u8> = if request.path == "/" {
                themed(data)
            } else {
                data.to_vec()
            };
            let response = Response::new(200, kind, data).header(
                "Content-Security-Policy",
                "default-src 'self'; img-src 'self' data: blob: https://www.google.com https://*.gstatic.com; frame-src 'self' blob: http://localhost:* http://127.0.0.1:*; frame-ancestors 'none'",
            );
            self.reply(stream, response, request.close);
            return;
        }
        if !self.allowed(&request, false) {
            self.reply(stream, Response::text(403, "Open handfree with the address `handfree web` printed; this one carries no sign-in.\n"), request.close);
            return;
        }
        // `route` yields an empty list for a path it does not split, so the parts are checked before they are
        // indexed: `/` took p[0] of nothing and took the whole server down with it.
        if let Some(parts) = route(&request.path, 5)
            .filter(|p| p.len() >= 4 && p[0] == "api" && p[1] == "sessions" && p[3] == "events")
        {
            match self.hub.controller(parts[2]) {
                Ok(controller) => {
                    let raw = request
                        .headers
                        .get("last-event-id")
                        .cloned()
                        .or_else(|| request.query.get("after").cloned());
                    let after = raw
                        .filter(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_digit()))
                        .and_then(|r| r.parse::<i64>().ok());
                    self.events(stream, &controller, after);
                }
                Err(e) => self.reply(stream, Response::json(&e.payload, e.status), true),
            }
            return;
        }
        let response = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.route_get(&request)
        })) {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => Response::json(&e.payload, e.status),
            Err(panic) => Response::json(&unexpected(&panic_text(panic)), 500),
        };
        self.reply(stream, response, request.close);
    }

    fn route_get(&self, request: &Request) -> Api<Response> {
        let hub = &self.hub;
        let parts = route(&request.path, 5);
        let q = &request.query;
        let Some(parts) = parts else {
            return Err(ApiError::new(404, "Not found."));
        };
        let body = match parts.as_slice() {
            ["api", "ticket"] => {
                let scope = q.get("scope").cloned().unwrap_or_default();
                if !valid_ticket_scope(&scope) {
                    return Err(ApiError::new(400, "That scope cannot receive a ticket."));
                }
                let held = q.get("held").cloned().unwrap_or_default();
                json!({"ticket": hub.issue_ticket(&scope, &held), "expires_in": TICKET_TTL.as_secs()})
            }
            ["api", "workbench", "bootstrap.js"] => {
                let values = pyjson::default(&Value::Object(workbench::state_read()))
                    .replace('<', "\\u003c");
                return Ok(Response::new(
                    200,
                    "text/javascript; charset=utf-8",
                    format!("window.freehandSavedState={values};").into_bytes(),
                ));
            }
            ["api", "workbench", action] => {
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                self.workbench.get(action, &query)?
            }
            ["api", "sessions", sid, "pdf"] => {
                let controller = hub.controller(sid)?;
                let file = linked_file(
                    &controller,
                    q.get("path").map(String::as_str).unwrap_or_default(),
                )?;
                let info = file_preview(&file)?;
                if info["kind"] != "pdf" {
                    return Err(ApiError::new(415, "Not a PDF."));
                }
                let body = fs::read(&file)
                    .map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
                if body.len() as u64 > PREVIEW_MAX {
                    return Err(ApiError::new(413, "PDF is too large."));
                }
                return Ok(Response::new(200, "application/pdf", body)
                    .header("Content-Disposition", "inline")
                    .header("Content-Security-Policy", "sandbox; frame-ancestors 'self'"));
            }
            ["api", "ping"] => {
                let mut status = json!({"build": lock(&hub.build).clone(), "version": crate::cli::VERSION, "busy": hub.busy() || self.workbench.terminals_running(), "pid": std::process::id()});
                if q.get("update").map(String::as_str) == Some("1") {
                    let (ticket, blocked) = hub.update_status(None);
                    status["update_ticket"] = ticket.map_or(Value::Null, Value::String);
                    status["update_blocked"] = json!(blocked);
                }
                status
            }
            ["api", "state"] => {
                let limit = q
                    .get("projects")
                    .filter(|p| p.chars().all(|c| c.is_ascii_digit()))
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(MAX_LISTED);
                let mut every: Vec<Value> = q
                    .get("all")
                    .map(|a| {
                        a.split('\n')
                            .filter(|p| !p.is_empty())
                            .map(|p| json!(p))
                            .collect()
                    })
                    .unwrap_or_default();
                if q.get("all_no_project").map(String::as_str) == Some("1") {
                    every.push(Value::Null);
                }
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                let location = hub.location(&query)?;
                hub.overview(location.as_deref(), limit, &every)?
            }
            ["api", "models"] => {
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                let cfg = match q.get("connection").filter(|c| !c.is_empty()) {
                    Some(cid) => {
                        let all = settings::load_settings();
                        let mut cfg = all
                            .get("connections")
                            .and_then(|c| c.get(cid.as_str()))
                            .and_then(|p| p.get("config"))
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        // The profile's saved list is found by its own connection ID, which a profile carries only as its key.
                        cfg.insert("connection_id".into(), json!(cid));
                        cfg
                    }
                    None => settings::new_config(
                        hub.location(&query)?.as_deref().unwrap_or(&hub.cwd),
                        true,
                        &Map::new(),
                    )
                    .map_err(ApiError::from)?,
                };
                models_reply(&cfg)?
            }
            ["api", "model-icons", name] if name.ends_with(".svg") => {
                return Err(ApiError::new(404, "No such icon."));
            }
            ["api", "sidebar"] => hub.sidebar(q)?,
            ["api", "archived"] => {
                let project = if q.get("no_project").map(String::as_str) == Some("1") {
                    Value::Null
                } else {
                    json!(q.get("path").cloned().unwrap_or_default())
                };
                json!({"hits": session::all_sessions().iter().filter(|s| truthy(s.data.get("archived").unwrap_or(&Value::Null)) && s.interactive() && s.data.get("project").or_else(|| s.data.get("cwd")).cloned().unwrap_or(Value::Null) == project).map(|s| hub.row(s)).collect::<Vec<_>>()})
            }
            ["api", "commands"] => {
                let sid = q.get("session").cloned().unwrap_or_default();
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                let location = hub.location(&query)?;
                let controller = if sid.is_empty() {
                    None
                } else {
                    Some(hub.controller(&sid)?)
                };
                json!({"commands": hub.commands(location.as_deref(), controller.as_deref())})
            }
            ["api", "settings"] => {
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                hub.settings(hub.location(&query)?.as_deref())?
            }
            ["api", "search"] => {
                let needle: String = q
                    .get("q")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                json!({"hits": hub.search(&needle, 40), "projects": hub.found_projects(&needle, hub.location(&query)?.as_deref())})
            }
            ["api", "files"] => {
                let query = Value::Object(q.iter().map(|(k, v)| (k.clone(), json!(v))).collect());
                let location = hub.location(&query)?;
                json!({"files": location.map(|c| hub.files(&c, q.get("q").map(String::as_str).unwrap_or_default())).unwrap_or_default()})
            }
            ["api", "mcp", name, "tools"] => {
                let servers = crate::mcp::servers(&settings::load_settings());
                let Some((_, spec)) = servers.iter().find(|(n, _)| n == name) else {
                    return Err(ApiError::new(404, "No such MCP server."));
                };
                let mut client = crate::mcp::open_client(name, spec, Duration::from_secs(30))
                    .map_err(|e| ApiError::new(502, &format!("{name}: {e}")))?;
                let tools = client
                    .tools()
                    .map_err(|e| ApiError::new(502, &format!("{name}: {e}")))?;
                json!({"tools": tools.iter().map(|t| json!({"name": t["name"], "description": t.get("description").and_then(Value::as_str).unwrap_or_default().trim().chars().take(400).collect::<String>()})).collect::<Vec<_>>()})
            }
            ["api", "sessions", sid] => {
                let c = hub.controller(sid)?;
                let mode = q.get("history").map(String::as_str);
                let before = if matches!(mode, Some("recent") | Some("sent")) {
                    q.get("before").map(String::as_str).unwrap_or("")
                } else {
                    ""
                };
                if !before.is_empty() || mode == Some("sent") {
                    // A cursor is "user-index:byte-offset"; validate it before it reaches the index.
                    let cursor_ok = before.split_once(':').is_some_and(|(a, b)| {
                        !a.is_empty()
                            && a.len() <= 12
                            && a.bytes().all(|c| c.is_ascii_digit())
                            && !b.is_empty()
                            && b.len() <= 20
                            && b.bytes().all(|c| c.is_ascii_digit())
                    });
                    if !cursor_ok {
                        return Err(ApiError::new(400, "Invalid history cursor."));
                    }
                    if mode == Some("sent") {
                        let (sent, older) = c.page_sent(before).ok_or_else(|| {
                            ApiError::coded(
                                409,
                                "Conversation changed. Reopen it to see earlier messages.",
                                "history_changed",
                            )
                        })?;
                        json!({"sent": sent, "older": older})
                    } else {
                        let (history, older, previews) =
                            c.page_history(before).ok_or_else(|| {
                                ApiError::coded(
                                    409,
                                    "Conversation changed. Reopen it to see earlier messages.",
                                    "history_changed",
                                )
                            })?;
                        json!({"history": history, "older": older, "previews": previews})
                    }
                } else {
                    let mut page = c.opening_history(mode == Some("recent")).ok_or_else(|| {
                        ApiError::coded(
                            409,
                            "Conversation changed. Reopen it to see earlier messages.",
                            "history_changed",
                        )
                    })?;
                    if let Some(map) = page.as_object_mut() {
                        map.insert("state".into(), c.state());
                        map.insert(
                            "asset_ticket".into(),
                            json!(hub.issue_ticket(&format!("/api/sessions/{sid}/"), "")),
                        );
                        map.insert(
                            "asset_ticket_expires_in".into(),
                            json!(TICKET_TTL.as_secs()),
                        );
                    }
                    page
                }
            }
            [
                "api",
                "sessions",
                sid,
                folder @ ("images" | "queued-images"),
                name,
            ] => {
                if !is_picture(name) {
                    return Err(ApiError::new(404, "No such image."));
                }
                let mut folder_path = hub.controller(sid)?.dir.clone();
                if *folder == "queued-images" {
                    folder_path = folder_path.join(".state").join("queue");
                }
                let path = folder_path.join("images").join(name);
                if !path.is_file() {
                    return Err(ApiError::new(404, "No such image."));
                }
                let data = fs::read(&path).map_err(|_| ApiError::new(404, "No such image."))?;
                let kind = match path.extension().and_then(|e| e.to_str()) {
                    Some("png") => "image/png",
                    Some("jpg") => "image/jpeg",
                    Some("gif") => "image/gif",
                    _ => "image/webp",
                };
                return Ok(Response::new(200, kind, data)
                    .header("Cache-Control", "private, max-age=86400"));
            }
            ["api", "sessions", sid, "file"] => {
                let (data, kind) = hub
                    .controller(sid)?
                    .image_file(q.get("path").map(String::as_str).unwrap_or_default())
                    .map_err(|(status, message)| ApiError::new(status, &message))?;
                return Ok(Response::new(200, kind, data).header("Cache-Control", "no-store"));
            }
            [
                "api",
                "sessions",
                sid,
                action @ ("file-info" | "file-preview" | "download"),
            ] => {
                let controller = hub.controller(sid)?;
                let path = linked_file(
                    &controller,
                    q.get("path").map(String::as_str).unwrap_or_default(),
                )?;
                match *action {
                    "file-info" => linked_file_info(&path),
                    "file-preview" => {
                        let mut info = file_preview(&path)?;
                        if info["kind"] == "html" {
                            info["preview_url"] = json!(hub.preview_url(&path));
                        }
                        info
                    }
                    _ => {
                        if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > DOWNLOAD_MAX {
                            return Err(ApiError::new(
                                413,
                                "This file is too large to download here. Use Show in folder instead.",
                            ));
                        }
                        let body = fs::read(&path).map_err(|_| {
                            ApiError::new(404, "This file could not be found or read.")
                        })?;
                        if body.len() as u64 > DOWNLOAD_MAX {
                            return Err(ApiError::new(
                                413,
                                "This file is too large to download here. Use Show in folder instead.",
                            ));
                        }
                        // Never serve model-written HTML/SVG as our page's origin, even when opened outside the UI.
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        return Ok(Response::new(200, "application/octet-stream", body)
                            .header(
                                "Content-Disposition",
                                &format!(
                                    "attachment; filename=download; filename*=UTF-8''{}",
                                    percent_encode(&name, "")
                                ),
                            )
                            .header(
                                "Content-Security-Policy",
                                "sandbox; default-src 'none'; frame-ancestors 'none'",
                            ));
                    }
                }
            }
            ["api", "sessions", sid, "changes"] => {
                let c = hub.controller(sid)?;
                for name in ["commit", "to"] {
                    if let Some(value) = q.get(name).filter(|v| !v.is_empty()) {
                        let sha = value.len() >= 7
                            && value.len() <= 64
                            && value
                                .chars()
                                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
                        if !sha {
                            return Err(ApiError::new(400, "That is not a checkpoint."));
                        }
                    }
                }
                c.changes(
                    q.get("commit").map(String::as_str),
                    q.get("to").map(String::as_str),
                )?
            }
            ["api", "sessions", sid, "rewind-preview"] => {
                let c = hub.controller(sid)?;
                let n = q.get("n").and_then(|n| n.parse::<i64>().ok()).unwrap_or(-1);
                let mut preview = c.rewind_preview(n)?;
                if self.workbench.idle_folder(&c.workdir(), false).is_err() {
                    preview = json!({"files": [], "off": "Another conversation is working in this folder. Only the conversation will be undone."});
                }
                preview
            }
            ["api", "sessions", sid, "context"] => hub.controller(sid)?.context(),
            ["api", "sessions", sid, "export"] => {
                let c = hub.controller(sid)?;
                let md = q.get("format").map(String::as_str) == Some("md");
                let body = if md {
                    crate::export::export_markdown(&c.dir)
                } else {
                    crate::export::export_html(&c.dir)
                };
                let ext = if md { "md" } else { "html" };
                // Named after the session's title, cleaned of what a file name cannot hold; an ASCII name for old browsers.
                let raw_title = session::info(&c.dir).map(|s| s.title).unwrap_or_default();
                let cleaned: String = raw_title
                    .chars()
                    .filter(|c| {
                        !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                            && (*c as u32) >= 32
                    })
                    .collect();
                let mut title = String::new();
                let mut run = false;
                for c in cleaned.chars() {
                    if c.is_whitespace() || c == '.' {
                        run = true;
                    } else {
                        if run && !title.is_empty() {
                            title.push('-');
                        }
                        run = false;
                        title.push(c);
                    }
                }
                let title: String = title.trim_matches(['-', '_']).chars().take(80).collect();
                let plain: String = title
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                let plain = plain.trim_matches(['-', '_']).to_string();
                let dir_name = c
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let plain = if plain.is_empty() {
                    dir_name.clone()
                } else {
                    plain
                };
                let wide = percent_encode(
                    &format!(
                        "freehand-{}.{ext}",
                        if title.is_empty() { dir_name } else { title }
                    ),
                    "",
                );
                return Ok(Response::new(
                    200,
                    if md {
                        "text/markdown; charset=utf-8"
                    } else {
                        "text/html; charset=utf-8"
                    },
                    body.into_bytes(),
                )
                .header(
                    "Content-Disposition",
                    &format!(
                        "attachment; filename=\"freehand-{plain}.{ext}\"; filename*=UTF-8''{wide}"
                    ),
                )
                .header("Content-Security-Policy", "sandbox"));
            }
            ["api", "sessions", sid, "models"] => {
                let controller = hub.controller(sid)?;
                let cfg = home::read_json(&controller.dir.join("config.json"))
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                models_reply(&cfg)?
            }
            _ => return Err(ApiError::new(404, "Not found.")),
        };
        Ok(Response::json(&body, 200))
    }

    /// Server-sent events: the session's state first, then any missed buffered events (Last-Event-ID), then live.
    fn events(&self, stream: &mut TcpStream, c: &Controller, after: Option<i64>) {
        let (inbox, mut hello_seq) = c.listen();
        let missed = after.and_then(|a| c.replay_after(a));
        let snapshot = if after.is_some() && missed.is_none() {
            match c.opening_history(true) {
                Some(snapshot) => Some(snapshot),
                None => {
                    let body = json!({
                        "error": "Conversation changed. Reopen it to see new messages.",
                        "code": "history_changed"
                    });
                    self.reply(stream, Response::json(&body, 409), true);
                    return;
                }
            }
        } else {
            None
        };
        let head = "HTTP/1.1 200 OK\r\nServer: handfree\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\r\n";
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let mut hello = json!({"type": "hello", "resumed": missed.is_some(), "seq": hello_seq});
        if let Some(snapshot) = snapshot {
            hello_seq = snapshot["seq"].as_i64().unwrap_or(hello_seq);
            hello["snapshot"] = snapshot;
            hello["seq"] = json!(hello_seq);
        }
        hello["state"] = c.state();
        let mut pending: Vec<Value> = vec![hello];
        pending.extend(missed.unwrap_or_default());
        loop {
            let event = if !pending.is_empty() {
                Some(pending.remove(0))
            } else {
                match inbox.recv_timeout(PING) {
                    Ok(event) => {
                        if event["seq"].as_i64().unwrap_or(0) <= hello_seq {
                            continue;
                        }
                        Some(event)
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            };
            let data = match &event {
                Some(event) => {
                    let eid = event
                        .get("seq")
                        .map(|s| {
                            format!(
                                "id: {s}
"
                            )
                        })
                        .unwrap_or_default();
                    format!("{eid}data: {}\n\n", pyjson::unicode(event))
                }
                None => ": ping\n\n".to_string(),
            };
            if stream.write_all(data.as_bytes()).is_err() || stream.flush().is_err() {
                break;
            }
        }
        // The listener goes when the page does; the channel is dropped with this function.
    }

    fn post(&self, stream: &mut TcpStream, request: Request) {
        if !self.allowed(&request, true) {
            // The body is not read: the connection cannot carry another request, which would start inside it.
            self.reply(stream, Response::json(&json!({"error": "This request did not come from Freehand's own page.", "code": "forbidden"}), 403), true);
            return;
        }
        let mut close = request.close;
        let response = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.route_post(&request)
        })) {
            Ok(Ok(payload)) => Response::json(&payload, 200),
            Ok(Err(e)) => {
                if matches!(e.status, 400 | 413) {
                    close = true; // perhaps refused before the body was read: as above
                }
                Response::json(&e.payload, e.status)
            }
            Err(panic) => {
                close = true;
                Response::json(&unexpected(&panic_text(panic)), 500)
            }
        };
        self.reply(stream, response, close);
    }

    fn route_post(&self, request: &Request) -> Api<Value> {
        let hub = &self.hub;
        let Some(parts) = route(&request.path, 4) else {
            return Err(ApiError::new(404, "Not found."));
        };
        let data: Value = serde_json::from_slice(&request.body)
            .map_err(|_| ApiError::new(400, "The request body is not JSON."))?;
        let Some(data) = data.as_object() else {
            return Err(ApiError::new(
                400,
                "The request body must be a JSON object.",
            ));
        };
        let data = Value::Object(data.clone());
        if parts.as_slice() == ["api", "shutdown"] && data.get("update_ticket").is_some() {
            let ticket = crate::export::pystr(data.get("update_ticket").unwrap_or(&Value::Null));
            if hub.update_status(Some(&ticket)).0.is_none() {
                return Err(ApiError::new(409, "Handfree is in use."));
            }
            hub.stopping.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            return Ok(json!({"ok": true}));
        }
        // Flushing the desktop's own drafts is necessary even as the last step of a restart.
        let passive = parts.as_slice() == ["api", "model-icons"]
            || parts.as_slice() == ["api", "workbench", "state"];
        let _pending_reply = hub.pending_reply();
        let _using = hub.using_service(!passive)?;
        match parts.as_slice() {
            ["api", "model-icons"] => Ok(json!({"icons": Value::Object(Map::new())})),
            ["api", "workbench", action] => Ok(self.workbench.post(action, &data)?),
            ["api", "shutdown"] => {
                if hub.busy() {
                    return Err(ApiError::new(409, "Something is running here."));
                }
                hub.stopping.store(true, Ordering::SeqCst);
                let _ = TcpStream::connect(("127.0.0.1", self.port));
                Ok(json!({"ok": true}))
            }
            ["api", "trust"] => {
                settings::set_trust(
                    &hub.folder(data.get("cwd"))?,
                    truthy(data.get("trusted").unwrap_or(&Value::Null)),
                )
                .map_err(ApiError::from)?;
                Ok(json!({"ok": true}))
            }
            ["api", "sessions"] => Ok(
                json!({"id": hub.create(hub.location(&data)?.as_deref(), data.get("worktree"))?.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()}),
            ),
            ["api", "projects"] => Ok(
                json!({"path": hub_list_project(&crate::export::pystr(data.get("path").unwrap_or(&Value::Null)), !truthy(data.get("remove").unwrap_or(&Value::Null)))?}),
            ),
            ["api", "settings"] => {
                let key = crate::export::pystr(data.get("key").unwrap_or(&Value::Null));
                let value = data.get("value").cloned().unwrap_or(Value::Null);
                let allowed = setting_choices(&key).is_some_and(|c| {
                    c.iter().any(|v| {
                        v == &value
                            && !(matches!(
                                key.as_str(),
                                "progress_updates" | "next_question" | "request_user_input"
                            ) && !value.is_null()
                                && !value.is_boolean())
                    })
                });
                if !allowed {
                    return Err(ApiError::new(
                        400,
                        &format!("{key} cannot be set to that here."),
                    ));
                }
                if value.is_null() {
                    let mut kept = settings::read_settings().map_err(ApiError::from)?;
                    kept.shift_remove(&key);
                    settings::write_settings(&kept)
                        .map_err(|e| ApiError::new(409, &e.to_string()))?;
                } else {
                    settings::save_setting(&key, value).map_err(ApiError::from)?;
                }
                Ok(hub.settings(hub.location(&data)?.as_deref())?)
            }
            ["api", "login"] => {
                let service = data
                    .get("service")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if service == "chatgpt" {
                    return Ok(json!({"signin": Arc::clone(hub).sign_in()}));
                }
                hub.save_key(
                    service,
                    &crate::export::pystr(data.get("key").unwrap_or(&Value::Null)),
                    truthy(data.get("default").unwrap_or(&Value::Null)),
                )?;
                Ok(hub.settings(hub.location(&data)?.as_deref())?)
            }
            ["api", "provider"] => {
                hub.use_service(&crate::export::pystr(
                    data.get("service").unwrap_or(&Value::Null),
                ))?;
                Ok(hub.settings(hub.location(&data)?.as_deref())?)
            }
            ["api", "logout"] => {
                hub.sign_out(&crate::export::pystr(
                    data.get("service").unwrap_or(&Value::Null),
                ))?;
                Ok(hub.settings(hub.location(&data)?.as_deref())?)
            }
            ["api", "mcp"] => {
                let name = crate::export::pystr(data.get("name").unwrap_or(&Value::Null));
                let raw = settings::read_settings()
                    .map_err(ApiError::from)?
                    .get("mcp_servers")
                    .cloned()
                    .unwrap_or(json!({}));
                let mut servers = raw.as_object().cloned().unwrap_or_default();
                if truthy(data.get("remove").unwrap_or(&Value::Null)) {
                    servers.shift_remove(&name);
                    settings::save_setting("mcp_servers", Value::Object(servers))
                        .map_err(ApiError::from)?;
                    return hub.settings(hub.location(&data)?.as_deref());
                }
                if !crate::workbench::is_server_name(&name) {
                    return Err(ApiError::new(
                        400,
                        "A server's name is letters, digits, `_`, `.` and `-`.",
                    ));
                }
                let mut data = data.clone();
                if data.get("command_line").is_some() || data.get("pairs_line").is_some() {
                    let (argv, pairs) = workbench::parse_mcp(
                        &crate::export::pystr(data.get("command_line").unwrap_or(&Value::Null)),
                        &crate::export::pystr(data.get("pairs_line").unwrap_or(&Value::Null)),
                    )?;
                    data["argv"] = json!(argv);
                    data["pairs"] = Value::Object(pairs);
                }
                let pairs: Map<String, Value> = data
                    .get("pairs")
                    .and_then(Value::as_object)
                    .map(|p| {
                        p.iter()
                            .filter(|(k, v)| !k.is_empty() && v.is_string())
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                let url = crate::export::pystr(data.get("url").unwrap_or(&Value::Null));
                let spec = if url.starts_with("http://") || url.starts_with("https://") {
                    let mut spec = Map::new();
                    spec.insert("url".into(), json!(url));
                    if !pairs.is_empty() {
                        spec.insert("headers".into(), Value::Object(pairs));
                    }
                    Value::Object(spec)
                } else if let Some(argv) = data
                    .get("argv")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty() && a.iter().all(Value::is_string))
                {
                    let mut spec = Map::new();
                    spec.insert("command".into(), argv[0].clone());
                    spec.insert("args".into(), json!(argv[1..].to_vec()));
                    if !pairs.is_empty() {
                        spec.insert("env".into(), Value::Object(pairs));
                    }
                    Value::Object(spec)
                } else {
                    return Err(ApiError::new(
                        400,
                        "Give the command that starts the server, or its http(s) address.",
                    ));
                };
                servers.insert(name, spec);
                settings::save_setting("mcp_servers", Value::Object(servers))
                    .map_err(ApiError::from)?;
                Ok(hub.settings(hub.location(&data)?.as_deref())?)
            }
            ["api", "sessions", sid, action] => {
                let c = hub.controller(sid)?;
                match *action {
                    "file-action" => {
                        let path = linked_file(
                            &c,
                            &crate::export::pystr(data.get("path").unwrap_or(&Value::Null)),
                        )?;
                        let action =
                            crate::export::pystr(data.get("action").unwrap_or(&Value::Null));
                        let url = if action == "browser"
                            && matches!(suffix_of(&path).as_str(), "html" | "htm")
                        {
                            hub.preview_url(&path)
                        } else {
                            String::new()
                        };
                        linked_file_action(
                            &path,
                            &action,
                            &url,
                            &crate::export::pystr(data.get("editor").unwrap_or(&json!("code"))),
                        )?;
                        Ok(json!({"ok": true}))
                    }
                    "message" => {
                        let caps = c.capabilities();
                        let mut images: Vec<(String, Vec<u8>)> = vec![];
                        for img in data
                            .get("images")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .take(caps.max_images)
                        {
                            let raw = base64::Engine::decode(
                                &base64::engine::general_purpose::STANDARD,
                                img.get("data").and_then(Value::as_str).unwrap_or_default(),
                            )
                            .map_err(|_| ApiError::new(400, "An image could not be read."))?;
                            if raw.len() > caps.max_image_bytes {
                                return Err(ApiError::new(
                                    413,
                                    &format!(
                                        "{} is larger than {} MB.",
                                        crate::export::pystr(
                                            img.get("name").unwrap_or(&json!("An image"))
                                        ),
                                        caps.max_image_bytes / 1_000_000
                                    ),
                                ));
                            }
                            images.push((
                                crate::export::pystr(img.get("name").unwrap_or(&json!("image"))),
                                raw,
                            ));
                        }
                        images.extend(hub.pictures(&c, data.get("pictures"))?); // kept with the session: sent once more
                        images.truncate(caps.max_images);
                        let mode = data.get("mode").and_then(Value::as_str).unwrap_or("steer");
                        if !matches!(mode, "steer" | "queue") {
                            return Err(ApiError::new(400, "Message mode must be steer or queue."));
                        }
                        let text = hub.expand(
                            &c,
                            &crate::export::pystr(data.get("text").unwrap_or(&Value::Null)),
                        );
                        let note = (!images.is_empty() && !caps.accepts_images()).then(|| {
                            format!(
                                "{} does not accept images natively; they are saved in the session and passed to the model as local files for bash.",
                                caps.model
                            )
                        });
                        Ok(json!({"result": c.send(&text, images, mode)?, "note": note}))
                    }
                    "shell" => {
                        let command =
                            crate::export::pystr(data.get("command").unwrap_or(&Value::Null));
                        let share = data.get("share").map(truthy).unwrap_or(true);
                        Ok(c.shell(&command, share)?)
                    }
                    "revert-files" => {
                        let paths = data.get("paths").cloned().unwrap_or(Value::Null);
                        let Some(paths) = paths
                            .as_array()
                            .filter(|p| !p.is_empty() && p.iter().all(Value::is_string))
                        else {
                            return Err(ApiError::new(400, "Choose the files to put back."));
                        };
                        let paths: Vec<String> = paths.iter().map(crate::export::pystr).collect();
                        Ok(c.revert_files(&paths)?)
                    }
                    "put-back" => {
                        self.workbench.idle_folder(&c.workdir(), false)?;
                        let mut out = c.put_back()?;
                        out["state"] = c.state();
                        Ok(out)
                    }
                    "undo" => {
                        self.workbench.idle_folder(&c.workdir(), false)?;
                        let mut out = c.undo()?;
                        out["state"] = c.state();
                        Ok(out)
                    }
                    "rewind" => {
                        c.idle()?;
                        if matches!(
                            data.get("what").and_then(Value::as_str),
                            Some("code" | "both")
                        ) && self.workbench.idle_folder(&c.workdir(), false).is_err()
                        {
                            return Err(ApiError::with(
                                409,
                                "Another conversation is working in this folder. Uncheck ‘Revert file changes’ to undo the conversation only, or stop that conversation first.",
                                "folder_busy",
                                &[],
                            ));
                        }
                        let n = data.get("n").and_then(Value::as_i64).unwrap_or(-1);
                        let asked: Vec<Value> = control::history(&c.dir)
                            .into_iter()
                            .filter(|e| e["type"] == "user" && e.get("n") == Some(&json!(n)))
                            .collect();
                        let done = c.rewind(
                            n,
                            &crate::export::pystr(data.get("what").unwrap_or(&Value::Null)),
                            data.get("force") == Some(&json!(true)),
                        )?;
                        // The message's images, for the input (or to send again): they stay in the session's folder.
                        let pictures = if done["conversation"] == json!(true) {
                            asked
                                .first()
                                .and_then(|e| e.get("pictures").cloned())
                                .unwrap_or(json!([]))
                        } else {
                            json!([])
                        };
                        let mut out = done.clone();
                        out["pictures"] = pictures;
                        out["state"] = c.state();
                        out["history"] = json!(control::history(&c.dir));
                        Ok(out)
                    }
                    "flag" => {
                        let name = crate::export::pystr(data.get("name").unwrap_or(&Value::Null));
                        if !matches!(name.as_str(), "pinned" | "archived") {
                            return Err(ApiError::new(400, "A session is pinned or archived."));
                        }
                        hub.flag(sid, &name, truthy(data.get("on").unwrap_or(&Value::Null)))?;
                        Ok(json!({"state": c.state()}))
                    }
                    "branch" => Ok(
                        json!({"id": c.branch(data.get("n").and_then(Value::as_i64).unwrap_or(-1))?.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()}),
                    ),
                    "delete" => {
                        hub.remove(sid)?;
                        Ok(json!({"ok": true}))
                    }
                    "interrupt" => {
                        c.interrupt();
                        Ok(json!({"ok": true}))
                    }
                    "answer" => {
                        if !data.as_object().is_some_and(|m| m.contains_key("answers")) {
                            return Err(ApiError::new(
                                400,
                                "An answer or explicit skip is required.",
                            ));
                        }
                        let id = data
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let answers = match data.get("answers") {
                            Some(Value::Null) | None => None,
                            Some(Value::Array(list)) => {
                                let mut out = Vec::new();
                                for item in list {
                                    let Some(text) = item.as_str() else {
                                        return Err(ApiError::new(400, "Answers must be strings."));
                                    };
                                    out.push(text.to_string());
                                }
                                Some(out)
                            }
                            _ => return Err(ApiError::new(400, "Answers must be strings.")),
                        };
                        c.answer_questions(&id, answers).map_err(ApiError::from)?;
                        Ok(json!({"ok": true}))
                    }
                    "queue-effort" => {
                        c.set_queue_effort(
                            &crate::export::pystr(data.get("queue_id").unwrap_or(&Value::Null)),
                            &crate::export::pystr(data.get("reasoning_effort").unwrap_or(&Value::Null)),
                        )?;
                        Ok(json!({"ok": true}))
                    }
                    "unqueue" => {
                        c.unqueue(
                            &crate::export::pystr(data.get("text").unwrap_or(&Value::Null)),
                            &crate::export::pystr(data.get("queue_id").unwrap_or(&Value::Null)),
                        )?;
                        Ok(json!({"state": c.state()}))
                    }
                    "suggestion" => {
                        let turn = data.get("turn").and_then(Value::as_str).unwrap_or_default();
                        Ok(c.suggest(turn, data.get("cancel") == Some(&Value::Bool(true)))?)
                    }
                    "config" => {
                        c.configure(
                            &crate::export::pystr(data.get("key").unwrap_or(&Value::Null)),
                            data.get("value").unwrap_or(&Value::Null),
                        )?;
                        Ok(json!({"state": c.state()}))
                    }
                    "title" => {
                        let title: String =
                            crate::export::pystr(data.get("title").unwrap_or(&Value::Null))
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                                .chars()
                                .take(200)
                                .collect();
                        session::set_title(&c.dir, &title).map_err(ApiError::from)?;
                        c.emit(json!({"type": "title", "title": c.state()["title"]})); // the other tabs
                        Ok(json!({"state": c.state()}))
                    }
                    _ => Err(ApiError::new(404, "Not found.")),
                }
            }
            _ => Err(ApiError::new(404, "Not found.")),
        }
    }
}

/// One connection's slot in `CONNECTIONS_MAX`, returned however the handler ends.
struct Live(Arc<AtomicUsize>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn route(path: &str, max: usize) -> Option<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    (parts.len() <= max).then_some(parts)
}

/// One `\n`-terminated line, refused rather than buffered when it does not end within `max` bytes.
/// `Ok(None)` is the end of the stream.
fn read_head_line(reader: &mut impl BufRead, max: usize) -> Result<Option<String>, ()> {
    let mut buf = Vec::new();
    let read = reader
        .take(max as u64 + 1)
        .read_until(b'\n', &mut buf)
        .map_err(|_| ())?;
    if read == 0 {
        return Ok(None);
    }
    if read > max {
        return Err(());
    }
    String::from_utf8(buf).map(Some).map_err(|_| ())
}

/// What reading a request's head ended in. `TooLarge` is answered with a 431 rather than dropped: a client that
/// sent one enormous line should learn why, and a cut connection looks like a server that died.
enum Head {
    Request(Request),
    TooLarge,
    Closed,
}

/// The answer to a connection over `CONNECTIONS_MAX`: refused, not queued, and the client is told so.
const TOO_MANY_CONNECTIONS: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// The answer to a head that does not fit in `HEAD_MAX`.
const HEAD_TOO_LARGE: &[u8] =
    b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

fn read_request(stream: &mut TcpStream, token: &str) -> Head {
    let mut reader = match stream.try_clone() {
        Ok(clone) => BufReader::new(clone),
        Err(_) => return Head::Closed,
    };
    // LINE_MAX is the smaller of the two, so the request line is already within the total.
    let line = match read_head_line(&mut reader, LINE_MAX) {
        Ok(Some(line)) => line,
        Ok(None) => return Head::Closed,
        Err(()) => return Head::TooLarge,
    };
    let mut used = line.len();
    let mut parts = line.trim_end().split(' ');
    let method = parts.next().map(str::to_string);
    let target = parts.next().map(str::to_string);
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    let (Some(method), Some(target)) = (method, target) else {
        return Head::Closed;
    };
    let mut headers: HashMap<String, String> = HashMap::new();
    let mut size = 0;
    // A blank line ends the headers; the end of the stream ends them too.
    loop {
        let header = match read_head_line(&mut reader, LINE_MAX) {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(()) => return Head::TooLarge,
        };
        used += header.len();
        if used > HEAD_MAX {
            return Head::TooLarge;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                size = value.trim().parse::<u64>().unwrap_or(0);
            }
            headers.insert(name.trim().to_lowercase(), value.trim().to_string());
        }
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut params: HashMap<String, String> = HashMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        params
            .entry(percent_decode(k))
            .or_insert_with(|| percent_decode(&v.replace('+', " ")));
    }
    let mut body = vec![];
    let mut close = version == "HTTP/1.0";
    // The token is checked here, before a body is allocated: a local process without it used to be able to ask
    // for 64 MB per connection and have it read into memory before the handler said 401.
    let bearer = headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|given| given == token);
    if size > 0 && !bearer {
        close = true;
        return Head::Request(Request {
            method,
            path,
            query: params,
            headers,
            body,
            close,
        });
    }
    if size > BODY_MAX {
        close = true;
        return Head::Request(Request {
            method,
            path,
            query: params,
            headers,
            body,
            close,
        });
    }
    if size > 0 {
        body.resize(size as usize, 0);
        if reader.read_exact(&mut body).is_err() {
            close = true;
        }
    }
    Head::Request(Request {
        method,
        path,
        query: params,
        headers,
        body,
        close,
    })
}

fn preview_request(hub: &Hub, mut stream: TcpStream, port: u16) {
    let request = match read_request(&mut stream, &hub.token) {
        Head::Request(request) => request,
        Head::TooLarge => return drop(stream.write_all(HEAD_TOO_LARGE)),
        Head::Closed => return,
    };
    let mut respond = |status: u16, body: &[u8], kind: &str, grant: &str| {
        let source = if grant.is_empty() {
            "'none'".to_string()
        } else {
            format!("http://127.0.0.1:{port}/{grant}/")
        };
        let head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' {source}; style-src 'unsafe-inline' {source}; img-src data: blob: {source}; font-src data: {source}; media-src {source}; connect-src {source}; base-uri 'none'; form-action 'none'; object-src 'none'\r\nConnection: close\r\n\r\n",
            reason(status),
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    };
    if request.headers.get("host").map(String::as_str) != Some(&format!("127.0.0.1:{port}")) {
        respond(
            403,
            b"Not a local preview address.",
            "text/plain; charset=utf-8",
            "",
        );
        return;
    }
    let parts: Vec<String> = request.path.split('/').map(percent_decode).collect();
    let grant = parts.get(1).cloned().unwrap_or_default();
    let relative: Vec<&String> = parts.iter().skip(2).collect();
    let root = lock(&hub.previews).get(&grant).cloned();
    // Hidden folders may hold credentials, not page assets. Recheck symlinks after files change on disk.
    let bad = root.is_none()
        || relative.is_empty()
        || relative.iter().any(|p| {
            p.is_empty()
                || p.starts_with('.')
                || p.contains('\\')
                || p.chars().any(|c| (c as u32) < 32)
        });
    if bad {
        respond(
            404,
            b"Preview file not found.",
            "text/plain; charset=utf-8",
            "",
        );
        return;
    }
    let root = root.unwrap_or_default();
    let mut path = root.clone();
    for p in &relative {
        path = path.join(p);
    }
    let path = path.canonicalize().unwrap_or(path);
    let kinds: HashMap<&str, &str> = HashMap::from([
        ("html", "text/html; charset=utf-8"),
        ("htm", "text/html; charset=utf-8"),
        ("css", "text/css; charset=utf-8"),
        ("js", "text/javascript; charset=utf-8"),
        ("mjs", "text/javascript; charset=utf-8"),
        ("json", "application/json"),
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("gif", "image/gif"),
        ("webp", "image/webp"),
        ("svg", "image/svg+xml"),
        ("ico", "image/x-icon"),
        ("avif", "image/avif"),
        ("woff", "font/woff"),
        ("woff2", "font/woff2"),
        ("ttf", "font/ttf"),
        ("otf", "font/otf"),
        ("mp4", "video/mp4"),
        ("webm", "video/webm"),
        ("mp3", "audio/mpeg"),
        ("wav", "audio/wav"),
    ]);
    let kind = kinds.get(suffix_of(&path).as_str()).copied();
    let inside = path.parent().is_some_and(|p| p.starts_with(&root)) || path.starts_with(&root);
    if !inside || kind.is_none() || !path.is_file() {
        respond(
            404,
            b"Preview file not found.",
            "text/plain; charset=utf-8",
            "",
        );
        return;
    }
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > PREVIEW_MAX {
        respond(
            413,
            b"This preview asset is too large.",
            "text/plain; charset=utf-8",
            "",
        );
        return;
    }
    match fs::read(&path) {
        Ok(body) if body.len() as u64 <= PREVIEW_MAX => respond(
            200,
            &body,
            kind.unwrap_or("application/octet-stream"),
            &grant,
        ),
        Ok(_) => respond(
            413,
            b"This preview asset is too large.",
            "text/plain; charset=utf-8",
            "",
        ),
        Err(_) => respond(
            404,
            b"Preview file not found.",
            "text/plain; charset=utf-8",
            "",
        ),
    }
}

// ---- starting and stopping -------------------------------------------------------------------------------------- //

pub struct Running {
    pub port: u16,
    /// The page's files, read once when the server starts, as the Python reads them when it imports.
    assets: Arc<Assets>,
    pub hub: Arc<Hub>,
    listener: TcpListener,
    workbench: Arc<Workbench>,
}

impl Running {
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.port, self.hub.token)
    }

    /// Serves until `hub.stopping` is set (Ctrl-C or /api/shutdown).
    pub fn serve(self: Arc<Self>) {
        let live = Arc::new(AtomicUsize::new(0));
        for mut stream in self.listener.incoming().flatten() {
            if self.hub.stopping.load(Ordering::SeqCst) {
                break;
            }
            if live.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS_MAX {
                live.fetch_sub(1, Ordering::SeqCst);
                // Over the ceiling the connection is refused rather than queued. The page's event stream retries a
                // refusal, and 503 says why instead of a connection that closes as if the server had gone.
                let _ = stream.write_all(TOO_MANY_CONNECTIONS);
                continue;
            }
            let running = Arc::clone(&self);
            let slot = Live(Arc::clone(&live));
            std::thread::spawn(move || {
                // Held for the life of the connection, so every way out of this closure gives the slot back.
                let _slot = slot;
                let server = Server {
                    hub: Arc::clone(&running.hub),
                    workbench: Arc::clone(&running.workbench),
                    assets: Arc::clone(&running.assets),
                    port: running.port,
                };
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
                let request = match read_request(&mut stream, &server.hub.token) {
                    Head::Request(request) => request,
                    Head::TooLarge => return drop(stream.write_all(HEAD_TOO_LARGE)),
                    Head::Closed => return,
                };
                server.handle(&mut stream, request);
            });
        }
    }

    /// Stops what is running so every transcript is left closed.
    pub fn close(&self) {
        for controller in lock(self.hub.controllers()).values() {
            controller.interrupt();
        }
        for controller in lock(self.hub.controllers()).values() {
            controller.close();
        }
        self.workbench.close();
    }
}

/// Starts the server on 127.0.0.1 only; `port` 0 takes any free one.
pub fn make_server(cwd: &Path, port: u16) -> std::io::Result<Arc<Running>> {
    let hub = Hub::new(cwd);
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let port = listener.local_addr()?.port();
    let workbench = Arc::clone(&hub.workbench);
    let assets = Arc::new(Assets::load());
    Ok(Arc::new(Running {
        port,
        assets,
        hub,
        listener,
        workbench,
    }))
}

/// `handfree web`: the interface in a browser window, served to this machine only.
pub fn run(args: &[String]) -> i32 {
    let parsed = match crate::cliargs::parse(
        "web",
        args,
        &["--port"],
        &["--no-open", "--json", "--background", "--daemon"],
    ) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let port: u16 = match parsed.value("--port") {
        Some(p) => match p.parse::<u16>() {
            Ok(p) => p,
            Err(_) => {
                return crate::cliargs::usage_error(
                    "web",
                    &format!("argument --port: invalid int value: '{p}'"),
                );
            }
        },
        None => 0,
    };
    if parsed.flag("--background") || parsed.flag("--daemon") {
        eprintln!(
            "The background web server is not part of handfree; run `handfree web` in the foreground."
        );
        return 2;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let running = match make_server(&cwd, port) {
        Ok(running) => running,
        Err(e) => {
            eprintln!("Could not listen on 127.0.0.1:{port} ({e}).");
            return 1;
        }
    };
    let url = running.address();
    if parsed.flag("--json") {
        println!(
            "{}",
            pyjson::unicode(&json!({"url": url, "version": crate::cli::VERSION}))
        );
    } else {
        println!(
            "handfree {} is at {url}\nIt answers this machine only, and only someone with this address. Ctrl-C stops it.",
            crate::cli::VERSION
        );
        if !parsed.flag("--no-open") {
            let _ = platform::open_with_default(&url);
        }
    }
    let _ = std::io::stdout().flush();
    // Handfree's own handler, not the `ctrlc` crate's: that one returns TRUE for every console event, so the
    // process would survive a second Ctrl-C, a window close, a logoff and a shutdown. A Ctrl-C asks the turn
    // to stop and ends the server; the page's Stop button asks the turn to stop and leaves the server up.
    crate::cancel::install_sigint();
    let serving = Arc::clone(&running);
    std::thread::spawn(move || serving.serve());
    // Both a Ctrl-C and the page's Stop set the turn flag; only a Ctrl-C ends the server. `page_stop_pending`
    // says the flag came from the page, and is cleared with the flag when the turn is over.
    while !(crate::cancel::requested() && !crate::cancel::page_stop_pending())
        && !running.hub.stopping.load(Ordering::SeqCst)
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    running.close();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder under the temporary directory, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "handfree-server-test-{label}-{}-{}",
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

        /// A workdir that exists and is already canonical, which is what `resolve_linked` hands the check.
        fn work(&self) -> PathBuf {
            let path = self.0.join("work");
            std::fs::create_dir_all(&path).unwrap();
            path.canonicalize().unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn message(err: &ApiError) -> String {
        err.payload["error"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn a_link_inside_the_workdir_resolves_to_the_real_file() {
        let scratch = Scratch::new("inside");
        let work = scratch.work();
        let file = scratch.write("work/notes.md", "hi");
        let got = resolve_linked_in(&work, std::slice::from_ref(&work), "notes.md").unwrap();
        assert_eq!(got, file.canonicalize().unwrap());
    }

    #[test]
    fn a_link_climbing_out_of_the_workdir_is_refused() {
        let scratch = Scratch::new("climb");
        let work = scratch.work();
        let secret = scratch.write("outside/secret.txt", "not yours");
        let err = resolve_linked_in(&work, std::slice::from_ref(&work), "../outside/secret.txt")
            .unwrap_err();
        assert_eq!(err.status, 404);
        // The file is there and readable; what refuses it is the root check, on the resolved path.
        assert!(secret.is_file());
        assert!(message(&err).contains("outside the session's working directory"));
    }

    #[test]
    fn an_absolute_link_outside_every_root_is_refused() {
        let scratch = Scratch::new("absolute");
        let work = scratch.work();
        let secret = scratch.write("outside/secret.txt", "not yours");
        let err = resolve_linked_in(
            &work,
            std::slice::from_ref(&work),
            &secret.to_string_lossy(),
        )
        .unwrap_err();
        assert_eq!(err.status, 404);
        assert!(message(&err).contains("outside the session's working directory"));
    }

    #[test]
    fn a_link_that_does_not_resolve_is_refused_rather_than_checked_as_written() {
        let scratch = Scratch::new("missing");
        let work = scratch.work();
        let err =
            resolve_linked_in(&work, std::slice::from_ref(&work), "sub/../missing.md").unwrap_err();
        assert_eq!(err.status, 404);
        assert!(message(&err).contains("no longer exists"));
    }

    #[test]
    fn a_file_in_the_temporary_directory_is_reachable() {
        let scratch = Scratch::new("temp");
        let work = scratch.work();
        let shot = scratch.write("shot.png", "png");
        let got =
            resolve_linked(&work, &scratch.0.join("session"), &shot.to_string_lossy()).unwrap();
        assert_eq!(got, shot.canonicalize().unwrap());
    }

    #[test]
    fn a_file_url_names_the_local_machine_only() {
        let scratch = Scratch::new("file-url");
        let work = scratch.work();
        assert_eq!(
            resolve_linked_in(&work, std::slice::from_ref(&work), "file://elsewhere/x")
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn a_path_with_a_control_character_is_not_a_path() {
        let scratch = Scratch::new("control");
        let work = scratch.work();
        assert_eq!(
            resolve_linked_in(&work, std::slice::from_ref(&work), "no	tab")
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            resolve_linked_in(&work, std::slice::from_ref(&work), "")
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn the_token_comparison_needs_the_whole_secret() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("ab", "abc"));
        assert!(!same_secret("abc", "ab"));
        assert!(!same_secret("abd", "abc"));
        assert!(!same_secret("", "abc"));
        assert!(!same_secret("abc", ""));
    }

    #[test]
    fn models_reply_fetches_a_fresh_list_when_the_browser_opens_it() {
        use std::io::{Read, Write};
        let _home = crate::settings::test_home::scratch_home("server-models");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"data":[{"id":"fresh-model","name":"Fresh Model"}]}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        });
        let cfg = json!({
            "provider": "openai-responses",
            "api_base": format!("http://{addr}/v1"),
            "auth": "none",
            "model": "known-model"
        })
        .as_object()
        .cloned()
        .unwrap();
        let reply = models_reply(&cfg).unwrap();
        provider.join().unwrap();
        let models: Vec<&str> = reply["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(models.contains(&"fresh-model"), "{models:?}");
        assert!(models.contains(&"known-model"), "{models:?}");
        assert!(reply["models_error"].is_null(), "{}", reply["models_error"]);
    }

    #[test]
    fn a_head_line_ends_within_its_limit() {
        let mut line = std::io::Cursor::new(
            b"GET / HTTP/1.1
"
            .to_vec(),
        );
        assert_eq!(
            read_head_line(&mut line, 64).unwrap().unwrap(),
            "GET / HTTP/1.1
"
        );
        let mut empty = std::io::Cursor::new(Vec::new());
        assert!(read_head_line(&mut empty, 64).unwrap().is_none());
        // No newline within the limit: refused, not buffered until one arrives.
        let mut endless = std::io::Cursor::new(vec![b'a'; 100]);
        assert!(read_head_line(&mut endless, 64).is_err());
    }

    /// A response is a status line, the headers, a blank line — every line ended with CRLF, which is what
    /// HTTP/1.1 asks for. The 503 and the 431 are written by hand, so nothing else checks their framing.
    fn framing(response: &[u8]) {
        let text = String::from_utf8(response.to_vec()).expect("a response is text");
        assert!(text.starts_with("HTTP/1.1 "), "{text:?}");
        assert!(
            text.ends_with("\r\n\r\n"),
            "the head ends with a blank CRLF line: {text:?}"
        );
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "no bare LF in a response: {text:?}"
        );
        let head = &text[..text.len() - 4];
        for line in head.split("\r\n") {
            assert!(
                !line.is_empty(),
                "no blank line before the end of the head: {text:?}"
            );
        }
        assert!(
            head.contains("Content-Type:"),
            "a body-less answer still says what it is: {text:?}"
        );
    }

    #[test]
    fn the_two_hand_written_answers_are_framed_as_responses() {
        framing(TOO_MANY_CONNECTIONS);
        framing(HEAD_TOO_LARGE);
        assert!(String::from_utf8_lossy(TOO_MANY_CONNECTIONS).contains("Retry-After: 1"));
        assert!(String::from_utf8_lossy(HEAD_TOO_LARGE).starts_with("HTTP/1.1 431 "));
        assert!(String::from_utf8_lossy(TOO_MANY_CONNECTIONS).starts_with("HTTP/1.1 503 "));
    }

    #[test]
    fn a_route_keeps_the_depth_it_is_given() {
        assert_eq!(
            route("/api/sessions/x", 3).unwrap(),
            vec!["api", "sessions", "x"]
        );
        assert!(route("/a/b/c/d", 3).is_none());
        assert!(route("/api/model-icons", 2).is_some());
    }
}

#[cfg(test)]
mod ticket_tests {
    use super::*;

    #[test]
    fn a_ticket_allows_only_its_scope_and_asset_routes() {
        let tickets = Tickets::default();
        let ticket = tickets.issue("/api/sessions/abc/", "");
        for path in [
            "/api/sessions/abc/images/1.png",
            "/api/sessions/abc/queued-images/1.png",
            "/api/sessions/abc/file",
            "/api/sessions/abc/pdf",
            "/api/sessions/abc/events",
        ] {
            assert!(tickets.allows(&ticket, path), "refused: {path}");
        }
        for path in [
            "/api/sessions/abc/context",
            "/api/sessions/abc/export",
            "/api/sessions/abc/download",
            "/api/sessions/other/images/1.png",
            "/api/ticket",
        ] {
            assert!(!tickets.allows(&ticket, path), "allowed: {path}");
        }
    }

    #[test]
    fn a_bootstrap_ticket_is_exact() {
        let tickets = Tickets::default();
        let ticket = tickets.issue("/api/workbench/bootstrap.js", "");
        assert!(tickets.allows(&ticket, "/api/workbench/bootstrap.js"));
        assert!(!tickets.allows(&ticket, "/api/workbench/bootstrap.js?x=1"));
        assert!(!tickets.allows(&ticket, "/api/state"));
    }

    #[test]
    fn a_held_ticket_is_renewed_only_for_its_scope() {
        let tickets = Tickets::default();
        let first = tickets.issue("/api/sessions/abc/", "");
        assert_eq!(tickets.issue("/api/sessions/abc/", &first), first);
        assert_ne!(tickets.issue("/api/sessions/other/", &first), first);
    }

    #[test]
    fn an_expired_ticket_is_refused() {
        let tickets = Tickets::default();
        let ticket = tickets.issue_for(
            "/api/sessions/abc/",
            "",
            std::time::Duration::from_millis(1),
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(!tickets.allows(&ticket, "/api/sessions/abc/events"));
    }

    #[test]
    fn the_page_loads_auth_js_and_not_the_bootstrap_directly() {
        let assets = Assets::load();
        assert!(assets.get("/auth.js").is_some());
        let (_, page) = assets.get("/").expect("the page is embedded");
        let page = String::from_utf8_lossy(page);
        assert!(page.contains("<script src=\"/auth.js\"></script>"));
        assert!(!page.contains("<script src=\"/api/workbench/bootstrap.js\"></script>"));
    }

    #[test]
    fn only_a_session_or_bootstrap_scope_is_valid() {
        assert!(valid_ticket_scope("/api/sessions/a.b-c_1/"));
        assert!(valid_ticket_scope("/api/workbench/bootstrap.js"));
        assert!(!valid_ticket_scope("/api/sessions/a/b/"));
        assert!(!valid_ticket_scope("/api/ticket"));
        assert!(!valid_ticket_scope("/api/sessions//"));
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    fn server() -> (Server, PathBuf) {
        let cwd = std::env::temp_dir().join(format!("handfree-auth-{}", home::random_hex(6)));
        fs::create_dir_all(&cwd).unwrap();
        let hub = Hub::new(&cwd);
        let workbench = Arc::new(Workbench::new(Arc::clone(&hub.shared) as Arc<dyn HubApi>));
        let server = Server {
            hub,
            workbench,
            assets: Arc::new(Assets::load()),
            port: 43123,
        };
        (server, cwd)
    }

    fn request(port: u16, path: &str) -> Request {
        let mut headers = HashMap::new();
        headers.insert("host".into(), format!("127.0.0.1:{port}"));
        Request {
            method: "GET".into(),
            path: path.into(),
            query: HashMap::new(),
            headers,
            body: vec![],
            close: false,
        }
    }

    #[test]
    fn the_api_needs_a_bearer_not_a_cookie() {
        let (server, cwd) = server();
        let token = server.hub.token.clone();
        let mut r = request(server.port, "/api/state");
        assert!(!server.allowed(&r, false), "no credential was accepted");

        r.headers.insert(
            "cookie".into(),
            format!("freehand_token_{}={token}", server.port),
        );
        assert!(!server.allowed(&r, false), "a cookie is not authentication");

        r.headers.remove("cookie");
        r.headers
            .insert("authorization".into(), format!("Bearer {token}"));
        assert!(server.allowed(&r, false));

        r.headers.insert("host".into(), "evil.example".into());
        assert!(!server.allowed(&r, false), "a foreign Host was accepted");

        drop(server);
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn a_ticket_reads_assets_but_not_the_api() {
        let (server, cwd) = server();
        let ticket = server.hub.issue_ticket("/api/sessions/abc/", "");
        let mut r = request(server.port, "/api/sessions/abc/file");
        r.query.insert("ticket".into(), ticket.clone());
        assert!(server.allowed(&r, false));

        r.path = "/api/state".into();
        assert!(!server.allowed(&r, false), "a ticket read the API");

        r.path = "/api/sessions/abc/export".into();
        assert!(!server.allowed(&r, false), "a ticket exported the session");

        drop(server);
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn a_changing_request_must_be_json() {
        let (server, cwd) = server();
        let token = server.hub.token.clone();
        let mut r = request(server.port, "/api/state");
        r.method = "POST".into();
        r.headers
            .insert("authorization".into(), format!("Bearer {token}"));
        assert!(!server.allowed(&r, true));
        r.headers.insert(
            "content-type".into(),
            "application/json; charset=utf-8".into(),
        );
        assert!(server.allowed(&r, true));

        drop(server);
        let _ = fs::remove_dir_all(&cwd);
    }
}

#[cfg(test)]
mod reply_file_session_tests {
    use super::*;

    #[test]
    fn relative_reply_links_prefer_workdir_and_fall_back_to_the_session() {
        let root = std::env::temp_dir().join(format!(
            "handfree-reply-links-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = root.join("work");
        let session = root.join("s1234");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&session).unwrap();
        fs::write(work.join("notes.md"), "work").unwrap();
        fs::write(session.join("notes.md"), "session").unwrap();
        let work_c = work.canonicalize().unwrap();
        let session_c = session.canonicalize().unwrap();
        let roots = [work_c.clone(), session_c.clone()];
        // Exists in both: the working directory wins.
        assert_eq!(
            resolve_linked_in(&work_c, &roots, "notes.md").unwrap(),
            work_c.join("notes.md")
        );
        fs::remove_file(work.join("notes.md")).unwrap();
        // Only in the session directory: the relative reply link falls back there.
        assert_eq!(
            resolve_linked_in(&work_c, &roots, "notes.md").unwrap(),
            session_c.join("notes.md")
        );
        assert!(resolve_linked_in(&work_c, &roots, "../s1234/notes.md").is_ok());
        assert!(resolve_linked_in(&work_c, &roots, "../other/secret.txt").is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
