//! What the person types: slash-command and @file completion, image paths in a message, and `!command`.

use crate::attachments;
use crate::export;
use crate::platform;
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const MAX_FILES: usize = 20000;
const SKIP_DIRS: [&str; 12] = [
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    "build",
    ".tox",
    ".next",
    "target",
];

/// Written by tools, never by a person: left out of @ suggestions even where nothing ignores them (no .gitignore).
pub fn generated(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    for dir in [
        "__pycache__/",
        ".pytest_cache/",
        ".mypy_cache/",
        ".ruff_cache/",
        "node_modules/",
    ] {
        if lower.starts_with(dir) || lower.contains(&format!("/{dir}")) {
            return true;
        }
    }
    lower.ends_with(".pyc") || lower.ends_with(".pyo") || lower.ends_with(".ds_store")
}

/// Whether a path names a picture by its extension.
pub fn looks_like_image(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| is_image_name(&name.to_string_lossy()))
}

fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// The file `raw` names, relative to `cwd` unless absolute; a typed or copied screenshot name with a plain space
/// before AM/PM also finds the file macOS wrote with a narrow no-break space there, and the other way round.
pub fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix('~') {
        platform::user_home().join(rest.trim_start_matches(['/', '\\']))
    } else {
        PathBuf::from(raw)
    };
    let path = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    if path.is_file() {
        return Some(path);
    }
    for (a, b) in [(' ', '\u{202f}'), ('\u{202f}', ' ')] {
        let text = path.display().to_string();
        let Some(at) = text.rfind(a) else { continue };
        let tail = &text[at + a.len_utf8()..];
        // only a space before AM/PM in a screenshot name
        let mut chars = tail.chars();
        let marker = matches!(chars.next(), Some('A') | Some('P'))
            && matches!(chars.next(), Some('M'))
            && chars.next() == Some('.');
        if !marker || !tail[3..].contains('.') {
            continue;
        }
        let other = PathBuf::from(format!("{}{b}{tail}", &text[..at]));
        if other != path && other.is_file() {
            return Some(other);
        }
    }
    None
}

/// Try the literal filename first: backslashes may be part of a POSIX name or a Windows path separator.
fn image_file(raw: &str, cwd: &Path, shell_escaped: bool) -> Option<PathBuf> {
    if let Some(path) = existing(raw, cwd) {
        return Some(path);
    }
    if shell_escaped {
        let mut unescaped = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    unescaped.push(next);
                }
            } else {
                unescaped.push(ch);
            }
        }
        if unescaped != raw {
            return existing(&unescaped, cwd);
        }
    }
    None
}

/// The image names in `text` (dragged into the terminal, quoted, or typed), as (name, whether it was shell-escaped).
/// Unquoted, a path runs to the first space a shell would split it at. No-break spaces are not such a space.
pub fn image_names(text: &str) -> Vec<(String, bool)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (at, ch) = chars[i];
        if ch == '\'' || ch == '"' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].1 != ch {
                j += 1;
            }
            if j < chars.len() {
                let inner = &text[at + 1..chars[j].0];
                if !inner.is_empty() && is_image_name(inner) && !inner.contains('\n') {
                    found.push((inner.to_string(), false));
                    i = j + 1;
                    continue;
                }
            }
        }
        // an unquoted run: anything but whitespace, a quote or a backslash; a no-break space; or an escaped character
        let mut j = i;
        let mut end = at;
        while j < chars.len() {
            let (pos, c) = chars[j];
            if c == '\\' && j + 1 < chars.len() {
                end = chars[j + 1].0 + chars[j + 1].1.len_utf8();
                j += 2;
            } else if c == '\u{00a0}'
                || c == '\u{202f}'
                || (!c.is_whitespace() && c != '\'' && c != '"' && c != '\\')
            {
                end = pos + c.len_utf8();
                j += 1;
            } else {
                break;
            }
        }
        if j > i {
            let run = &text[at..end];
            let next = chars.get(j).map(|(_, c)| *c);
            let stops = next.is_none_or(|c| {
                c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':' | ')' | '!' | '?')
            });
            if is_image_name(run) && !run.contains('\n') && stops {
                found.push((run.to_string(), true));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    found
}

/// The files a paste names, when the paste is nothing but paths: screenshots dragged in, Windows' `Copy as path`,
/// or Windows' `Copy as path` (`"C:.jpg" "C:.jpg"` on one line). Empty when any
/// part of the text is not one of these files, so prose that mentions a picture is left as prose.
pub fn pasted_paths(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let chars: Vec<char> = text.chars().collect();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let quote = matches!(chars[i], '\'' | '"');
        let mut token = String::new();
        if quote {
            let end = chars[i];
            i += 1;
            while i < chars.len() && chars[i] != end {
                token.push(chars[i]);
                i += 1;
            }
            if i >= chars.len() {
                return Vec::new(); // an unclosed quote: not a bare list of paths
            }
            i += 1;
        } else {
            while i < chars.len() && !chars[i].is_whitespace() {
                if chars[i] == '\'' && i + 1 < chars.len() {
                    token.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if matches!(chars[i], '\'' | '"') {
                    return Vec::new(); // a quote inside a word is a sentence, not a path
                }
                token.push(chars[i]);
                i += 1;
            }
        }
        if token.is_empty() {
            return Vec::new();
        }
        match existing(&token, cwd) {
            Some(path) if !paths.contains(&path) => paths.push(path),
            Some(_) => {}
            None => return Vec::new(), // named but not here: the text is what the person wanted
        }
    }
    paths
}
/// A path as text: quoted when it has a space, so it stays one path.
pub fn quote_path(path: &str) -> String {
    let needs = path.chars().any(char::is_whitespace) && !path.starts_with('"');
    if needs {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

/// Image files named in a message. Returns the prepared bytes, as (path, bytes to send), and a note for each
/// named image that could not be attached. The bytes are prepared here so that sending never reopens the
/// unoptimized file, and a picture pasted and a picture named end up the same size.
pub fn find_images(
    text: &str,
    cwd: &Path,
    limit: usize,
    remaining: usize,
) -> (Vec<(PathBuf, Vec<u8>)>, Vec<String>) {
    let mut images = Vec::new();
    let mut problems = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for (raw, shell_escaped) in image_names(text) {
        let Some(path) = image_file(&raw, cwd, shell_escaped) else {
            continue;
        };
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        if images.len() >= remaining {
            problems.push(format!(
                "Only {} images can be attached per message.",
                attachments::IMAGES_MAX
            ));
            break;
        }
        match attachments::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|data| attachments::prepare(data, limit))
        {
            Ok(data) => images.push((path, data)),
            Err(why) => problems.push(format!("{} was not attached ({why})", path.display())),
        }
    }
    (images, problems)
}

/// An image as the part a user message carries, or `None` when it is not a png, jpeg, gif or webp.
pub fn image_part(data: &[u8]) -> Option<Value> {
    let mime = export::image_mime(data);
    if mime.is_empty() {
        return None;
    }
    Some(json!({
        "type": "input_image",
        "image_url": format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)),
        "detail": "auto",
    }))
}

/// The project's files for @ completion: `git ls-files` (tracked and untracked, not ignored) in a repository,
/// otherwise a walk that skips hidden and dependency directories. Refreshed at most every 15 seconds.
pub struct FileIndex {
    pub root: PathBuf,
    pub files: Vec<String>,
    pub dirs: Vec<String>,
    /// The same entries lowercased once per refresh, so a keystroke does not lowercase twenty thousand paths.
    lower: Vec<String>,
    dirs_lower: Vec<String>,
    loaded: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: &Path) -> FileIndex {
        FileIndex {
            root: root.to_path_buf(),
            files: Vec::new(),
            dirs: Vec::new(),
            lower: Vec::new(),
            dirs_lower: Vec::new(),
            loaded: None,
        }
    }

    /// Refreshes the index when it is stale; the files are then borrowed, never copied for a keystroke.
    fn refresh(&mut self) {
        if self
            .loaded
            .is_none_or(|at| at.elapsed() > Duration::from_secs(15))
        {
            self.files = self.scan();
            self.lower = self.files.iter().map(|f| f.to_lowercase()).collect();
            // the folders the files are in, as "src/" ("look at @src/" is asked as often as about one file)
            let mut set: HashSet<String> = HashSet::new();
            for file in &self.files {
                let parts: Vec<&str> = file.split('/').collect();
                for i in 1..parts.len() {
                    set.insert(format!("{}/", parts[..i].join("/")));
                }
            }
            let mut dirs: Vec<String> = set.into_iter().collect();
            dirs.sort();
            self.dirs_lower = dirs
                .iter()
                .map(|d| d.trim_end_matches('/').to_lowercase())
                .collect();
            self.dirs = dirs;
            self.loaded = Some(Instant::now());
        }
    }

    fn scan(&self) -> Vec<String> {
        // NUL delimiters preserve names that Git otherwise quotes, including tabs, quotes and backslashes.
        if let Ok(out) = Command::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "-co",
                "--exclude-standard",
            ])
            .current_dir(&self.root)
            .stderr(Stdio::null())
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut files: Vec<String> = text
                .split('\0')
                .filter(|f| !f.is_empty() && !generated(f))
                .map(str::to_string)
                .collect();
            files.truncate(MAX_FILES);
            return files;
        }
        let mut found: Vec<String> = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                        stack.push(path);
                    }
                    continue;
                }
                let rel = path
                    .strip_prefix(&self.root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace(char::from(92), "/");
                if !generated(&rel) {
                    found.push(rel);
                }
                if found.len() >= MAX_FILES {
                    found.sort();
                    found.truncate(MAX_FILES);
                    return found;
                }
            }
        }
        found.sort();
        found
    }

    /// The files and folders that match `query`, best first: a prefix of the path, a prefix of the name, a part of
    /// the name, a part of the path, then the letters in order (a loose fuzzy match).
    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        self.refresh();
        let q = query.to_lowercase();
        let rank = |p: &str| -> Option<u8> {
            let base = p.rsplit('/').next().unwrap_or(p);
            if p.starts_with(&q) {
                return Some(0);
            }
            if base.starts_with(&q) {
                return Some(1);
            }
            if base.contains(&q) {
                return Some(2);
            }
            if p.contains(&q) {
                return Some(3);
            }
            let mut it = p.chars();
            if q.chars().all(|ch| it.any(|c| c == ch)) {
                Some(4)
            } else {
                None
            }
        };
        let files = self.files.len();
        let mut scored: Vec<(u8, usize, usize)> = Vec::new();
        for (i, lower) in self.lower.iter().enumerate() {
            if let Some(r) = rank(lower) {
                scored.push((r, self.files[i].chars().count(), i));
            }
        }
        for (i, lower) in self.dirs_lower.iter().enumerate() {
            if let Some(r) = rank(lower) {
                scored.push((r, self.dirs[i].chars().count(), files + i));
            }
        }
        scored.sort();
        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, i)| {
                if i < files {
                    self.files[i].clone()
                } else {
                    self.dirs[i - files].clone()
                }
            })
            .collect()
    }
}

/// What was sent, from every folder, in one file (prompt_toolkit's FileHistory format, each entry's comment line
/// naming the folder it was sent from): ↑ and Ctrl-R go through this folder's messages first, newest first, then
/// the rest.
pub struct ProjectHistory {
    pub path: PathBuf,
    pub cwd: String,
}

impl ProjectHistory {
    pub fn new(path: &Path, cwd: &Path) -> ProjectHistory {
        ProjectHistory {
            path: path.to_path_buf(),
            cwd: cwd.display().to_string(),
        }
    }

    /// Newest first: this folder's entries, then the others'.
    pub fn strings(&self) -> Vec<String> {
        let (mut here, mut elsewhere) = (Vec::new(), Vec::new());
        let mut lines: Vec<String> = Vec::new();
        let mut where_ = String::new();
        let add = |lines: &mut Vec<String>,
                   where_: &str,
                   here: &mut Vec<String>,
                   elsewhere: &mut Vec<String>| {
            if !lines.is_empty() {
                let joined = lines.concat();
                let text = joined.strip_suffix('\n').unwrap_or(&joined).to_string();
                if where_ == self.cwd {
                    here.push(text);
                } else {
                    elsewhere.push(text);
                }
            }
        };
        if let Ok(raw) = std::fs::read(&self.path) {
            for line in String::from_utf8_lossy(&raw).split_inclusive('\n') {
                if let Some(rest) = line.strip_prefix('+') {
                    lines.push(rest.to_string());
                    continue;
                }
                add(&mut lines, &where_, &mut here, &mut elsewhere);
                lines.clear();
                if let Some(comment) = line.strip_prefix("# ") {
                    where_ = comment
                        .split_once(" · ")
                        .map_or(String::new(), |(_, after)| after.trim().to_string());
                }
            }
        }
        add(&mut lines, &where_, &mut here, &mut elsewhere);
        here.reverse();
        elsewhere.reverse();
        here.extend(elsewhere);
        here
    }

    pub fn append(&self, text: &str) {
        use std::io::Write;
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        else {
            return;
        };
        let stamp = platform::local_time(crate::home::now());
        let _ = write!(
            file,
            "\n# {} {}:{:02}:{:02} · {}\n",
            stamp.date(),
            stamp.hour,
            stamp.minute,
            stamp.second,
            self.cwd
        );
        for line in text.split('\n') {
            let _ = writeln!(file, "+{line}");
        }
    }
}

/// The end of what a running command has written, as text, for its live tail: a line a progress bar redraws
/// with carriage returns as it now stands.
pub fn shown_so_far(chunks: &[Vec<u8>], limit: usize) -> String {
    let tail = chunks
        .iter()
        .rev()
        .take(200)
        .rev()
        .flatten()
        .copied()
        .collect::<Vec<u8>>();
    let start = tail.len().saturating_sub(limit);
    let text = String::from_utf8_lossy(&tail[start..]).replace("\r\n", "\n");
    text.split('\n')
        .map(|line| {
            line.rsplit('\r')
                .next()
                .unwrap_or(line)
                .trim_end_matches('\r')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run the person's own `!command` in their shell environment. Returns (exit code, output, middle-truncated).
/// `started` is given the process, so that it can be stopped (the page's Esc); `output` gets the output as it comes,
/// for the screen to show it live.
pub fn run_shell(
    command: &str,
    cwd: &Path,
    configured: Option<&str>,
    max_chars: usize,
    started: Option<&mut dyn FnMut(&std::process::Child)>,
    output: Option<&mut Vec<Vec<u8>>>,
) -> Result<(i32, String), String> {
    use std::io::Read;
    let command_text = command.to_string();
    let shell = platform::shell(configured)?;
    let mut command = Command::new(&shell.program);
    command
        .args(&shell.args)
        .arg(command_text)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    platform::detach_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", shell.program.display()))?;
    if let Some(started) = started {
        started(&child);
    }
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut both = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut both);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut both);
    }
    let status = child
        .wait()
        .map_err(|e| format!("{} did not finish: {e}", shell.program.display()))?;
    for chunk in both.chunks(65536) {
        chunks.push(chunk.to_vec());
    }
    if let Some(output) = output {
        output.extend(chunks.iter().cloned());
    }
    let text = String::from_utf8_lossy(&both).into_owned();
    Ok((
        status.code().unwrap_or(-1),
        crate::agent::transcript::truncate_middle(&text, max_chars, None),
    ))
}

#[cfg(test)]
mod file_index_tests {
    use super::*;

    #[test]
    fn matches_prefers_prefixes_without_copying_the_index() {
        let dir = std::env::temp_dir().join(format!("handfree-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        std::fs::write(dir.join("README.md"), "").unwrap();
        let mut index = FileIndex::new(&dir);
        assert_eq!(index.matches("src/ma", 10)[0], "src/main.rs");
        assert_eq!(index.matches("main", 10)[0], "src/main.rs");
        assert!(index.matches("src/", 10).iter().any(|p| p == "src/main.rs"));
        assert!(index.matches("readme", 10).iter().any(|p| p == "README.md"));
        assert!(index.matches("zzz", 10).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
