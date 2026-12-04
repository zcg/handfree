//! Sessions on disk, laid out as FreeHand lays them out so `freehand` and `tokencode` can open each other's:
//! $FREEHAND_HOME/sessions/<id>/ holds prompt.md, config.json, session.json (cwd, created, mode), transcript.json,
//! log/ and .state/; the call trace sits beside it in $FREEHAND_HOME/trace/<id>/.
//! Also the context a session's first message carries: environment, AGENTS.md files, skills and MCP servers.

use crate::config::truthy;
use crate::home::{self, local_time, now, read_json};
use crate::pyjson;
use crate::settings::{self, git_root};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const PROMPT: &str = include_str!("prompt.md");
const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends your turn and is shown to them; their next message continues the session.\n";
const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
pub const UNTRUSTED_HEADLESS: &str =
    "This folder is not trusted, so its AGENTS.md and project skills are left out. To load them, run `freehand` here once and trust the folder.";

/// A session directory: create it, find it, describe it.
pub fn create(cwd: &Path, interactive: bool, overrides: &Map<String, Value>, project: bool) -> Result<PathBuf, String> {
    let sid = format!("{}-{}", local_time(now()).compact(), &home::uuid4_hex()[..6]);
    let d = home::sessions_dir().join(&sid);
    fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let prompt = PROMPT.to_string() + if interactive { INTERACTIVE_NOTE } else { "" };
    fs::write(d.join("prompt.md"), prompt).map_err(|e| e.to_string())?;
    let mut config = settings::new_config(cwd, interactive, overrides)?;
    let trusted = project && settings::trust(cwd) == Some(true);
    config.entry("project_instructions").or_insert(json!(trusted));
    if !project {
        config.insert("workdir".into(), json!(cwd.display().to_string()));
        config.insert("project_instructions".into(), json!(false));
    }
    fs::write(d.join("config.json"), pyjson::indented_ascii(&Value::Object(config)) + "\n").map_err(|e| e.to_string())?;
    let info = json!({
        "id": sid, "cwd": cwd.display().to_string(), "project": if project { json!(cwd.display().to_string()) } else { Value::Null },
        "created": local_time(now()).iso(), "interactive": interactive,
    });
    fs::write(d.join("session.json"), pyjson::indented_ascii(&info) + "\n").map_err(|e| e.to_string())?;
    Ok(d)
}


pub struct SessionInfo {
    pub id: String,
    pub path: PathBuf,
    /// session.json
    pub data: Map<String, Value>,
    /// .state/meta.json (empty when there is none)
    pub meta: Value,
    pub turns: i64,
    pub updated: f64,
    /// When the person last sent a message: what lists are ordered by.
    pub asked: f64,
    pub has_messages: bool,
    pub title: String,
}

impl SessionInfo {
    pub fn cwd(&self) -> Option<&str> {
        self.data.get("cwd").and_then(Value::as_str)
    }

    pub fn interactive(&self) -> bool {
        self.data.get("interactive").is_some_and(truthy)
    }
}

/// Splits like Python's `str.splitlines`, enough to take the first line.
fn first_line(text: &str) -> &str {
    let end = text.find(['\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}']);
    &text[..end.unwrap_or(text.len())]
}

/// A first line too long to be a title, ended at a word with an ellipsis.
pub fn clip_title(line: &str, limit: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= limit {
        return line.to_string();
    }
    let mut cut: Vec<char> = chars[..limit - 1].to_vec();
    if let Some(space) = cut.iter().rposition(|c| *c == ' ') {
        if space > limit / 2 {
            cut.truncate(space);
        }
    }
    let cut: String = cut.into_iter().collect();
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '-']))
}

/// The person's first words in the session, without the context block that precedes them.
fn first_user_text(dir: &Path) -> String {
    let Some(transcript) = read_json(&dir.join("transcript.json")) else { return String::new() };
    for item in transcript["items"].as_array().into_iter().flatten() {
        if item["role"] != "user" {
            continue;
        }
        let text = match &item["content"] {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
            _ => String::new(),
        };
        if text.trim().is_empty() {
            return String::new();
        }
        let after = text.rsplit("</context>").next().unwrap_or("").trim();
        return clip_title(first_line(after), 80);
    }
    String::new()
}

pub fn info(dir: &Path) -> Option<SessionInfo> {
    let data = read_json(&dir.join("session.json"))?.as_object()?.clone();
    let meta_path = dir.join(".state").join("meta.json");
    let meta = read_json(&meta_path).unwrap_or(Value::Null);
    let meta_present = meta.as_object().is_some_and(|m| !m.is_empty());
    let turns = crate::config::int_of(&meta["turn"]);
    let updated = if meta_present { home::mtime(&meta_path) } else { home::mtime(&dir.join("session.json")) }.unwrap_or(0.0);
    let records = read_json(&dir.join("messages.json"));
    let last_time = records.as_ref().and_then(Value::as_array).and_then(|r| r.last()).and_then(|r| match &r["time"] {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    });
    let has_messages = last_time.is_some();
    let asked = last_time.unwrap_or(0.0);
    let title = data.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).map_or_else(|| first_user_text(dir), str::to_string);
    let id = data.get("id").and_then(Value::as_str).map_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().into_owned(), str::to_string);
    Some(SessionInfo {
        id,
        path: dir.to_path_buf(),
        data,
        meta: if meta.is_object() { meta } else { Value::Object(Map::new()) },
        turns,
        updated,
        asked: if asked != 0.0 { asked } else { updated },
        has_messages,
        title,
    })
}

fn session_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(home::sessions_dir()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs
}

fn newest_first(mut found: Vec<SessionInfo>) -> Vec<SessionInfo> {
    found.sort_by(|a, b| b.asked.total_cmp(&a.asked));
    found
}

/// Every session the person has sent a message in, or that has run a model call; the one they wrote to last first.
pub fn all_sessions() -> Vec<SessionInfo> {
    let found = session_dirs().into_iter().filter(|d| d.join("session.json").exists()).filter_map(|d| info(&d)).filter(|s| s.turns != 0 || s.has_messages);
    newest_first(found.collect())
}

/// Sessions started in `cwd`, most recently used first.
pub fn for_cwd(cwd: &Path, interactive_only: bool) -> Vec<SessionInfo> {
    let cwd = cwd.display().to_string();
    let found = session_dirs().into_iter().filter_map(|d| info(&d)).filter(|s| {
        s.cwd() == Some(cwd.as_str()) && (s.turns != 0 || s.has_messages) && (s.interactive() || !interactive_only)
    });
    newest_first(found.collect())
}

/// The one session directory whose name starts with `prefix`.
pub fn find(prefix: &str) -> Option<PathBuf> {
    let mut matches = session_dirs().into_iter().filter(|d| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix)));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

pub fn set_title(d: &Path, title: &str) -> Result<(), String> {
    let path = d.join("session.json");
    let mut data = read_json(&path).ok_or_else(|| format!("{} cannot be read", path.display()))?;
    data["title"] = json!(title);
    fs::write(&path, pyjson::indented_ascii(&data) + "\n").map_err(|e| e.to_string())
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// A new session in `d`'s folder holding its conversation, journal, message records, images and file snapshots,
/// titled "… (branch)". `d` is left as it is (`--resume ID --fork`).
pub fn fork(d: &Path) -> Result<PathBuf, String> {
    let items = read_json(&d.join("transcript.json")).and_then(|t| t["items"].as_array().cloned()).unwrap_or_default();
    let src = info(d);
    let title = src.as_ref().map(|s| s.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Untitled".into());
    let src = src.map(|s| s.data).unwrap_or_default();
    let cwd = src.get("cwd").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let interactive = src.get("interactive").map_or(true, truthy);
    let project = src.get("project").or_else(|| src.get("cwd")).is_some_and(|p| !p.is_null());
    let new = create(&cwd, interactive, &Map::new(), project)?;
    let io = |e: std::io::Error| e.to_string();
    for name in ["config.json", "prompt.md", "snapshots.json"] {
        if d.join(name).exists() {
            fs::copy(d.join(name), new.join(name)).map_err(io)?;
        }
    }
    for name in ["images", "snapshots.git"] {
        if d.join(name).is_dir() {
            copy_tree(&d.join(name), &new.join(name)).map_err(io)?;
        }
    }
    fs::create_dir_all(new.join("log")).map_err(io)?;
    if d.join("log/journal.jsonl").exists() {
        fs::copy(d.join("log/journal.jsonl"), new.join("log/journal.jsonl")).map_err(io)?;
    }
    let meta = read_json(&d.join(".state/meta.json")).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let messages = read_json(&d.join("messages.json")).unwrap_or_else(|| json!([]));
    fs::write(new.join("messages.json"), pyjson::indented(&messages) + "\n").map_err(io)?;
    fs::create_dir_all(new.join(".state")).map_err(io)?;
    let mut meta = meta;
    meta["status"] = json!("idle");
    meta["finish_summary"] = Value::Null;
    fs::write(new.join(".state/meta.json"), pyjson::indented_ascii(&meta) + "\n").map_err(io)?;
    let mut copy = crate::agent::Agent::open(&new).map_err(|e| e.to_string())?;
    copy.log_to_stderr = false;
    copy.start()?;
    copy.items = items;
    copy.save_transcript(true);
    copy.save_meta();
    set_title(&new, &if title.ends_with("(branch)") { title } else { format!("{title} (branch)") })?;
    Ok(new)
}

/// AGENTS.md (or CLAUDE.md) from the repository root down to cwd, outermost first.
pub fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root = git_root(&cwd).unwrap_or_else(|| cwd.clone());
    let mut dirs: Vec<&Path> = std::iter::once(cwd.as_path())
        .chain(cwd.ancestors().skip(1).filter(|p| *p == root || p.starts_with(&root) && *p != root.as_path()))
        .collect();
    dirs.retain(|p| p.starts_with(&root));
    dirs.reverse();
    dirs.iter().filter_map(|d| PROJECT_FILES.iter().map(|name| d.join(name)).find(|f| f.is_file())).collect()
}

fn uname() -> (String, String, String) {
    let mut info: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut info) } != 0 {
        return ("Linux".into(), String::new(), String::new());
    }
    let field = |chars: &[libc::c_char]| unsafe { std::ffi::CStr::from_ptr(chars.as_ptr()) }.to_string_lossy().into_owned();
    (field(&info.sysname), field(&info.release), field(&info.machine))
}

fn macos_version() -> String {
    std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn environment(cwd: &Path) -> String {
    let (system, release, machine) = uname();
    let os_name = if system == "Darwin" { format!("macOS {}", macos_version()) } else { format!("{system} {release}") };
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "sh".into());
    let shell = Path::new(&shell).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(shell);
    let mut lines = vec![
        format!("cwd: {}", cwd.display()),
        format!("os: {os_name} ({machine})"),
        format!("shell: {shell} (commands run in bash -lc)"),
        format!("date: {}", local_time(now()).date()),
    ];
    if let Some(root) = git_root(cwd) {
        lines.push(format!("git repository: {}", root.display()));
    }
    lines.join("\n")
}

fn instruction_block(file: &Path, tag: &str, max_chars: usize) -> String {
    let raw = fs::read(file).unwrap_or_default();
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    if text.chars().count() > max_chars {
        text = text.chars().take(max_chars).collect::<String>() + &format!("\n…[truncated; full file: {}]", file.display());
    }
    format!("<{tag} path=\"{}\">\n{}\n</{tag}>", file.display(), text.trim())
}

/// Environment and instructions, sent once at the start of a session as part of the first message. `project` is
/// false in a folder the person does not trust, whose AGENTS.md and skills are then left out.
pub fn context_block(cwd: &Path, project: bool) -> String {
    let max_chars = 40000;
    let mut parts = vec![format!("<environment>\n{}\n</environment>", environment(cwd))];
    let mine = home::home().join("AGENTS.md");
    if mine.is_file() {
        parts.push(instruction_block(&mine, "user_instructions", max_chars));
    }
    if project {
        for f in project_files(cwd) {
            parts.push(instruction_block(&f, "project_instructions", max_chars));
        }
    }
    parts.extend(crate::skills::block(cwd, project));
    parts.extend(crate::mcp::context_note());
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_end_at_a_word() {
        let line = "word ".repeat(30);
        let t = clip_title(line.trim(), 80);
        assert!(t.ends_with("word…"));
        assert!(t.chars().count() <= 80);
        assert_eq!(clip_title("short", 80), "short");
    }
}
