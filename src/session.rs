//! Sessions on disk, laid out as FreeHand lays them out so `freehand` and `handfree` can open each other's:
//! $FREEHAND_HOME/sessions/<id>/ holds prompt.md, config.json, session.json (cwd, created, mode), transcript.json,
//! log/ and .state/; the call trace sits beside it in $FREEHAND_HOME/trace/<id>/.
//! Also the context a session's first message carries: environment, AGENTS.md files, skills and MCP servers.

use crate::config::truthy;
use crate::home::{self, local_time, now, read_json};
use crate::platform;
use crate::pyjson;
use crate::settings::{self, git_root};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

pub const PROMPT: &str = include_str!("prompt.md");
const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends your turn and is shown to them; their next message continues the session.\n";
const INSTRUCTION_FALLBACKS: [&str; 1] = ["CLAUDE.md"];
pub const UNTRUSTED_HEADLESS: &str = "This folder is not trusted, so its AGENTS.md and project skills are left out. To load them, run `freehand` here once and trust the folder.";

/// A session directory: create it, find it, describe it.
pub fn create(
    cwd: &Path,
    interactive: bool,
    overrides: &Map<String, Value>,
    project: bool,
) -> Result<PathBuf, String> {
    let sid = format!(
        "{}-{}",
        local_time(now()).compact(),
        &home::uuid4_hex()[..6]
    );
    let d = home::sessions_dir().join(&sid);
    fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let prompt = PROMPT.to_string() + if interactive { INTERACTIVE_NOTE } else { "" };
    fs::write(d.join("prompt.md"), prompt).map_err(|e| e.to_string())?;
    let mut config = settings::new_config(cwd, interactive, overrides)?;
    let trusted = project && settings::trust(cwd) == Some(true);
    config
        .entry("project_instructions")
        .or_insert(json!(trusted));
    if !project {
        config.insert("workdir".into(), json!(cwd.display().to_string()));
        config.insert("project_instructions".into(), json!(false));
    }
    fs::write(
        d.join("config.json"),
        pyjson::indented_ascii(&Value::Object(config)) + "\n",
    )
    .map_err(|e| e.to_string())?;
    let info = json!({
        "id": sid, "cwd": cwd.display().to_string(), "project": if project { json!(cwd.display().to_string()) } else { Value::Null },
        "created": local_time(now()).iso(), "interactive": interactive,
    });
    fs::write(d.join("session.json"), pyjson::indented_ascii(&info) + "\n")
        .map_err(|e| e.to_string())?;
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
    let end = text.find([
        '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ]);
    &text[..end.unwrap_or(text.len())]
}

/// A first line too long to be a title, ended at a word with an ellipsis.
pub fn clip_title(line: &str, limit: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= limit {
        return line.to_string();
    }
    let mut cut: Vec<char> = chars[..limit - 1].to_vec();
    if let Some(space) = cut.iter().rposition(|c| *c == ' ')
        && space > limit / 2
    {
        cut.truncate(space);
    }
    let cut: String = cut.into_iter().collect();
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '-']))
}

/// The person's first words in the session, without the context block that precedes them. Only the start of
/// `transcript.json` is read: a long session's transcript can be tens of megabytes, and a list of sessions needs
/// the first user message of each, not the whole conversation.
fn first_user_text(dir: &Path) -> String {
    use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
    use std::fmt;

    /// The text of a message's `content`: a bare string, or an array of parts carrying `text`.
    struct Content;
    impl<'de> DeserializeSeed<'de> for Content {
        type Value = String;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<String, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Content {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("message content")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<String, E> {
            Ok(v)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<String, A::Error> {
            let mut out = String::new();
            while let Some(part) = seq.next_element::<Value>()? {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
            Ok(out)
        }
        fn visit_unit<E: de::Error>(self) -> Result<String, E> {
            Ok(String::new())
        }
        fn visit_none<E: de::Error>(self) -> Result<String, E> {
            Ok(String::new())
        }
    }

    struct Item<'a>(&'a mut Option<String>);
    impl<'de> DeserializeSeed<'de> for Item<'_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Item<'_> {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a transcript item")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut role = String::new();
            let mut text = String::new();
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "role" => role = map.next_value::<Option<String>>()?.unwrap_or_default(),
                    "content" => text = map.next_value_seed(Content)?,
                    _ => {
                        map.next_value::<de::IgnoredAny>()?;
                    }
                }
            }
            if role == "user" {
                let title = if text.trim().is_empty() {
                    String::new()
                } else {
                    let after = text.rsplit("</context>").next().unwrap_or("").trim();
                    clip_title(first_line(after), 80)
                };
                *self.0 = Some(title);
            }
            Ok(())
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_none<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(())
        }
    }

    /// The `items` array: stops as soon as the first user message has been read, without parsing the rest.
    struct Items<'a>(&'a mut Option<String>);
    impl<'de> DeserializeSeed<'de> for Items<'_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Items<'_> {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("transcript items")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            let found = self.0;
            while found.is_none() {
                if seq.next_element_seed(Item(found))?.is_none() {
                    break;
                }
            }
            Ok(())
        }
        fn visit_none<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
    }

    struct Top<'a>(&'a mut Option<String>);
    impl<'de> DeserializeSeed<'de> for Top<'_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Top<'_> {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a transcript")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            let found = self.0;
            while found.is_none() {
                if seq.next_element_seed(Item(found))?.is_none() {
                    break;
                }
            }
            Ok(())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let found = self.0;
            while let Some(key) = map.next_key::<String>()? {
                if key == "items" {
                    map.next_value_seed(Items(found))?;
                    break;
                }
                map.next_value::<de::IgnoredAny>()?;
            }
            Ok(())
        }
        fn visit_none<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
    }

    let Ok(file) = fs::File::open(dir.join("transcript.json")) else {
        return String::new();
    };
    let mut found: Option<String> = None;
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    // Once the first user message is found the rest of the file is left unread, so the deserializer may stop
    // with a syntax error; that is expected and the title found so far stands.
    let _ = Top(&mut found).deserialize(&mut de);
    found.unwrap_or_default()
}

pub fn info(dir: &Path) -> Option<SessionInfo> {
    let data = read_json(&dir.join("session.json"))?.as_object()?.clone();
    let meta_path = dir.join(".state").join("meta.json");
    let meta = read_json(&meta_path).unwrap_or(Value::Null);
    let meta_present = meta.as_object().is_some_and(|m| !m.is_empty());
    let turns = crate::config::int_of(&meta["turn"]);
    let updated = if meta_present {
        home::mtime(&meta_path)
    } else {
        home::mtime(&dir.join("session.json"))
    }
    .unwrap_or(0.0);
    let records = read_json(&dir.join("messages.json"));
    let last_time = records
        .as_ref()
        .and_then(Value::as_array)
        .and_then(|r| r.last())
        .and_then(|r| match &r["time"] {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        });
    let has_messages = last_time.is_some();
    let asked = last_time.unwrap_or(0.0);
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map_or_else(|| first_user_text(dir), str::to_string);
    let id = data.get("id").and_then(Value::as_str).map_or_else(
        || {
            dir.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        },
        str::to_string,
    );
    Some(SessionInfo {
        id,
        path: dir.to_path_buf(),
        data,
        meta: if meta.is_object() {
            meta
        } else {
            Value::Object(Map::new())
        },
        turns,
        updated,
        asked: if asked != 0.0 { asked } else { updated },
        has_messages,
        title,
    })
}

fn session_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(home::sessions_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn newest_first(mut found: Vec<SessionInfo>) -> Vec<SessionInfo> {
    found.sort_by(|a, b| b.asked.total_cmp(&a.asked));
    found
}

/// Every session the person has sent a message in, or that has run a model call; the one they wrote to last first.
pub fn all_sessions() -> Vec<SessionInfo> {
    let found = session_dirs()
        .into_iter()
        .filter(|d| d.join("session.json").exists())
        .filter_map(|d| info(&d))
        .filter(|s| s.turns != 0 || s.has_messages);
    newest_first(found.collect())
}

/// Sessions started in `cwd`, most recently used first. The folder a session was started in is read from its
/// small `session.json` first, so a session in another folder never has its transcript or metadata opened at all.
pub fn for_cwd(cwd: &Path, interactive_only: bool) -> Vec<SessionInfo> {
    let here = path_key(cwd);
    let mut found: Vec<SessionInfo> = Vec::new();
    for d in session_dirs() {
        let Some(data) = read_json(&d.join("session.json")) else {
            continue;
        };
        let Some(recorded) = data.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        if path_key(Path::new(recorded)) != here {
            continue;
        }
        if interactive_only && !data.get("interactive").is_some_and(truthy) {
            continue;
        }
        if let Some(s) = info(&d)
            && (s.turns != 0 || s.has_messages)
        {
            found.push(s);
        }
    }
    newest_first(found)
}

/// How many sessions are in other folders than `cwd`, read from the small `session.json` files only: what the
/// resume list's hint says, without opening any other folder's transcript or metadata.
pub fn count_elsewhere(cwd: &Path) -> usize {
    let here = path_key(cwd);
    let mut count = 0usize;
    for d in session_dirs() {
        let Some(data) = read_json(&d.join("session.json")) else {
            continue;
        };
        let Some(recorded) = data.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        if path_key(Path::new(recorded)) == here {
            continue;
        }
        let turns = read_json(&d.join(".state").join("meta.json"))
            .map(|m| crate::config::int_of(&m["turn"]))
            .unwrap_or(0);
        let messages = read_json(&d.join("messages.json"))
            .and_then(|r| r.as_array().and_then(|a| a.last().cloned()))
            .and_then(|last| last.get("time").cloned())
            .is_some();
        if turns != 0 || messages {
            count += 1;
        }
    }
    count
}

/// A path as a comparable key: resolved when it exists (a short 8.3 name or a link becomes its target), folded
/// to one spelling of the separators and, on Windows, one case.
fn path_key(path: &Path) -> String {
    // Canonicalize when both sides exist (this also resolves a short 8.3 name), else compare the spellings.
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    // A Unix path may itself contain a backslash, so only Windows folds the separator onto `/`.
    let text = if cfg!(windows) {
        path.to_string_lossy().replace('\\', "/")
    } else {
        path.to_string_lossy().into_owned()
    };
    let text = text.strip_prefix("//?/").unwrap_or(&text).to_string();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// Whether two paths name the same directory, whatever the spelling: a session records its `cwd` as the tool that
/// created it wrote it (the Python tool and a shell write forward slashes, a Windows process has backslashes, and a
/// drive letter may differ in case), so the two are compared as paths rather than as strings.
pub fn same_path(recorded: &Path, here: &Path) -> bool {
    path_key(recorded) == path_key(here)
}

/// The one session directory whose name starts with `prefix`.
pub fn find(prefix: &str) -> Option<PathBuf> {
    let mut matches = session_dirs().into_iter().filter(|d| {
        d.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(prefix))
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

pub fn set_title(d: &Path, title: &str) -> Result<(), String> {
    let path = d.join("session.json");
    let mut data = read_json(&path).ok_or_else(|| format!("{} cannot be read", path.display()))?;
    data["title"] = json!(title);
    fs::write(&path, pyjson::indented_ascii(&data) + "\n").map_err(|e| e.to_string())
}

/// Sets or clears a boolean flag on a session (`pinned`, `archived`). Archiving also drops the pin, as the
/// browser workbench does: an archived session is out of every list, pins included.
#[cfg(feature = "gui")]
pub fn set_flag(d: &Path, name: &str, on: bool) -> Result<(), String> {
    let path = d.join("session.json");
    let mut data = read_json(&path)
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| format!("{} cannot be read", path.display()))?;
    if on {
        data.insert(name.to_string(), json!(true));
    } else {
        data.shift_remove(name);
    }
    if name == "archived" && on {
        data.shift_remove("pinned");
    }
    crate::home::atomic_write_json(&path, &Value::Object(data)).map_err(|e| e.to_string())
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

/// `src`'s journal into `new`, whole lines only and written in one step: another process may be appending to it,
/// and a trailing line caught mid-write would otherwise join the next record written here onto itself.
pub fn copy_journal(src: &Path, new: &Path) {
    let Ok(data) = fs::read(src.join("log/journal.jsonl")) else {
        return;
    };
    let end = data
        .iter()
        .rposition(|b| *b == b'\n')
        .map(|at| at + 1)
        .unwrap_or(0);
    if end == 0 {
        return;
    }
    let target = new.join("log/journal.jsonl");
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = target.with_file_name(format!(
        ".{}.{}.{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("journal.jsonl"),
        std::process::id(),
        &crate::home::uuid4_hex()[..6]
    ));
    if fs::write(&tmp, &data[..end]).is_ok() {
        let _ = fs::rename(&tmp, &target);
    }
}

/// A new session in `d`'s folder holding its conversation, journal, message records, images and file snapshots,
/// titled "… (branch)". `d` is left as it is (`--resume ID --fork`).
pub fn fork(d: &Path) -> Result<PathBuf, String> {
    let items = read_json(&d.join("transcript.json"))
        .and_then(|t| t["items"].as_array().cloned())
        .unwrap_or_default();
    let src = info(d);
    let title = src
        .as_ref()
        .map(|s| s.title.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "Untitled".into());
    let src = src.map(|s| s.data).unwrap_or_default();
    let cwd = src
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let interactive = src.get("interactive").is_none_or(truthy);
    let project = src
        .get("project")
        .or_else(|| src.get("cwd"))
        .is_some_and(|p| !p.is_null());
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
    copy_journal(d, &new);
    let meta = read_json(&d.join(".state/meta.json"))
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let messages = read_json(&d.join("messages.json")).unwrap_or_else(|| json!([]));
    fs::write(
        new.join("messages.json"),
        pyjson::indented(&messages) + "\n",
    )
    .map_err(io)?;
    fs::create_dir_all(new.join(".state")).map_err(io)?;
    let mut meta = meta;
    meta["status"] = json!("idle");
    meta["finish_summary"] = Value::Null;
    fs::write(
        new.join(".state/meta.json"),
        pyjson::indented_ascii(&meta) + "\n",
    )
    .map_err(io)?;
    let mut copy = crate::agent::Agent::open(&new).map_err(|e| e.to_string())?;
    copy.log_to_stderr = false;
    copy.start()?;
    copy.items = items;
    copy.save_transcript(true);
    copy.save_meta();
    set_title(
        &new,
        &if title.ends_with("(branch)") {
            title
        } else {
            format!("{title} (branch)")
        },
    )?;
    Ok(new)
}

/// The instruction file names tried in each directory: AGENTS.md first, then `instruction_fallbacks` (default
/// CLAUDE.md; an empty list turns the fallback off). Only plain, visible file names are accepted.
pub fn instruction_names() -> Vec<String> {
    let settings = settings::load_settings();
    let fallbacks: Vec<Value> = match settings.get("instruction_fallbacks") {
        Some(Value::Array(items)) => items.clone(),
        _ => INSTRUCTION_FALLBACKS.iter().map(|n| json!(n)).collect(),
    };
    let mut names = vec!["AGENTS.md".to_string()];
    for value in fallbacks {
        let Some(name) = value.as_str() else {
            continue;
        };
        if name.is_empty()
            || name.starts_with('.')
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
            || names.iter().any(|n| n == name)
        {
            continue;
        }
        names.push(name.to_string());
    }
    names
}

/// AGENTS.md (or a configured fallback) from the repository root down to cwd, outermost first.
pub fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root = git_root(&cwd).unwrap_or_else(|| cwd.clone());
    let mut dirs: Vec<&Path> = std::iter::once(cwd.as_path())
        .chain(
            cwd.ancestors()
                .skip(1)
                .filter(|p| *p == root || p.starts_with(&root) && *p != root.as_path()),
        )
        .collect();
    dirs.retain(|p| p.starts_with(&root));
    dirs.reverse();
    let names = instruction_names();
    dirs.iter()
        .filter_map(|d| names.iter().map(|name| d.join(name)).find(|f| f.is_file()))
        .collect()
}

fn uname() -> (String, String, String) {
    platform::os_info()
}

fn macos_version() -> String {
    platform::macos_version()
}

pub fn environment(cwd: &Path, configured_shell: Option<&str>) -> String {
    let (system, release, machine) = uname();
    let os_name = if system == "Darwin" {
        format!("macOS {}", macos_version())
    } else {
        format!("{system} {release}")
    };
    // The shell a command actually runs in, which on Windows is PowerShell and not the one $SHELL names, and
    // which the person may have set to Git Bash or cmd.
    let shell = platform::shell_label(configured_shell);
    let mut lines = vec![
        format!("cwd: {}", cwd.display()),
        format!("os: {os_name} ({machine})"),
        // Naming the shell rather than repeating the invocation keeps FreeHand's line (`shell: bash (commands run
        // in bash -lc)`) for every POSIX shell: `shell_label` is the invocation, not a name.
        format!(
            "shell: {} (commands run in {shell})",
            platform::shell_name(configured_shell)
        ),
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
        text = text.chars().take(max_chars).collect::<String>()
            + &format!("\n…[truncated; full file: {}]", file.display());
    }
    format!(
        "<{tag} path=\"{}\">\n{}\n</{tag}>",
        file.display(),
        text.trim()
    )
}

/// Environment and instructions, sent once at the start of a session as part of the first message. `project` is
/// false in a folder the person does not trust, whose AGENTS.md and skills are then left out.
pub fn context_block(cwd: &Path, project: bool, configured_shell: Option<&str>) -> String {
    let max_chars = 40000;
    let mut parts = vec![format!(
        "<environment>\n{}\n</environment>",
        environment(cwd, configured_shell)
    )];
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

// ---- trash (the web's soft delete) ----------------------------------------------------------------------------- //

/// The marker a trashed session carries: `gc` measures a session's time in the trash from it.
pub const TRASHED_AT: &str = ".trashed-at";

/// The transient marker written while a session is being moved to trash. `session_lock` refuses turns while it is
/// present; it is removed once the move finishes (unlike `TRASHED_AT`, which stays in the trash for `gc`).
pub const TRASHING: &str = ".trashing";

/// A shared hold on a session's checkpoint lock: background checkpoint work keeps deletion from moving the folder
/// out from under it. Several checkpoints may hold it at once; deletion takes it exclusively.
pub fn checkpointing(d: &Path) -> Result<crate::home::FileLock, String> {
    fs::create_dir_all(d.join(".state"))
        .map_err(|e| format!("cannot create {}/.state: {e}", d.display()))?;
    let path = d.join(".state").join("checkpoint.lock");
    match crate::home::FileLock::acquire_shared(&path, false) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => {
            Err("A file checkpoint or deletion is in progress. Try again shortly.".to_string())
        }
        Err(e) => Err(format!("cannot lock {}: {e}", path.display())),
    }
}

/// The exclusive checkpoint lock deletion takes; fails while a background checkpoint still holds it.
pub fn lock_checkpoint(d: &Path) -> Result<crate::home::FileLock, String> {
    fs::create_dir_all(d.join(".state"))
        .map_err(|e| format!("cannot create {}/.state: {e}", d.display()))?;
    let path = d.join(".state").join("checkpoint.lock");
    match crate::home::FileLock::acquire(&path, false) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => {
            Err("A file checkpoint or deletion is in progress. Try again shortly.".to_string())
        }
        Err(e) => Err(format!("cannot lock {}: {e}", path.display())),
    }
}

/// Take a session out of every list by moving it to trash/ under FreeHand's home (as the web's delete does): not
/// deleted, so a mistake can be undone by moving it back. Refused while a turn runs in it elsewhere.
pub fn trash(d: &Path) -> Result<PathBuf, String> {
    // Taken even when no turn has made the lock file yet (a branch that never ran), and held until the folder has
    // moved: a turn starting meanwhile in another process is refused instead of writing into it.
    fs::create_dir_all(d.join(".state"))
        .map_err(|e| format!("cannot create {}/.state: {e}", d.display()))?;
    let lock_path = d.join(".state").join("session.lock");
    let lock = home::FileLock::acquire(&lock_path, false)
        .map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;
    let Some(_lock) = lock else {
        return Err(
            "the model is working in that session in another Freehand; stop it there first"
                .to_string(),
        );
    };
    let _checkpoint = lock_checkpoint(d)?;
    let name = d
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut target = home::home().join("trash").join(&name);
    fs::create_dir_all(target.parent().unwrap_or(Path::new(".")))
        .map_err(|e| format!("cannot create {}: {e}", target.display()))?;
    if target.exists() {
        target = target.with_file_name(format!("{name}-{}", now() as i64));
    }
    // Write the timestamp (which stays with the trashed session for gc's retention check) before the session
    // becomes visible to gc, and the transient guard that stops a turn starting in the rename gap.
    fs::write(d.join(TRASHED_AT), b"")
        .map_err(|e| format!("cannot write {}/{}: {e}", d.display(), TRASHED_AT))?;
    if let Err(e) = fs::write(d.join(TRASHING), b"") {
        let _ = fs::remove_file(d.join(TRASHED_AT));
        return Err(format!("cannot write {}/{}: {e}", d.display(), TRASHING));
    }
    // The lock is held by an open file inside the folder. Try the move while it is held first: a turn cannot
    // start between the check and the rename then. If the platform refuses that move, release the lock and retry;
    // the `.trashing` marker still tells a late opener that the session is leaving.
    let mut moved = fs::rename(d, &target);
    if moved.is_err() {
        drop(_checkpoint);
        drop(_lock);
        moved = fs::rename(d, &target);
    }
    if let Err(e) = moved {
        // The session stayed where it was: clear both markers so it stays usable.
        let _ = fs::remove_file(d.join(TRASHING));
        let _ = fs::remove_file(d.join(TRASHED_AT));
        return Err(format!(
            "cannot move {} to {}: {e}",
            d.display(),
            target.display()
        ));
    }
    // The move guard only covers the rename window; the timestamp stays in the trash for gc (FreeHand #797/#676).
    let _ = fs::remove_file(target.join(TRASHING));
    Ok(target)
}

// ---- naming a session after its first exchange ------------------------------------------------------------------ //

pub const TITLE_PROMPT: &str = "You name conversations. Given the start of one, reply with a title for it and nothing else: at most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool.";

/// Whether sessions are named automatically (`session_titles` in config.json; "off" turns it off).
pub fn auto_titles() -> bool {
    settings::load_settings()
        .get("session_titles")
        .and_then(Value::as_str)
        != Some("off")
}

/// What the model answered with, as a title: its first non-empty line without the wrapping, the label and the
/// full stop models like to add. Empty when there is nothing to keep.
pub fn clean_title(reply: &str) -> String {
    let line = reply
        .trim()
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let mut line = line.to_string();
    for _ in 0..2 {
        // **Title: "x"**: the wrapping, the label, the wrapping again
        line = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_matches(|c| {
                matches!(
                    c,
                    '*' | '_'
                        | '`'
                        | '"'
                        | '\''
                        | '\u{201c}'
                        | '\u{201d}'
                        | '\u{2018}'
                        | '\u{2019}'
                        | '\u{300c}'
                        | '\u{300d}'
                        | '\u{300e}'
                        | '\u{300f}'
                )
            })
            .trim()
            .to_string();
        if let Some(rest) = strip_title_label(&line) {
            line = rest.to_string();
        }
    }
    line.trim_end_matches(['.', '\u{3002}', '!', '\u{ff01}'])
        .trim()
        .chars()
        .take(80)
        .collect()
}

/// `^(title|标题)\s*[:：]\s*`, case-insensitively.
fn strip_title_label(line: &str) -> Option<&str> {
    for label in ["title", "\u{6807}\u{9898}"] {
        // `label.len()` is bytes and `标题` is six of them, so splitting there cut a Chinese title in the middle
        // of a character: a title like `**你好` or ` 你好` panicked and took the whole TUI down with it. A prefix
        // that is not a character boundary is simply not the label.
        if line.len() >= label.len() && line.is_char_boundary(label.len()) {
            let (head, rest) = line.split_at(label.len());
            if head.eq_ignore_ascii_case(label) || head == label {
                let rest = rest.trim_start();
                if let Some(after) = rest.strip_prefix([':', '\u{ff1a}']) {
                    return Some(after.trim_start());
                }
            }
        }
    }
    None
}

/// Name a session after its first exchange, with one small call to its own model, and keep the name. Nothing is
/// done when the person named it already, or when the call fails: the first line of their message stays the name.
/// The model of the session never sees this call, and its tokens are not in the session's cost.
pub fn auto_title(d: &Path) -> Option<String> {
    if read_json(&d.join("session.json"))
        .and_then(|s| s.get("title").cloned())
        .is_some_and(|t| truthy(&t))
    {
        return None;
    }
    let entries = crate::export::timeline(d);
    let asked = entries
        .iter()
        .find_map(|e| match e {
            crate::export::Entry::User {
                text,
                queued: false,
                ..
            } => Some(text.trim()),
            _ => None,
        })
        .unwrap_or("");
    let said = entries
        .iter()
        .find_map(|e| match e {
            crate::export::Entry::Assistant { text } => Some(text.trim()),
            _ => None,
        })
        .unwrap_or("");
    if asked.is_empty() {
        return None;
    }
    let mut cfg = read_json(&d.join("config.json"))?.as_object()?.clone();
    // A scratch session in the system temporary directory: its own journal, its own trace, its own cost.
    let base = std::env::temp_dir().join(format!(
        "handfree-title-{}-{}",
        std::process::id(),
        &home::uuid4_hex()[..6]
    ));
    let h = base.join("title");
    fs::create_dir_all(&h).ok()?;
    let outcome = title_call(&h, &mut cfg, asked, said);
    let _ = fs::remove_dir_all(&base);
    let (reply, calls) = outcome?;
    let title = clean_title(&reply);
    if title.is_empty() || calls {
        return None;
    }
    // Named by the person meanwhile: theirs stays.
    if read_json(&d.join("session.json"))
        .and_then(|s| s.get("title").cloned())
        .is_some_and(|t| truthy(&t))
    {
        return None;
    }
    set_title(d, &title).ok()?;
    Some(title)
}

/// One model call in a session of its own; the reply's text and whether it asked for a tool.
fn title_call(
    h: &Path,
    cfg: &mut Map<String, Value>,
    asked: &str,
    said: &str,
) -> Option<(String, bool)> {
    let workdir = h
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    cfg.insert("workdir".into(), json!(workdir));
    cfg.insert("reasoning_effort".into(), json!("low"));
    cfg.insert("max_turns".into(), json!(1));
    cfg.insert("status_line".into(), json!(false));
    cfg.insert("progress_updates".into(), json!(false));
    fs::write(
        h.join("config.json"),
        crate::pyjson::default(&Value::Object(cfg.clone())),
    )
    .ok()?;
    fs::write(h.join("prompt.md"), TITLE_PROMPT).ok()?;
    let mut agent = crate::agent::Agent::open(h).ok()?;
    agent.log_to_stderr = false;
    agent.start().ok()?;
    let take = |text: &str, limit: usize| text.chars().take(limit).collect::<String>();
    let began = if said.is_empty() {
        String::new()
    } else {
        format!(
            "

The reply began:
{}",
            take(said, 1000)
        )
    };
    let text = format!(
        "The person wrote:
{}{began}",
        take(asked, 2000)
    );
    let item = agent.provider.user_text(&text);
    agent.items = vec![item];
    let resp = agent.call_model().ok()?;
    let digest = agent.provider.digest(&resp, false);
    Some((digest.text, !digest.calls.is_empty()))
}

/// A model selected in an older connection must not overwrite a different new-session default.
pub fn save_session_setting(
    config: &Map<String, Value>,
    key: &str,
    value: Value,
) -> Result<(), String> {
    let _lock = settings::lock().map_err(|e| format!("config.lock cannot be opened ({e})."))?;
    let mut data = settings::read_settings()?;
    if data.get("active_connection").is_some_and(truthy)
        && config.get("connection_id") != data.get("active_connection")
    {
        return Ok(());
    }
    let gateway = config.get("gateway").filter(|v| truthy(v));
    let active_gateway = data.get("gateway").filter(|v| truthy(v));
    if gateway != active_gateway {
        return Ok(());
    }
    if gateway.is_none() {
        let same = match (
            crate::connections::identity(config),
            crate::connections::identity(&data),
        ) {
            (Ok(mine), Ok(theirs)) => mine == theirs,
            _ => false,
        };
        if !same {
            return Ok(());
        }
    }
    data.insert(key.to_string(), value);
    settings::sync_connection(&mut data);
    settings::write_settings(&data).map_err(|e| {
        format!(
            "{} cannot be written ({e}).",
            settings::settings_path().display()
        )
    })
}

// ---- the first time in a folder --------------------------------------------------------------------------------- //

/// What a person answers when asked whether they trust a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustAnswer {
    Yes,
    No,
    /// They backed out; nothing is recorded.
    None,
}

/// The first time in a folder: whether the person trusts what is in it. `TrustAnswer::None` when they backed out.
/// The choice is recorded with `set_trust`; a folder whose trust is already decided is not asked about.
pub fn ask_trust(cwd: &Path, answer: TrustAnswer) -> Result<Option<bool>, String> {
    match answer {
        TrustAnswer::None => Ok(None),
        TrustAnswer::Yes => {
            settings::set_trust(cwd, true)?;
            Ok(Some(true))
        }
        TrustAnswer::No => {
            settings::set_trust(cwd, false)?;
            Ok(Some(false))
        }
    }
}

/// The question and its two choices, as the interactive interface shows them.
pub fn trust_question(cwd: &Path) -> String {
    format!(
        "Do you trust the files in this folder?\n{}\n Either way, commands run with your permissions: handfree has no sandbox. Use a container for code you do not trust.\n  1) Yes, I trust this folder - its AGENTS.md and project skills are loaded\n  2) No - its AGENTS.md and project skills are left out",
        settings::project_key(cwd)
    )
}

/// Reads one answer from a terminal for `ask_trust`: "1"/"y"/"yes" trusts, "2"/"n"/"no" does not, anything else backs out.
pub fn read_trust_answer(prompt: &str) -> TrustAnswer {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return TrustAnswer::None;
    }
    print!("{prompt}\nTrust this folder? [1/2] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return TrustAnswer::None;
    }
    match line.trim().to_lowercase().as_str() {
        "1" | "y" | "yes" => TrustAnswer::Yes,
        "2" | "n" | "no" => TrustAnswer::No,
        _ => TrustAnswer::None,
    }
}

// ---- additional folders for @ file completion ------------------------------------------------------------------ //

fn project_key(project: &Path) -> String {
    fs::canonicalize(project)
        .unwrap_or_else(|_| project.to_path_buf())
        .display()
        .to_string()
}

/// Expand only the current user's home (`~` / `~/...`), never another account's.
fn own_home_path(raw: &str) -> Result<PathBuf, String> {
    if !raw.starts_with('~') {
        return Ok(PathBuf::from(raw));
    }
    let rest = &raw[1..];
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('\\') {
        return Err("Use ~ for only your own home directory, or give an explicit path.".into());
    }
    let rest = rest.trim_start_matches(['/', '\\']);
    Ok(if rest.is_empty() {
        home::user_home()
    } else {
        home::user_home().join(rest)
    })
}

/// Folders the person added for @ completion in this project, including any now missing.
pub fn additional_directories(project: &Path) -> Vec<PathBuf> {
    let settings = settings::load_settings();
    let Some(paths) = settings
        .get("additional_directories")
        .and_then(|v| v.get(project_key(project)))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths.iter().filter_map(Value::as_str) {
        let path = PathBuf::from(path);
        if path.is_absolute() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Add or remove an additional folder for this project's @ completion; returns the folders now saved.
pub fn set_additional_directory(
    project: &Path,
    cwd: &Path,
    raw: &str,
    remove: bool,
) -> Result<Vec<PathBuf>, String> {
    let mut raw = raw.trim();
    if raw.len() >= 2 {
        let bytes = raw.as_bytes();
        if bytes[0] == bytes[raw.len() - 1] && matches!(bytes[0], b'"' | b'\'') {
            raw = &raw[1..raw.len() - 1];
        }
    }
    if raw.is_empty() {
        return Err("Which folder?".into());
    }
    let expanded = own_home_path(raw)?;
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    let absolute = fs::canonicalize(&joined).unwrap_or_else(|_| joined.clone());
    if !remove && !absolute.is_dir() {
        return Err(format!("{} is not a folder.", absolute.display()));
    }
    if !remove && project_key(&absolute) == project_key(project) {
        return Err("That is already the project folder.".into());
    }
    let _lock = settings::lock().map_err(|e| format!("cannot lock settings: {e}"))?;
    let mut data = settings::read_settings()?;
    let mut saved = data
        .get("additional_directories")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let key = project_key(project);
    let mut paths = additional_directories(project);
    if remove {
        let entry = if paths.contains(&joined) {
            joined
        } else {
            absolute
        };
        if let Some(at) = paths.iter().position(|p| *p == entry) {
            paths.remove(at);
        }
    } else if !paths.contains(&absolute) {
        paths.push(absolute);
    }
    if paths.is_empty() {
        saved.shift_remove(&key);
    } else {
        saved.insert(
            key,
            json!(
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
            ),
        );
    }
    data.insert("additional_directories".into(), Value::Object(saved));
    settings::write_settings(&data).map_err(|e| format!("cannot write settings: {e}"))?;
    Ok(paths)
}

/// The roots an @ file index searches: the working folder, then each existing added folder that is still real.
pub fn file_search_roots(cwd: &Path, project: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![cwd.to_path_buf()];
    let Some(project) = project else {
        return roots;
    };
    for path in additional_directories(project) {
        if roots.contains(&path) || !path.is_dir() {
            continue;
        }
        if fs::canonicalize(&path)
            .map(|real| real == path)
            .unwrap_or(false)
        {
            roots.push(path);
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The environment block names the shell the commands really run in, whatever the person configured.
    #[test]
    fn the_environment_block_names_the_configured_shell() {
        let cwd = std::env::current_dir().unwrap();
        let ps = environment(&cwd, Some("pwsh"));
        if cfg!(windows) {
            assert!(
                ps.contains("shell: PowerShell (commands run in pwsh -NoProfile -Command)"),
                "{ps}"
            );
        }
        assert!(environment(&cwd, Some("bash")).contains("shell: bash (commands run in bash -lc)"));
        if cfg!(windows) {
            assert!(environment(&cwd, Some("cmd")).contains("shell: cmd (commands run in cmd /c)"));
        }
    }

    #[test]
    fn the_title_is_read_without_reading_the_whole_transcript() {
        let dir = std::env::temp_dir().join(format!(
            "handfree-title-{}-{}",
            std::process::id(),
            now() as u64
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut items = vec![json!({"type": "function_call", "name": "bash"})];
        items.push(json!({"role": "user", "content": [{"type": "input_text", "text": "a"}, {"type": "input_text", "text": "b"}]}));
        for i in 0..2000 {
            items.push(json!({"role": "assistant", "content": [{"type": "output_text", "text": "x".repeat(64)}], "n": i}));
        }
        fs::write(
            dir.join("transcript.json"),
            serde_json::to_vec(&json!({"items": items})).unwrap(),
        )
        .unwrap();
        assert_eq!(first_user_text(&dir), "ab");
        let body = br#"{"items":[{"role":"user","content":[{"type":"input_text","text":"<context>c</context>\n\nhello world"}]},{"role":"assistant","content":"x"}]}"#;
        fs::write(dir.join("transcript.json"), body).unwrap();
        assert_eq!(first_user_text(&dir), "hello world");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trash_moves_a_session_while_holding_the_lock() {
        let _home = crate::settings::test_home::scratch_home("trash-lock");
        let dir = crate::home::home()
            .join("sessions")
            .join("20261218-203541-7a06f2");
        fs::create_dir_all(dir.join(".state")).unwrap();
        fs::write(dir.join("session.json"), "{}").unwrap();
        let target = trash(&dir).unwrap();
        assert!(target.join("session.json").is_file());
        assert!(
            target.join(TRASHED_AT).is_file(),
            "the trash timestamp must stay for gc's retention check"
        );
        assert!(
            !target.join(TRASHING).exists(),
            "the move guard must be cleared after the move"
        );
        assert!(!dir.exists());
        let _ = fs::remove_dir_all(target.parent().unwrap());
    }

    #[test]
    fn long_titles_end_at_a_word() {
        let line = "word ".repeat(30);
        let t = clip_title(line.trim(), 80);
        assert!(t.ends_with("word…"));
        assert!(t.chars().count() <= 80);
        assert_eq!(clip_title("short", 80), "short");
    }

    #[test]
    fn a_model_choice_is_saved_when_settings_have_no_gateway_key() {
        let _home = crate::settings::test_home::scratch_home("model-default-no-gateway");
        let settings = json!({
            "active_connection": "conn1",
            "connections": {
                "conn1": {
                    "name": "Test",
                    "config": {
                        "provider": "openai-chat",
                        "model": "old-model",
                        "api_base": "https://example.test/v1",
                        "api_key_env": "TEST_KEY"
                    }
                }
            },
            "provider": "openai-chat",
            "model": "old-model",
            "api_base": "https://example.test/v1",
            "api_key_env": "TEST_KEY"
        });
        settings::write_settings(settings.as_object().unwrap()).unwrap();
        let session_config = json!({
            "provider": "openai-chat",
            "model": "old-model",
            "api_base": "https://example.test/v1",
            "api_key_env": "TEST_KEY",
            "connection_id": "conn1",
            "gateway": null
        });
        save_session_setting(
            session_config.as_object().unwrap(),
            "model",
            json!("new-model"),
        )
        .unwrap();
        let saved = settings::read_settings().unwrap();
        assert_eq!(saved["model"], json!("new-model"));
        assert_eq!(
            saved["connections"]["conn1"]["config"]["model"],
            json!("new-model")
        );
    }
}
