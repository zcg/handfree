//! A session driven by a program instead of the terminal interface: the web interface (server.rs).
//!
//! A Controller owns one session's Agent. It runs each turn in a thread, as the terminal interface does, and
//! reports what happens as plain JSON objects to whoever listens. What has happened before is read back from the
//! journal with `history()`, in the same shapes.
//!
//! FreeHand's control.py is wider than this port: its suggestions (suggestions.py: the next question to offer),
//! its `!command` shell and its mid-turn steering (wsclient.py) are not ported. `handfree` has one tool and runs
//! over HTTP, so a message typed while a turn runs is queued and sent as the next turn. The file snapshots
//! (snapshots.py) are: a checkpoint is taken before every turn, and undo, the rewind of the files and the
//! changed-files list work as they do there. The checkpoint is taken before the model is called rather than
//! while it is, so nothing has to wait for it.

use crate::agent::{Agent, Stop};
use crate::config::{Config, number, truthy};
use crate::export;
use crate::home::{self, atomic_write_json, read_json};
use crate::hooks::SessionHooks;
use crate::providers::ProviderKind;
use crate::pyjson;
use crate::session;
use crate::settings;
use base64::Engine;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Characters of a command's output sent to an interface; the whole is in the session.
pub const OUTPUT_MAX: usize = 20000;
/// How often a running command's output file is read for the interface.
const TAIL_EVERY: Duration = Duration::from_millis(200);
/// How often the journal is looked at for what another Freehand process does.
const WATCH_EVERY: Duration = Duration::from_millis(500);
pub const IMAGES_MAX: usize = crate::attachments::IMAGES_MAX;
const IMAGE_FILE_MAX: u64 = 20_000_000;
const BUFFER_MAX: usize = 500;
/// Characters of a diff the page is sent; the whole of it is in the folder's snapshot repository.
const PATCH_MAX: usize = 400_000;

/// What a turn is at after *event*: thinking, writing, running a command (its first line) or another tool,
/// retrying, compacting; None once it ended. Events that say nothing new keep *was*.
///
/// *label* is the description of the turn's latest step, kept while the model thinks between steps.
pub fn doing(event: &Value, was: Option<&Value>) -> Option<Value> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let label = was
        .and_then(|w| w.get("label"))
        .filter(|l| truthy(l))
        .map(|l| json!({"label": l}))
        .unwrap_or_else(|| json!({}));
    let mut out = match kind {
        "model_call" | "reasoning" | "tool_end" | "retry_end" => {
            if kind == "reasoning"
                && was.and_then(|w| w.get("kind")).and_then(Value::as_str) == Some("thinking")
            {
                return was.cloned();
            }
            json!({"kind": "thinking"})
        }
        "text" => {
            if was.and_then(|w| w.get("kind")).and_then(Value::as_str) == Some("writing") {
                return was.cloned();
            }
            json!({"kind": "writing"})
        }
        "tool_start" => {
            let args = event
                .get("args")
                .filter(|a| a.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let description = args
                .get("description")
                .and_then(Value::as_str)
                .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "));
            let description = description.map(|d| d.chars().take(120).collect::<String>());
            let line = description.clone().filter(|d| !d.is_empty()).or_else(|| {
                let command = match args.get("command") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) if !truthy(v) => String::new(),
                    Some(v) => pyjson::default(v),
                    None => String::new(),
                };
                export::splitlines(&command)
                    .into_iter()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(str::to_string)
            });
            let label = description
                .filter(|d| !d.is_empty())
                .map(|d| json!({"label": d}))
                .unwrap_or_else(|| json!({}));
            let text: String = line.unwrap_or_default().chars().take(160).collect();
            return Some(
                if event.get("name").and_then(Value::as_str) == Some("bash") {
                    json!({"kind": "command", "text": text, "label": label["label"]})
                } else {
                    json!({"kind": "tool", "text": event.get("name").map(export::pystr).unwrap_or_default(), "label": label["label"]})
                },
            );
        }
        "retry" => json!({"kind": "retrying"}),
        "compaction_start" => json!({"kind": "compacting"}),
        "turn_end" | "idle" | "interrupt" => return None,
        _ => return was.cloned(),
    };
    if let Some(map) = out.as_object_mut()
        && let Some(l) = label.get("label")
    {
        map.insert("label".into(), l.clone());
    }
    Some(out)
}

/// Something the person has to know about before a turn can start; the message is for them, *detail* (what a tool
/// said) for a bug report.
#[derive(Debug, Clone)]
pub struct ControlError {
    pub message: String,
    pub detail: String,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> ControlError {
        ControlError {
            message: message.into(),
            detail: String::new(),
        }
    }

    pub fn detailed(message: impl Into<String>, detail: impl Into<String>) -> ControlError {
        ControlError {
            message: message.into(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type Result<T> = std::result::Result<T, ControlError>;

/// The middle of a long text, with how much was left out.
pub fn clip(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let head: String = chars[..limit / 2].iter().collect();
    let tail: String = chars[chars.len() - limit / 2..].iter().collect();
    format!(
        "{head}\n… {} characters …\n{tail}",
        pyjson::commas((chars.len() - limit) as i64)
    )
}

fn edit_event(data: &Value, you: bool) -> Value {
    if truthy(&data["viewed"]) {
        return json!({"type": "context_edit", "viewed": true, "note": export::viewed_note(data["viewed"].as_array().map(Vec::as_slice).unwrap_or_default())});
    }
    json!({"type": "context_edit", "you": you, "note": export::edit_note(data),
           "tokens_before": data["tokens_before"], "tokens_after": data["tokens_after_est"]})
}

/// The text of a command output file, head and tail only when the file is large (see `bash_output`).
fn read_output_file(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const HEAD: u64 = 64 * 1024;
    const TAIL: u64 = 64 * 1024;
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= HEAD + TAIL {
        let mut bytes = Vec::with_capacity(len as usize);
        file.read_to_end(&mut bytes).ok()?;
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    let mut head = vec![0u8; HEAD as usize];
    file.read_exact(&mut head).ok()?;
    file.seek(SeekFrom::End(-(TAIL as i64))).ok()?;
    let mut tail = vec![0u8; TAIL as usize];
    file.read_exact(&mut tail).ok()?;
    let mut text = String::from_utf8_lossy(&head).into_owned();
    text.push_str(
        "
…
",
    );
    text.push_str(&String::from_utf8_lossy(&tail));
    Some(text)
}

/// The full output of a bash tool entry, from its output file (without the `$ command` line).
fn bash_output(_dir: &Path, args: &Map<String, Value>, result: &Value) -> String {
    let path = result.get("output").map(export::pystr).unwrap_or_default();
    if path.is_empty() {
        return String::new();
    }
    // Large outputs are clipped to OUTPUT_MAX by the caller anyway; read only the head and tail of a big file
    // instead of pulling the whole log into memory on every history rebuild.
    let text = read_output_file(Path::new(&path)).unwrap_or_default();
    match args
        .get("command")
        .and_then(Value::as_str)
        .map(|c| format!("$ {c}\n"))
    {
        Some(prefix) if text.starts_with(&prefix) => text[prefix.len()..].to_string(),
        _ => text
            .split_once('\n')
            .map_or(text.clone(), |(_, rest)| rest.to_string()),
    }
}

/// The session so far as the events an interface shows, from its journal. "at" is when each happened.
pub fn history(d: &Path) -> Vec<Value> {
    history_from(d, export::journal(d), 0, 0)
}

/// The journal as the page's events, from a given record set. `first` is the number of user messages before this
/// window (so `n` stays stable across pages); `image_offset` is how many stored images precede it.
fn history_from(d: &Path, events: Vec<Value>, first: usize, image_offset: usize) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    let mut asked = first as i64;
    // The images sent with each message, stored in order: matched to the messages by when they were sent (a
    // rewound message keeps its images in the folder, so counting the messages shown would go wrong after a rewind).
    let mut stored = stored_images(d).into_iter().skip(image_offset);
    let mut pictures: HashMap<String, Vec<String>> = HashMap::new();
    for ev in &events {
        let images = crate::config::int_of(&ev["images"]).max(0) as usize;
        if ev["kind"] == "user" && images > 0 {
            let names: Vec<String> = (0..images)
                .filter_map(|_| stored.next())
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            pictures.insert(ev["ts"].to_string(), names);
        }
    }
    for e in timeline_from(d, events, first) {
        match e {
            Entry::User {
                text,
                queued,
                images,
                at,
            } => {
                let mut entry = json!({"type": "user", "text": text, "queued": queued, "images": images, "at": at,
                                       "pictures": pictures.get(&at.to_string()).cloned().unwrap_or_default()});
                if !queued {
                    entry["n"] = json!(asked);
                    asked += 1;
                }
                out.push(entry);
            }
            Entry::Shared(text) => {
                out.push(json!({"type": "shared", "text": clip(&text, OUTPUT_MAX)}))
            }
            Entry::Assistant { text, at } => {
                out.push(json!({"type": "assistant", "text": text, "at": at}))
            }
            Entry::Reasoning { text, at } => {
                out.push(json!({"type": "thought", "text": text, "at": at}))
            }
            Entry::Finish { summary, at } => {
                out.push(json!({"type": "finish", "summary": summary, "at": at}))
            }
            Entry::Edit(data) => {
                out.push(edit_event(&data, data["you"].as_bool().unwrap_or(false)))
            }
            Entry::Compaction(data) => {
                out.push(json!({"type": "compaction", "note": export::compaction_note(&data)}))
            }
            Entry::Interrupt { at } => {
                if let Some(last) = out.last_mut()
                    && last["type"] == "assistant"
                {
                    last["cut"] = json!(true); // what the model was writing when it was stopped
                }
                out.push(json!({"type": "interrupt", "at": at}));
            }
            Entry::Refusal => {
                out.push(json!({"type": "turn_end", "status": "stopped_refusal", "summary": ""}))
            }
            Entry::TurnEnd {
                status,
                summary,
                at,
            } => out
                .push(json!({"type": "turn_end", "status": status, "summary": summary, "at": at})),
            Entry::Changes { files, commit, to } => {
                out.push(json!({"type": "changes", "files": files, "commit": commit, "to": to}))
            }
            Entry::Tool {
                kind,
                args,
                result,
                stopped,
            } => {
                let args_map = args.clone();
                let args = if args.contains_key("_truncated") {
                    json!({"command": args["_truncated"]})
                } else {
                    Value::Object(args)
                };
                let mut entry = json!({"type": "tool", "name": kind, "args": args, "done": result.is_some(), "ok": true,
                                       "status": "", "at": result.as_ref().map(|r| r["ts"].clone()).unwrap_or(Value::Null)});
                if kind == "bash" && result.is_some() {
                    let r = result.clone().unwrap_or(Value::Null);
                    let took = format!("{:.1}s", number(&r["duration_s"]).unwrap_or(0.0));
                    let killed = truthy(&r["killed"]);
                    let ok = number(&r["exit_code"]) == Some(0.0) && !killed;
                    let status = if killed {
                        format!("killed after {took}")
                    } else if ok {
                        took.clone()
                    } else {
                        format!(
                            "exit {} · {took}",
                            r["exit_code"]
                                .as_i64()
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| export::pystr(&r["exit_code"]))
                        )
                    };
                    let output = bash_output(d, &args_map, &r);
                    entry["output"] = json!(clip(output.trim_end_matches('\n'), OUTPUT_MAX));
                    entry["ok"] = json!(ok);
                    entry["status"] = json!(status);
                } else if result.is_none() {
                    entry["ok"] = json!(false);
                    entry["status"] = json!(if stopped { "stopped" } else { "no result" });
                }
                out.push(entry);
            }
        }
    }
    out
}

/// One item of the transcript for the context view: what it is, how big, and how it starts. The three APIs keep
/// different shapes; this reads all of them.
pub fn item_summary(item: &Value) -> Value {
    let dumped = pyjson::unicode(item);
    let size = dumped.chars().count();
    let mut kind = "note";
    let mut texts: Vec<String> = vec![];
    if let Some(obj) = item.as_object() {
        let role = obj.get("role").and_then(Value::as_str).unwrap_or_default();
        let typ = obj.get("type").and_then(Value::as_str).unwrap_or_default();
        let content = obj.get("content");
        let blocks: Vec<&Value> = content
            .and_then(Value::as_array)
            .map(|a| a.iter().filter(|b| b.is_object()).collect())
            .unwrap_or_default();
        let types: Vec<&str> = blocks
            .iter()
            .filter_map(|b| b.get("type").and_then(Value::as_str))
            .collect();
        let has = |name: &str| types.contains(&name);
        if typ == "reasoning"
            || (has("thinking") || has("redacted_thinking")) && !has("text") && !has("tool_use")
        {
            kind = "reasoning";
        } else if typ == "function_call"
            || role == "assistant"
                && (truthy(obj.get("tool_calls").unwrap_or(&Value::Null)) || has("tool_use"))
        {
            kind = "call";
        } else if typ == "function_call_output" || role == "tool" || has("tool_result") {
            kind = "result";
        } else if role == "user" {
            kind = "user";
        } else if role == "assistant" {
            kind = "assistant";
        }
        if let Some(Value::String(s)) = content {
            texts.push(s.clone());
        }
        for b in &blocks {
            let input = b.get("input").cloned().unwrap_or(json!({}));
            texts.push(export::pystr(&b["text"]).to_string());
            let other = if truthy(&b["content"]) {
                export::pystr(&b["content"])
            } else {
                export::pystr(&input["command"])
            };
            let picked = if truthy(&b["text"]) {
                export::pystr(&b["text"])
            } else {
                other
            };
            texts.push(picked);
        }
        if truthy(obj.get("output").unwrap_or(&Value::Null)) {
            texts.push(export::pystr(&obj["output"]));
        }
        for part in obj
            .get("summary")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|p| p.is_object())
        {
            texts.push(export::pystr(&part["text"]));
        }
        if typ == "function_call" {
            let arguments = obj.get("arguments").and_then(Value::as_str).unwrap_or("{}");
            match serde_json::from_str::<Value>(arguments) {
                Ok(parsed) => {
                    let command = export::pystr(&parsed["command"]);
                    texts.push(if truthy(&parsed["command"]) {
                        command
                    } else {
                        arguments.to_string()
                    });
                }
                Err(_) => texts.push(arguments.to_string()),
            }
        }
        for call in obj
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            texts.push(export::pystr(&call["function"]["arguments"]));
        }
    }
    let images = if size < 5_000_000 {
        dumped.matches("\"input_image\"").count() + dumped.matches("\"image\"").count()
    } else {
        0
    };
    let preview: String = texts
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    if kind == "user" && preview.starts_with("[harness]") {
        kind = "note";
    }
    json!({"kind": kind, "chars": size, "preview": preview, "images": images})
}

/// What the model had written of a reply when it was stopped, as an item of its transcript in this provider's
/// format: the model reads on from there, as the person saw it.
pub fn said_item(provider: ProviderKind, text: &str) -> Option<Value> {
    match provider {
        ProviderKind::Responses => Some(
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
        ),
        ProviderKind::Chat => Some(json!({"role": "assistant", "content": text})),
        ProviderKind::Anthropic => {
            Some(json!({"role": "assistant", "content": [{"type": "text", "text": text}]}))
        }
    }
}

/// The images kept with a session, in the order they were sent.
pub fn stored_images(dir: &Path) -> Vec<PathBuf> {
    export::stored_images(dir)
}

/// Keeps an image with the session, under the next free number (what the page later asks for by name), or
/// `None` when the session cannot keep the file.
pub fn store_image(dir: &Path, data: &[u8]) -> Option<PathBuf> {
    export::store_image(dir, data)
}

/// Where a queued message's preview pictures live while the page shows it: one file per image under
/// `.state/queue/images`, written when `send` queues a message that carries images.
fn queue_picture_dir(dir: &Path) -> PathBuf {
    dir.join(".state").join("queue").join("images")
}

/// A preview picture is a file name inside `queue_picture_dir`, never a path that climbs out of it.
fn queue_picture_name(picture: &str) -> bool {
    !picture.is_empty() && Path::new(picture).components().count() == 1
}

/// Removes the preview pictures `entries` (waiting entries just dropped from the queue) name. A preview is only
/// for showing a message while it waits: once the message is delivered, taken back or the turn ends, the picture
/// goes with the entry, so a queue leaves no files behind.
fn remove_queue_pictures(dir: &Path, entries: &[Value]) {
    let folder = queue_picture_dir(dir);
    for entry in entries {
        for image in entry["images"].as_array().into_iter().flatten() {
            if let Some(picture) = image["picture"].as_str().filter(|p| queue_picture_name(p)) {
                let _ = fs::remove_file(folder.join(picture));
            }
        }
    }
    let _ = fs::remove_dir(&folder);
}

/// Removes previews a process that ended mid-turn left behind. A day is well past any turn whose queue could
/// still be waiting in another window, so a live queue is never touched.
fn sweep_old_queue_pictures(dir: &Path) {
    const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
    let folder = queue_picture_dir(dir);
    let Ok(entries) = fs::read_dir(&folder) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_AFTER);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _ = fs::remove_dir(&folder);
}

/// An image part in the transcript's own format, or None when the bytes are not an image.
pub fn image_part(data: &[u8]) -> Option<Value> {
    crate::inputs::image_part(data)
}

fn bash_parts(result: &str) -> (String, bool, String) {
    let (body, tail) = match result.rsplit_once('\n') {
        Some((body, tail)) if tail.starts_with('[') => (body.to_string(), tail.to_string()),
        _ => (result.to_string(), String::new()),
    };
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = if tail.is_empty() {
        vec!["not run"]
    } else {
        tail.trim_matches(['[', ']']).split(", ").collect()
    };
    let chosen = if ok { &parts[1..] } else { &parts[..] };
    (body, ok, chosen.join(" · "))
}

fn key_text(env: &str) -> String {
    if env.is_empty() {
        return String::new();
    }
    if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
        return format!("{env} in the environment");
    }
    if crate::auth::api_key(env).is_some() {
        return format!("{env} saved");
    }
    String::new()
}

/// How this session signs its requests, in the page's words.
pub fn plan_text(cfg: &Config, auth_kind: &str) -> String {
    let provider = cfg.text_or("provider", "openai-responses");
    let kind = ProviderKind::parse(Some(&provider)).unwrap_or(ProviderKind::Responses);
    let env = crate::providers::key_env(cfg, kind).unwrap_or_default();
    let base = cfg
        .text_or("api_base", "")
        .trim_end_matches('/')
        .to_string();
    let own = kind.api_base().trim_end_matches('/');
    let via = if !base.is_empty() && !own.is_empty() && base != own {
        format!(" via {}", host_of(&base))
    } else {
        String::new()
    };
    // The provider's own key is not sent to another address, so "set OPENAI_API_KEY" would not help there.
    let unnamed = if !via.is_empty() && env.is_empty() {
        format!("no API key{via}: --api-key-env names one")
    } else {
        String::new()
    };
    match kind {
        ProviderKind::Anthropic => {
            let key = key_text(&env);
            if !key.is_empty() {
                format!("Anthropic API{via} · {key}")
            } else if !unnamed.is_empty() {
                format!("Anthropic API · {unnamed}")
            } else {
                "Anthropic API · no key: handfree login anthropic".into()
            }
        }
        ProviderKind::Chat => format!(
            "{} · {}",
            cfg.text_or("api_base", "set api_base"),
            if key_text(&env).is_empty() {
                "no API key".into()
            } else {
                key_text(&env)
            }
        ),
        ProviderKind::Responses => {
            if auth_kind == "chatgpt" {
                return "Using ChatGPT plan · Manage usage: https://chatgpt.com/codex/settings/usage".into();
            }
            if !key_text(&env).is_empty() {
                return format!("Using {}{via}", key_text(&env));
            }
            if auth_kind == "api_key" {
                return format!("Using an API key{via}");
            }
            if !unnamed.is_empty() {
                let mut chars = unnamed.chars();
                chars.next().map_or_else(String::new, |first| {
                    format!("{}{}", first.to_uppercase(), chars.as_str())
                })
            } else {
                "Not signed in: /login, or set OPENAI_API_KEY".into()
            }
        }
    }
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_string()
}

/// The service a session's requests go to, in a few words for the sidebar.
pub fn service_text(cfg: &Map<String, Value>, auth_kind: &str) -> String {
    let provider = cfg
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai-responses");
    let base = cfg
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/');
    let kind = ProviderKind::parse(Some(provider)).unwrap_or(ProviderKind::Responses);
    let own = kind.api_base().trim_end_matches('/');
    if !base.is_empty() && !own.is_empty() && base != own {
        return host_of(base);
    }
    match kind {
        ProviderKind::Anthropic => "Anthropic API".into(),
        ProviderKind::Chat => crate::connections::services()
            .find(|s| s.provider == provider && s.api_base.trim_end_matches('/') == base)
            .map(|s| format!("{} API", s.label))
            .unwrap_or_else(|| {
                if base.is_empty() {
                    "No service set".into()
                } else {
                    host_of(base)
                }
            }),
        ProviderKind::Responses => {
            if auth_kind == "chatgpt" {
                "ChatGPT plan".into()
            } else {
                "OpenAI API".into()
            }
        }
    }
}

fn cost_text(meta: &Map<String, Value>, long: bool) -> String {
    if !meta.get("cost_known").is_none_or(truthy)
        || !truthy(meta.get("input_tokens").unwrap_or(&Value::Null))
    {
        return String::new();
    }
    let cost = number(meta.get("cost_usd").unwrap_or(&Value::Null)).unwrap_or(0.0);
    if meta.get("auth").and_then(Value::as_str) == Some("chatgpt") {
        return format!("≈${cost:.2}{}", if long { " at API prices" } else { "" });
    }
    format!("${cost:.2}")
}

fn context_share(cfg: &Config, meta: &Map<String, Value>) -> Value {
    let window = cfg.number("context_window");
    let used = number(meta.get("last_context_tokens").unwrap_or(&Value::Null)).unwrap_or(0.0);
    match window {
        Some(w) if w != 0.0 && used != 0.0 => json!((used / w).min(1.0)),
        _ => Value::Null,
    }
}

pub fn model_efforts(cfg: &Config, model: Option<&str>) -> Vec<String> {
    let name = model.map(str::to_string).unwrap_or_else(|| cfg.model());
    let cache = settings::models_cache();
    let tables = [
        crate::modelmetadata::clean_efforts(cache.get("efforts").unwrap_or(&Value::Null)),
        crate::modelmetadata::bundled_efforts().clone(),
    ];
    let mut levels: Vec<String> =
        match crate::modelmetadata::efforts(&tables, cfg.get("api_base"), &name) {
            Some(found) => found,
            None => crate::modelmetadata::DEFAULT_EFFORTS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
    let mut probe = cfg.clone();
    probe.set("model", json!(name));
    if crate::agent::supports_persistent(&probe) && !levels.iter().any(|e| e == "persistent") {
        levels.push("persistent".into());
    }
    levels
}

/// What a model switch changes besides the model: only explicitly configured per-model options override the
/// connection defaults, and an effort the new model does not take becomes the nearest one it does.
fn model_changes(config: &Map<String, Value>, model: &str) -> Map<String, Value> {
    let options = config
        .get("model_options")
        .filter(|o| truthy(o))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let defaults = config
        .get("model_defaults")
        .filter(|d| truthy(d))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut changed = Map::new();
    if options.as_object().is_none_or(Map::is_empty) {
        let window = defaults["context_window"].clone();
        changed.insert(
            "context_window".into(),
            if truthy(&window) {
                window
            } else {
                json!(settings::context_window(model))
            },
        );
    } else {
        for key in [
            "context_window",
            "max_output_tokens",
            "image_max_bytes",
            "request_extra",
        ] {
            changed.insert(
                key.into(),
                defaults.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        changed.insert(
            "reasoning_effort".into(),
            defaults
                .get("reasoning_effort")
                .cloned()
                .unwrap_or_else(|| json!("high")),
        );
        if let Some(mine) = options.get(model).and_then(Value::as_object) {
            for (key, value) in mine {
                if !value.is_null() {
                    changed.insert(key.clone(), value.clone());
                }
            }
        }
        if !changed.get("context_window").is_some_and(truthy) {
            changed.insert(
                "context_window".into(),
                json!(settings::context_window(model)),
            );
        }
    }
    let cfg = Config(config.clone());
    let effort_value = changed
        .get("reasoning_effort")
        .cloned()
        .or_else(|| config.get("reasoning_effort").cloned())
        .unwrap_or_else(|| json!("high"));
    if effort_value.as_str() == Some("persistent")
        && config.get("model").and_then(Value::as_str) == Some(model)
    {
        // Reopening the same configuration must not silently downgrade Persistent.
        return changed;
    }
    let effort = effort_value;
    let fitted = fit_effort(
        effort.as_str().unwrap_or("high"),
        &model_efforts(&cfg, Some(model)),
    );
    if fitted != effort.as_str().unwrap_or("high") {
        changed.insert("reasoning_effort".into(), json!(fitted));
    }
    changed
}

fn fit_effort(effort: &str, efforts: &[String]) -> String {
    const LEVELS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
    if efforts.is_empty() || efforts.iter().any(|e| e == effort) {
        return effort.to_string();
    }
    let at = LEVELS.iter().position(|l| *l == effort).unwrap_or(3);
    // A long-running mode is never a nearby level of fixed effort.
    let choices: Vec<&String> = efforts
        .iter()
        .filter(|e| !matches!(e.as_str(), "none" | "persistent"))
        .collect();
    if choices.is_empty() {
        return if efforts.iter().any(|e| e == "none") {
            "none".to_string()
        } else {
            effort.to_string()
        };
    }
    let rank = |e: &str| LEVELS.iter().position(|l| *l == e).unwrap_or(0);
    choices
        .into_iter()
        .min_by_key(|e| ((rank(e) as i64 - at as i64).abs(), -(rank(e) as i64)))
        .cloned()
        .unwrap_or_else(|| effort.to_string())
}

fn efforts_text(offered: &[String]) -> String {
    let names: Vec<String> = offered
        .iter()
        .map(|e| {
            if e == "none" {
                "off".into()
            } else if offered.len() == 2 && offered[0] == "none" && e == "high" {
                "on".into()
            } else {
                e.clone()
            }
        })
        .collect();
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        n => format!("{} or {}", names[..n - 1].join(", "), names[n - 1]),
    }
}

/// An opaque picker identity: connection edits invalidate lists without exposing connection details.
fn models_scope(cfg: &Config) -> String {
    let identity = json!([
        cfg.get("connection_id").as_str().unwrap_or("current"),
        cfg.text_or("api_key_env", ""),
        cfg.text_or("auth", "auto")
    ]);
    home::sha256_hex(pyjson::compact(&identity).as_bytes())[..16].to_string()
}

/// What the page shows around the conversation: the model, the context, the cost.
#[derive(Clone)]
struct State {
    busy: bool,
    stopping: bool,
    retry: Option<Value>,
    transport_notice: Option<Value>,
    elsewhere: bool,
    queued: Vec<String>,
    waiting: Vec<Value>,
    pending: Map<String, Value>,
    asked_at: f64,
    elsewhere_since: Option<f64>,
    /// The service refused WebSocket mode: messages queue for the next turn.
    steer_off: bool,
    /// The completed turn a suggestion may be asked for; changes with every finished turn.
    suggestion_turn: Option<String>,
    /// While a queued turn uses its own reasoning effort, the chat's own level.
    chat_effort: Option<String>,
}

/// An image on its way to the service: its MIME type, and its bytes.
type Image = (String, Vec<u8>);

/// A follow-up typed while a turn runs: its text, and its images.
type Deferred = (String, Vec<Image>);

/// A flag a follower thread waits on, with the condvar that wakes it.
type StopFlag = Arc<(Mutex<bool>, Condvar)>;

/// The parts of a turn shared with the thread that runs it.
struct Inner {
    state: State,
    /// Recent events for SSE Last-Event-ID replay.
    buffer: VecDeque<Value>,
    seq: i64,
    doing: Option<Value>,
    listeners: Vec<std::sync::mpsc::Sender<Value>>,
    queued: Vec<String>,
    waiting: Vec<Value>,
    /// Follow-ups that become their own turn once the running one is over.
    deferred: Vec<Deferred>,
    pending: Map<String, Value>,
    journal_size: u64,
    closed: bool,
    titling: bool,
    said: String,
    said_at: usize,
    /// Journal offset before the current model call: what `reply_written` scans for its assistant record.
    reply_start: u64,
    /// What `submit` reported back after it tidied a stopped turn: whether part of the reply was kept.
    said_kept: bool,
    turn_tools: i64,
    /// The `turn_end` of a stopped turn, emitted once the files are put back (after `idle` is known).
    interrupted_event: Option<Value>,
    fresh: bool,
    /// What `state()` reads of the agent, kept here so that a request never waits for the turn: a turn holds
    /// the agent for as long as it runs, and the page asks for the state many times while it does.
    view: Option<(Config, Map<String, Value>, usize)>,
}

/// The model and connection of the queued message up next, when the chat's latest choice is another.
fn next_model(inner: &Inner, cfg: &Config) -> Option<(String, String)> {
    if inner.deferred.is_empty() || inner.waiting.iter().any(|e| e["mode"] == "steer") {
        return None;
    }
    let entry = inner.waiting.iter().find(|e| e["mode"] == "queue")?;
    let model = entry.get("model").and_then(Value::as_str)?;
    if model.is_empty() {
        return None;
    }
    let cfg_model = cfg.get("model").as_str().unwrap_or_default();
    let cfg_conn = cfg.text("connection_id")
        .filter(|c| !c.is_empty()).unwrap_or("current");
    let chosen_model = inner.pending.get("model").and_then(Value::as_str).unwrap_or(cfg_model);
    let chosen_conn = inner.pending.get("connection").and_then(Value::as_str).unwrap_or(cfg_conn);
    let connection = entry.get("connection").and_then(Value::as_str).unwrap_or("current");
    ((model, connection) != (chosen_model, chosen_conn))
        .then(|| (model.to_string(), connection.to_string()))
}

/// The session's agent. It is only ever touched while this controller's lock is held, and the observer it carries
/// is installed by the turn thread and calls back into the same controller; the runtime's observer type is not
/// `Send`, so this states what the locking already guarantees.
struct AgentCell(Mutex<Agent>);

/// The folder's file snapshots. `Snapshots` keeps its bookkeeping in cells, so it is not `Send`; it is only
/// ever touched while this controller's lock is held.
struct SnapCell(std::sync::Arc<Mutex<crate::snapshots::Snapshots>>);

unsafe impl Send for SnapCell {}
unsafe impl Sync for SnapCell {}

unsafe impl Send for AgentCell {}
unsafe impl Sync for AgentCell {}

pub struct Controller {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    /// Incremental index of journal turn boundaries for paged history.
    history_index: HistoryIndex,
    agent: AgentCell,
    /// Messages typed while a turn runs, shared with the agent (which may steer the running response).
    inbox: std::sync::Arc<Mutex<crate::agent::Inbox>>,
    /// Questions the model asks the person (`request_user_input`).
    questions: std::sync::Arc<crate::questions::Questions>,
    /// The next-question suggestion: one paid request per completed turn, cached.
    suggestions: crate::suggestions::Suggestions,
    inner: Mutex<Inner>,
    tail_stop: Mutex<Option<StopFlag>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    snaps: SnapCell,
    /// The latest background file snapshot; undo/rewind/changes wait for it before reading the index.
    last_snap: Mutex<Option<crate::agent::ToolsGate>>,
    /// Whether the watcher includes the whole history in "external" events. The desktop window turns this
    /// off and reads a bounded page itself, so a large session is not rebuilt every watcher tick.
    watch_history: std::sync::atomic::AtomicBool,
}

fn mark_gate(gate: &crate::agent::ToolsGate) {
    let (lock, ready) = &**gate;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    ready.notify_all();
}

fn wait_gate(gate: &crate::agent::ToolsGate) {
    let (lock, ready) = &**gate;
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        done = ready.wait(done).unwrap_or_else(|e| e.into_inner());
    }
}

fn gate_is_ready(gate: &crate::agent::ToolsGate) -> bool {
    let (lock, _) = &**gate;
    *lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    /// The agent this thread is running a turn with, for as long as it holds it. The observer a turn installs is
    /// called by the agent itself, on this thread, with the agent's lock held, and a mutex is not re-entrant: what
    /// the observer reads of the agent goes through this rather than waiting for a lock it already holds.
    static RUNNING: std::cell::Cell<*mut Agent> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Points this thread's `RUNNING` at the agent for as long as this lives, and empties it on the way out — including
/// while a panic unwinds. The pointer is only sound while the mutex guard around the agent is held, so it has to be
/// cleared by something that runs exactly when that guard is dropped, not by a statement the unwind steps over.
struct RunningAgent;

impl RunningAgent {
    fn set(agent: &mut Agent) -> RunningAgent {
        RUNNING.with(|r| r.set(agent as *mut Agent));
        RunningAgent
    }
}

/// Follows the controller for as long as it is alive: the thread only holds a weak reference, so a
/// controller no interface uses any more is dropped, and its transcript with it, without anybody
/// having to call `close()`.
fn watch(watcher: std::sync::Weak<Controller>) {
    loop {
        std::thread::sleep(WATCH_EVERY);
        let Some(controller) = watcher.upgrade() else {
            return;
        };
        if controller.closed() {
            return;
        }
        controller.watch_once();
    }
}

impl Drop for RunningAgent {
    fn drop(&mut self) {
        RUNNING.with(|r| r.set(std::ptr::null_mut()));
    }
}

impl Controller {
    /// What `state()` reads of the agent: this thread's running agent when it holds one, else the locked one.
    fn agent_view(&self) -> (Config, Map<String, Value>, usize) {
        let running = RUNNING.with(|r| r.get());
        if !running.is_null() {
            // SAFETY: the pointer was taken from the guard this thread holds around `submit` and is cleared before
            // that guard is dropped, so it is valid, unaliased and unreachable from any other thread.
            let agent = unsafe { &*running };
            (agent.cfg.clone(), agent.meta.clone(), agent.items.len())
        } else {
            let agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            (agent.cfg.clone(), agent.meta.clone(), agent.items.len())
        }
    }

    /// How many items the transcript has, read the way `agent_view` reads the rest.
    fn agent_items(&self) -> usize {
        let running = RUNNING.with(|r| r.get());
        if !running.is_null() {
            // SAFETY: as in `agent_view`.
            unsafe { (*running).items.len() }
        } else {
            self.agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .items
                .len()
        }
    }

    /// Records what `state()` shows of the agent; called with the agent held.
    fn remember_view(&self, agent: &Agent) {
        lock(&self.inner).view = Some((agent.cfg.clone(), agent.meta.clone(), agent.items.len()));
    }

    /// One page of the transcript. `before` is a cursor; empty is the newest page. Returns
    /// (events, older cursor, previews of earlier turns), or None when the cursor no longer exists.
    pub fn page_history(&self, before: &str) -> Option<(Vec<Value>, Option<String>, Vec<Value>)> {
        let (records, older, previews, first, images) =
            self.history_index.page(&self.dir, before)?;
        Some((
            history_from(&self.dir, records, first, images),
            older,
            previews,
        ))
    }

    /// The messages the person sent in one page, for the input's ↑ history.
    pub fn page_sent(&self, before: &str) -> Option<(Vec<String>, Option<String>)> {
        self.history_index.page_sent(&self.dir, before)
    }

    /// The agent appends to its items before writing the assistant record. Only the latter is visible to history.
    fn reply_written(&self, start: u64, size: u64) -> bool {
        if size <= start {
            return false;
        }
        let Ok(mut file) = fs::File::open(self.dir.join("log").join("journal.jsonl")) else {
            return false;
        };
        if file.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut reader = BufReader::new(file.take(size - start));
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&line)
                        && value["kind"] == "assistant"
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// A history page paired with the reply still streaming and the event cursor, retried across the handoff from
    /// the live buffer to the journal so a page opening mid-reply neither loses nor duplicates text.
    pub fn opening_history(&self, recent: bool) -> Option<Value> {
        for _ in 0..3 {
            let size = self.journal_size();
            let page = if recent {
                let (history, older, previews) = self.page_history("")?;
                json!({"history": history, "older": older, "previews": previews})
            } else {
                json!({"history": history(&self.dir)})
            };
            let (said, start, seq) = {
                let inner = lock(&self.inner);
                (inner.said.clone(), inner.reply_start, inner.seq)
            };
            let said = if !said.is_empty() && self.reply_written(start, size) {
                String::new()
            } else {
                said
            };
            if size == self.journal_size() {
                let mut out = page;
                if let Some(map) = out.as_object_mut() {
                    map.insert("said".into(), json!(said));
                    map.insert("seq".into(), json!(seq));
                }
                return Some(out);
            }
        }
        None
    }

    #[allow(dead_code)]
    pub fn open(session_dir: &Path, cwd: &Path) -> Result<Arc<Controller>> {
        Self::open_with_questions(session_dir, cwd, false)
    }

    /// Open a session controller; `user_input` installs the interactive `request_user_input` tool.
    pub fn open_with_questions(
        session_dir: &Path,
        cwd: &Path,
        user_input: bool,
    ) -> Result<Arc<Controller>> {
        let mut agent = Agent::open(session_dir).map_err(|e| {
            ControlError::detailed("The session could not be opened.", e.to_string())
        })?;
        agent.log_to_stderr = false;
        let resumed = agent.start().map_err(ControlError::new)?;
        let fresh = !resumed || agent.items.is_empty();
        agent.hooks = Some(SessionHooks::attach(session_dir, cwd));
        let inbox = std::sync::Arc::new(Mutex::new(crate::agent::Inbox::new()));
        let weak: std::sync::Arc<std::sync::OnceLock<std::sync::Weak<Controller>>> =
            std::sync::Arc::new(std::sync::OnceLock::new());
        let changed = {
            let weak = std::sync::Arc::clone(&weak);
            Some(std::sync::Arc::new(move || {
                if let Some(c) = weak.get().and_then(|w| w.upgrade()) {
                    let questions = c.questions.snapshot();
                    c.emit(json!({"type": "questions_changed", "questions": questions}));
                }
            }) as crate::questions::Changed)
        };
        let send = if user_input {
            let inbox = std::sync::Arc::clone(&inbox);
            Some(std::sync::Arc::new(move |text: String| {
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_quiet(text);
                Ok(())
            }) as crate::questions::SendText)
        } else {
            None
        };
        let questions = crate::questions::Questions::new(changed, send);
        if user_input {
            agent.user_input = Some(std::sync::Arc::clone(&questions));
            agent.load_prompt();
        }
        // The folder the commands run in, which is what the snapshots are of.
        let workdir = agent
            .cfg
            .text("workdir")
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd.to_path_buf());
        let controller = Arc::new(Controller {
            dir: session_dir.to_path_buf(),
            cwd: cwd.to_path_buf(),
            history_index: HistoryIndex::new(),
            snaps: SnapCell(std::sync::Arc::new(Mutex::new(
                crate::snapshots::Snapshots::new(session_dir, &workdir),
            ))),
            agent: AgentCell(Mutex::new(agent)),
            inbox,
            questions,
            suggestions: crate::suggestions::Suggestions::new(
                session_dir.join(".state").join("suggestion.json"),
            ),
            inner: Mutex::new(Inner {
                state: State {
                    busy: false,
                    stopping: false,
                    retry: None,
                    transport_notice: None,
                    elsewhere: false,
                    queued: vec![],
                    waiting: vec![],
                    pending: Map::new(),
                    asked_at: 0.0,
                    elsewhere_since: None,
                    steer_off: false,
                    suggestion_turn: None,
                    chat_effort: None,
                },
                buffer: VecDeque::with_capacity(BUFFER_MAX),
                seq: 0,
                doing: None,
                listeners: vec![],
                queued: vec![],
                waiting: vec![],
                deferred: vec![],
                pending: Map::new(),
                journal_size: 0,
                closed: false,
                titling: false,
                said: String::new(),
                said_at: 0,
                reply_start: 0,
                said_kept: false,
                turn_tools: 0,
                interrupted_event: None,
                fresh,
                view: None,
            }),
            tail_stop: Mutex::new(None),
            worker: Mutex::new(None),
            last_snap: Mutex::new(None),
            watch_history: std::sync::atomic::AtomicBool::new(true),
        });
        lock(&controller.inner).journal_size = controller.journal_size();
        controller.remember_view(&controller.agent.0.lock().unwrap_or_else(|e| e.into_inner()));
        sweep_old_queue_pictures(session_dir);
        // The watcher holds a weak reference: while any interface (or a turn) keeps the controller, the
        // thread follows the session; once the last strong reference goes, it stops by itself instead of
        // keeping the parsed transcript and agent state alive for the rest of the process.
        let _ = weak.set(Arc::downgrade(&controller));
        let watcher = Arc::downgrade(&controller);
        std::thread::spawn(move || watch(watcher));
        Ok(controller)
    }

    // ---- what listeners get ----------------------------------------------------------------------------------- //

    pub fn emit(&self, event: Value) {
        let mut inner = lock(&self.inner);
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if kind == "turn_end" {
            let status = event.get("status").cloned().unwrap_or(Value::Null);
            // A finished answer is the only point a suggestion is worth paying for.
            let finished = matches!(status.as_str(), Some("replied" | "done"));
            inner.state.suggestion_turn = finished.then(home::uuid4_hex);
            let marker = json!({"outcome": status, "time": home::now(),
                                "summary": event.get("summary").map(export::pystr).unwrap_or_default().chars().take(300).collect::<String>()});
            // An optional inbox marker must not make an otherwise completed turn fail.
            let _ = atomic_write_json(&self.dir.join(".state").join("workbench.json"), &marker);
        }
        if kind == "retry" {
            inner.state.retry = Some(event.clone());
        } else if matches!(
            kind.as_str(),
            "model_call"
                | "text"
                | "reasoning"
                | "tool_start"
                | "retry_end"
                | "turn_end"
                | "transport_fallback"
        ) {
            inner.state.retry = None;
        }
        inner.doing = doing(&event, inner.doing.as_ref());
        if kind == "transport_fallback" {
            inner.state.transport_notice = Some(event.clone());
        } else if matches!(kind.as_str(), "model_call" | "turn_end") {
            inner.state.transport_notice = None;
        }
        if kind == "text" {
            if let Some(delta) = event["delta"].as_str() {
                inner.said.push_str(delta);
            }
        } else if kind == "turn_end" {
            inner.said.clear();
        }
        inner.seq += 1;
        let mut event = event;
        if let Some(map) = event.as_object_mut() {
            map.insert("seq".into(), json!(inner.seq));
        }
        if inner.buffer.len() == BUFFER_MAX {
            inner.buffer.pop_front();
        }
        inner.buffer.push_back(event.clone());
        inner.state.queued = inner.queued.clone();
        inner.state.waiting = inner.waiting.clone();
        inner.state.pending = inner.pending.clone();
        // An interface that went away must not stop the turn, and its listener goes with it.
        inner.listeners.retain(|l| l.send(event.clone()).is_ok());
    }

    /// Events emitted after *last_seq* when still in the ring buffer, or None if the gap is too old.
    pub fn replay_after(&self, last_seq: i64) -> Option<Vec<Value>> {
        let inner = lock(&self.inner);
        if last_seq < 0 || last_seq > inner.seq {
            return None;
        }
        if last_seq == inner.seq {
            return Some(vec![]);
        }
        if inner.buffer.is_empty() || inner.buffer[0]["seq"].as_i64().unwrap_or(0) > last_seq + 1 {
            return None;
        }
        Some(
            inner
                .buffer
                .iter()
                .filter(|ev| ev["seq"].as_i64().unwrap_or(0) > last_seq)
                .cloned()
                .collect(),
        )
    }

    /// Registers a listener for the events emitted from now on; returns its channel and the current sequence.
    /// Lets the watcher report another process's turn with state only (no full history payload).
    #[cfg(feature = "gui")]
    pub fn skip_watch_history(&self) {
        self.watch_history
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn listen(&self) -> (std::sync::mpsc::Receiver<Value>, i64) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut inner = lock(&self.inner);
        inner.listeners.push(tx);
        (rx, inner.seq)
    }

    pub fn busy(&self) -> bool {
        lock(&self.inner).state.busy
    }

    pub fn seq(&self) -> i64 {
        lock(&self.inner).seq
    }

    pub fn set_seq(&self, seq: i64) {
        lock(&self.inner).seq = seq;
    }

    /// A turn running, or messages queued behind it: cannot be swapped out for an update.
    pub fn has_work(&self) -> bool {
        let inner = lock(&self.inner);
        inner.state.busy || !inner.state.queued.is_empty() || !inner.state.waiting.is_empty()
    }

    pub fn elsewhere(&self) -> bool {
        lock(&self.inner).state.elsewhere
    }

    pub fn since(&self) -> Option<f64> {
        let inner = lock(&self.inner);
        if inner.state.busy {
            Some(inner.state.asked_at)
        } else if inner.state.elsewhere {
            inner.state.elsewhere_since
        } else {
            None
        }
    }

    pub fn doing(&self) -> Option<Value> {
        lock(&self.inner).doing.clone()
    }

    pub fn agent_meta(&self) -> Value {
        Value::Object(self.view().1)
    }

    pub fn closed(&self) -> bool {
        lock(&self.inner).closed
    }

    /// Stops the watcher and releases what this controller held for an interface: its listeners and the
    /// event ring buffer. Without it the watcher thread keeps an `Arc<Controller>` alive for good, and
    /// with it the whole parsed transcript of a session the window has already left.
    pub fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.closed = true;
        inner.listeners.clear();
        inner.buffer.clear();
        inner.buffer.shrink_to_fit();
        inner.state.queued.clear();
        inner.state.waiting.clear();
        inner.state.pending.clear();
    }

    pub fn workdir(&self) -> PathBuf {
        self.view()
            .0
            .text("workdir")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.cwd.clone())
    }

    pub fn project(&self) -> Option<String> {
        let info = session::info(&self.dir)?;
        info.data
            .get("project")
            .or_else(|| info.data.get("cwd"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    pub fn asked_at(&self) -> f64 {
        lock(&self.inner).state.asked_at
    }

    /// What `state()` shows of the agent: what was last recorded (the turn's own thread reads the agent itself).
    fn view(&self) -> (Config, Map<String, Value>, usize) {
        let running = RUNNING.with(|r| r.get());
        if !running.is_null() {
            // SAFETY: as in `agent_view`.
            let agent = unsafe { &*running };
            return (agent.cfg.clone(), agent.meta.clone(), agent.items.len());
        }
        let cached = lock(&self.inner).view.clone();
        match cached {
            Some(view) => view,
            None => self.agent_view(),
        }
    }

    pub fn state(&self) -> Value {
        // Why undo is off, as the store has it now: a checkpoint that failed turns it off for the session.
        // A background diff or the checkpoint of a starting turn can hold the snapshot lock for as long as git
        // runs; state() must stay instant for listeners and the GUI, so it only reads what is free right now.
        let undo_off = self
            .snaps
            .0
            .try_lock()
            .ok()
            .and_then(|snaps| snaps.disabled.clone());
        let (cfg, meta, items) = self.view();
        let info = session::info(&self.dir);
        let state = lock(&self.inner).state.clone();
        let meta_map = meta.clone();
        let meta = Value::Object(meta);
        let auth_kind = meta["auth"].as_str().unwrap_or_default().to_string();
        let model = cfg.get("model").clone();
        let pending_model = state.pending.get("model").cloned().unwrap_or(model.clone());
        json!({
            "id": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            "title": info.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
            "cwd": self.cwd.display().to_string(),
            "busy": state.busy,
            "project": info.as_ref().and_then(|s| s.data.get("project").or_else(|| s.data.get("cwd")).cloned()).unwrap_or(Value::Null),
            "stopping": state.stopping,
            "retry": state.retry, "transport_notice": state.transport_notice,
            "elsewhere": state.elsewhere && !state.busy,
            "pinned": info.as_ref().is_some_and(|s| truthy(s.data.get("pinned").unwrap_or(&Value::Null))),
            "archived": info.as_ref().is_some_and(|s| truthy(s.data.get("archived").unwrap_or(&Value::Null))),
            "image_max_bytes": crate::attachments::budget(&cfg),
            "model": model,
            "reasoning_effort": state.chat_effort.clone().map(Value::String).unwrap_or_else(|| cfg.get("reasoning_effort").clone()),
            "turn_effort": cfg.get("reasoning_effort"),
            "efforts": model_efforts(&cfg, pending_model.as_str()),
            "compaction": cfg.get("compaction"),
            "progress_updates": cfg.get("progress_updates") == &Value::Bool(true),
            "next_question": cfg.get("next_question") == &Value::Bool(true),
            "request_user_input": cfg.flag("request_user_input", true),
            "suggestion_turn": state.suggestion_turn.clone().map(Value::String).unwrap_or(Value::Null),
            "provider": cfg.text_or("provider", "openai-responses"),
            "models_scope": models_scope(&cfg),
            "connection": cfg.text_or("connection_id", "current"),
            "account": self.account(&cfg, &auth_kind),
            "service": service_text(&cfg.0, &auth_kind),
            "context_tokens": meta["last_context_tokens"].as_i64().unwrap_or(0),
            "context_window": cfg.get("context_window"),
            "context_share": context_share(&cfg, &meta_map),
            "cost": cost_text(&meta_map, false),
            "model_calls": meta["model_calls"].clone(),
            "since": if state.busy { json!(state.asked_at) } else if state.elsewhere { state.elsewhere_since.map(|s| json!(s)).unwrap_or(Value::Null) } else { Value::Null },
            "steer": cfg.steer_available(true, state.steer_off),
            "commands": meta["bash_calls"].clone(),
            "items": items,
            "undo_off": undo_off,
            "queued": state.queued, "queued_messages": state.waiting, "pending": state.pending,
            "questions": self.questions.snapshot(),
        })
    }

    pub fn answer_questions(
        &self,
        request_id: &str,
        answers: Option<Vec<String>>,
    ) -> Result<Value> {
        if lock(&self.inner).state.stopping {
            return Err(ControlError::new("This turn is stopping."));
        }
        self.questions
            .answer(request_id, answers)
            .map_err(ControlError::new)
    }

    fn account(&self, cfg: &Config, auth_kind: &str) -> String {
        let text = plan_text(cfg, auth_kind);
        if settings::credentials_problem(cfg).is_none()
            && (text.starts_with("Not signed in")
                || text.ends_with("no API key")
                || text.ends_with("--api-key-env names one"))
        {
            return format!(
                "Using {}",
                cfg.text_or("api_base", "the configured service")
            );
        }
        text.replace("/login, or set", "sign in under Settings, or set")
            .replace(
                "no key: handfree login anthropic",
                "no key: add one under Settings",
            )
    }

    // ---- another process at work on this session -------------------------------------------------------------- //

    fn journal_size(&self) -> u64 {
        fs::metadata(self.dir.join("log").join("journal.jsonl"))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    /// Whether another Freehand process runs a turn of this session now: it holds the session's lock.
    /// *busy* is what the caller knows of this process's own turn, read from the guard it already holds: the
    /// mutex is not re-entrant, so it is never taken here (the Python reads its own `self.busy`).
    pub fn locked_elsewhere(&self, busy: bool) -> bool {
        if busy {
            return false;
        }
        // The lock is held only while a call is in flight and released again at once.
        let got = home::FileLock::acquire(&self.dir.join(".state").join("session.lock"), false);
        match got {
            Ok(Some(lock)) => {
                drop(lock);
                false
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// What this process wrote to the journal is not another's work.
    fn mine(&self) {
        let size = self.journal_size();
        lock(&self.inner).journal_size = size;
    }

    /// Follow another process's turn: when the journal grows while nothing runs here, the page gets the session
    /// again as it now is ("external"), with whether that turn still runs; once it ends, this agent takes up its
    /// transcript, so the next message here goes on from it.
    /// One pass of the watcher: sleeps `WATCH_EVERY`, then reports an external turn if there is one.
    fn watch_once(self: &Arc<Self>) {
        if self.closed() {
            return;
        }
        if self.busy() {
            return;
        }
        let size = self.journal_size();
        let (known, was) = {
            let inner = lock(&self.inner);
            (inner.journal_size, inner.state.elsewhere)
        };
        if size == known && !was {
            return;
        }
        let now = self.locked_elsewhere(self.busy());
        if size == known && now == was {
            return;
        }
        if self.busy() || self.closed() {
            return;
        }
        // A line half written as it was read is looked at again next time.
        let with_history = self.watch_history.load(std::sync::atomic::Ordering::SeqCst);
        let shown = if with_history {
            history(&self.dir)
        } else {
            Vec::new()
        };
        // Another process's turn is taken up before this controller's lock, never under it: a turn holds the
        // agent for as long as it runs and its observer asks for this lock.
        let empty = if now {
            false
        } else {
            let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            agent.sync();
            agent.items.is_empty()
        };
        {
            let mut inner = lock(&self.inner);
            if inner.state.busy || inner.closed {
                return;
            }
            inner.journal_size = size;
            inner.state.elsewhere = now;
            if !now {
                inner.fresh = inner.fresh && empty;
            }
            let asks: Vec<&Value> = shown
                .iter()
                .filter(|e| e["type"] == "user" && !truthy(&e["queued"]))
                .collect();
            inner.state.elsewhere_since = if now {
                Some(
                    asks.last()
                        .and_then(|e| e["at"].as_f64())
                        .unwrap_or_else(home::now),
                )
            } else {
                None
            };
        }
        self.emit(json!({"type": "external", "state": self.state(), "history": shown, "done": was && !now, "light": !with_history}));
    }

    // ---- the agent's events ----------------------------------------------------------------------------------- //

    fn observe(self: &Arc<Self>, kind: &str, data: &Value) {
        match kind {
            "transport_fallback" => {
                lock(&self.inner).state.steer_off = true;
                lock(&self.inner).said.clear(); // the fallback streams the whole reply again
                self.emit(json!({"type": "transport_fallback", "detail": data["detail"]}));
            }
            "model_call" => {
                let start = self.journal_size();
                {
                    let mut inner = lock(&self.inner);
                    inner.said.clear();
                    inner.said_at = self.agent_items();
                    inner.reply_start = start;
                }
                self.emit(json!({"type": "model_call", "turn": data["turn"]}));
            }
            "stream" => {
                if lock(&self.inner).state.retry.is_some() {
                    self.emit(json!({"type": "retry_end"}));
                }
                match data["event"].as_str().unwrap_or_default() {
                    "response.output_text.delta" => {
                        let delta = data["data"]["delta"].as_str().unwrap_or_default();
                        self.emit(json!({"type": "text", "delta": delta}));
                    }
                    "response.reasoning_summary_text.delta" => self.emit(json!({"type": "reasoning", "delta": data["data"]["delta"]})),
                    "response.output_item.done" | "response.completed" | "response.reasoning_summary_part.done" => self.emit(json!({"type": "block_end"})),
                    _ => {}
                }
            }
            "tool_start" => {
                lock(&self.inner).turn_tools += 1;
                self.emit(json!({"type": "tool_start", "name": data["name"], "args": data["args"]}));
                if data["name"] == "bash" {
                    self.follow_output();
                }
            }
            "tool_end" => {
                if let Some(stop) = lock(&self.tail_stop).take() {
                    *lock(&stop.0) = true;
                    stop.1.notify_all();
                }
                let result = data["result"].as_str().map(str::to_string).unwrap_or_else(|| export::pystr(&data["result"]));
                if data["name"] == "request_user_input" {
                    let (label, detail) = crate::questions::receipt(&result);
                    let output = if detail.is_empty() { label } else { format!("{label} · {detail}") };
                    let answers: Vec<Value> = crate::questions::answered(&result)
                        .into_iter()
                        .map(|(q, a)| json!({"question": q, "answer": a}))
                        .collect();
                    self.emit(json!({
                        "type": "tool_end", "name": data["name"], "output": output, "ok": true, "status": "",
                        "answers": answers, "request": crate::questions::pending_id(&result),
                    }));
                    return;
                }
                let (output, ok, status) = if data["name"] == "bash" { bash_parts(&result) } else { (result, true, String::new()) };
                self.emit(json!({"type": "tool_end", "name": data["name"], "output": clip(&output, OUTPUT_MAX), "ok": ok, "status": status}));
            }
            "compaction_start" => self.emit(json!({"type": kind})),
            "compaction" | "compaction_failed" => self.emit(json!({"type": "compaction", "note": export::compaction_note(data), "state": self.state()})),
            "transcript_edit" => self.emit({
                let mut event = edit_event(data, data["when"] == "between turns");
                event["state"] = self.state();
                event
            }),
            "retry" => {
                lock(&self.inner).said.clear(); // the call streams the whole reply again
                let mut event = data.clone();
                if let Some(map) = event.as_object_mut() {
                    map.insert("type".into(), json!("retry"));
                }
                self.emit(event);
            }
            "delivered" => {
                // A queued message the model took (steered into a response, or delivered at the next step):
                // the UI removes it from the queued list; the history poll shows it in the conversation.
                let mut event = data.clone();
                if let Some(map) = event.as_object_mut() {
                    map.insert("type".into(), json!("delivered"));
                }
                self.emit(event);
            }
            _ => {}
        }
    }

    /// While a command runs, pass on what it prints. The runtime writes a command's output to a file of its own
    /// as it comes; that file is read here, so the runtime does not have to know anybody is watching.
    fn follow_output(self: &Arc<Self>) {
        let out_dir = self.dir.join("log").join("outputs");
        let before: std::collections::HashSet<String> = fs::read_dir(&out_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        *lock(&self.tail_stop) = Some(Arc::clone(&stop));
        let me = Arc::clone(self);
        std::thread::spawn(move || {
            let mut path: Option<PathBuf> = None;
            let mut sent = 0usize;
            let mut skipped = false;
            let mut pos = 0u64;
            let mut raw_left: Vec<u8> = vec![];
            loop {
                let done = {
                    let (flag, cond) = &*stop;
                    let guard = lock(flag);
                    let (guard, _) = cond
                        .wait_timeout(guard, TAIL_EVERY)
                        .unwrap_or_else(|e| e.into_inner());
                    *guard
                };
                if path.is_none() {
                    let mut new: Vec<String> = fs::read_dir(&out_dir)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| !before.contains(n))
                        .collect();
                    new.sort();
                    path = new.last().map(|n| out_dir.join(n));
                }
                if let Some(file) = &path {
                    let mut raw = vec![];
                    if let Ok(mut f) = fs::File::open(file) {
                        use std::io::{Read, Seek, SeekFrom};
                        if f.seek(SeekFrom::Start(pos)).is_ok() {
                            let mut buf = vec![0u8; OUTPUT_MAX * 4];
                            if let Ok(n) = f.read(&mut buf) {
                                raw = buf[..n].to_vec();
                                pos += n as u64;
                            }
                        }
                    }
                    raw_left.extend_from_slice(&raw);
                    let text = match std::str::from_utf8(&raw_left) {
                        Ok(t) => {
                            let t = t.to_string();
                            raw_left.clear();
                            t
                        }
                        Err(e) if e.error_len().is_none() => {
                            let t =
                                String::from_utf8_lossy(&raw_left[..e.valid_up_to()]).into_owned();
                            raw_left.drain(..e.valid_up_to());
                            t
                        }
                        Err(_) => {
                            let t = String::from_utf8_lossy(&raw_left).into_owned();
                            raw_left.clear();
                            t
                        }
                    };
                    let text = if !skipped {
                        match text.split_once('\n') {
                            Some((_, rest)) => {
                                skipped = true; // the file's first line is the command itself
                                rest.to_string()
                            }
                            None => String::new(),
                        }
                    } else {
                        text
                    };
                    if !text.is_empty() && !done {
                        sent += text.chars().count();
                        me.emit(json!({"type": "tool_output", "delta": text}));
                    }
                }
                if done || sent >= OUTPUT_MAX {
                    return;
                }
            }
        });
    }

    // ---- turns ------------------------------------------------------------------------------------------------ //

    /// Start a turn, or defer a separate turn until the running one finishes ("started" or "queued").
    /// What the session's current model accepts, for a page that wants to say so before sending.
    pub fn capabilities(&self) -> crate::capabilities::ModelCapabilities {
        self.agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities()
    }

    pub fn send(
        self: &Arc<Self>,
        text: &str,
        images: Vec<(String, Vec<u8>)>,
        mode: &str,
    ) -> Result<&'static str> {
        if !matches!(mode, "steer" | "queue") {
            return Err(ControlError::new("Message mode must be steer or queue."));
        }
        let mut text = text.trim().to_string();
        if text.is_empty() && images.is_empty() {
            return Err(ControlError::new("The message is empty."));
        }
        if text.is_empty() {
            text = "(see the image)".into();
        }
        let count = images.len();
        // Read before `inner` is taken: the turn holds the agent for as long as it runs and its observer
        // takes `inner`, so a thread holding `inner` and waiting for the agent would wait for the observer.
        let (view_cfg, _, _) = self.view();
        let problem = settings::credentials_problem(&view_cfg);
        let mut images = Some(images);
        let queued = {
            let mut inner = lock(&self.inner);
            if inner.state.busy {
                let attachments: Vec<Value> = images
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|(name, data)| {
                        let picture = store_image(&self.dir.join(".state").join("queue"), data)?
                            .file_name()?
                            .to_string_lossy()
                            .into_owned();
                        Some(json!({"name": name, "picture": picture}))
                    })
                    .collect();
                inner.queued.push(text.clone());
                let mut entry = json!({"id": home::uuid4_hex(), "text": text, "mode": mode, "images": attachments});
                // A steer goes into the running response when one can take it; whatever cannot waits for the next
                // step, as does everything queued outright.
                if mode == "queue" {
                    let model = inner
                        .pending
                        .get("model")
                        .cloned()
                        .unwrap_or_else(|| view_cfg.get("model").clone());
                    let connection = inner
                        .pending
                        .get("connection")
                        .cloned()
                        .unwrap_or_else(|| view_cfg.get("connection_id").clone())
                        .as_str()
                        .map(str::to_string)
                        .filter(|c| !c.is_empty() && c != "null")
                        .unwrap_or_else(|| "current".to_string());
                    entry["model"] = model.clone();
                    entry["connection"] = json!(connection);
                    let offered = model_efforts(&view_cfg, model.as_str());
                    if !offered.is_empty() {
                        entry["efforts"] = json!(offered);
                        let effort = inner
                            .pending
                            .get("reasoning_effort")
                            .and_then(Value::as_str)
                            .or(inner.state.chat_effort.as_deref())
                            .or_else(|| view_cfg.text("reasoning_effort"))
                            .unwrap_or("high");
                        entry["reasoning_effort"] = json!(fit_effort(effort, &offered));
                    }
                    inner
                        .deferred
                        .push((text.clone(), images.take().unwrap_or_default()));
                }
                inner.waiting.push(entry);
                inner.state.queued = inner.queued.clone();
                inner.state.waiting = inner.waiting.clone();
                true
            } else {
                if self.locked_elsewhere(false) {
                    inner.state.elsewhere = true;
                    return Err(ControlError::new(
                        "The model is working on this session in another Freehand window or terminal. Your message stays in the input: send it once that turn is done.",
                    ));
                }
                if let Some(problem) = problem {
                    return Err(ControlError::new(problem));
                }
                crate::cancel::clear();
                inner.state.stopping = false;
                inner.state.busy = true;
                inner.state.asked_at = home::now();
                false
            }
        };
        if queued {
            if mode == "steer" {
                // The inbox carries the images' own bytes; the agent writes them with the session and builds
                // the parts when it delivers the message at the next step (as a message typed in the terminal
                // is delivered), so a message the turn never takes leaves no file behind.
                self.inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(text.clone(), images.take().unwrap_or_default());
            }
            self.emit(json!({"type": "queue_changed", "state": self.state()}));
            return Ok("queued");
        }
        self.emit(json!({"type": "user", "text": text, "images": count, "n": self.asked_count()}));
        let me = Arc::clone(self);
        let handle = std::thread::spawn(move || me.work(text, images.unwrap_or_default()));
        *lock(&self.worker) = Some(handle);
        Ok("started")
    }

    /// A queued message may choose its own reasoning effort for the turn it becomes.
    pub fn set_queue_effort(&self, queue_id: &str, effort: &str) -> Result<()> {
        let (cfg, _, _) = self.view();
        let mut inner = lock(&self.inner);
        let Some(index) = inner
            .waiting
            .iter()
            .position(|e| e["id"].as_str() == Some(queue_id) && e["mode"].as_str() == Some("queue"))
        else {
            return Err(ControlError::new(
                "This message is no longer waiting for a separate turn.",
            ));
        };
        let model = inner.waiting[index]
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        let offered = model_efforts(&cfg, model.as_deref());
        if !offered.iter().any(|e| e == effort) {
            return Err(ControlError::new(
                "Choose a reasoning effort supported by this model.",
            ));
        }
        inner.waiting[index]["reasoning_effort"] = json!(effort);
        inner.state.waiting = inner.waiting.clone();
        drop(inner);
        self.emit(json!({"type": "queue_changed", "state": self.state()}));
        Ok(())
    }

    pub fn unqueue(&self, text: &str, queue_id: &str) -> Result<()> {
        let mut inner = lock(&self.inner);
        let entry = if queue_id.is_empty() {
            None
        } else {
            inner.waiting.iter().find(|e| e["id"] == queue_id).cloned()
        };
        if !queue_id.is_empty() && entry.is_none() {
            return Err(ControlError::new("The model has read it already."));
        }
        let text = entry
            .as_ref()
            .map(|e| e["text"].as_str().unwrap_or_default().to_string())
            .unwrap_or_else(|| text.to_string());
        let mode = entry
            .as_ref()
            .and_then(|e| e["mode"].as_str())
            .unwrap_or("queue")
            .to_string();
        if mode == "steer" {
            // The running response may already have it; the inbox knows whether it can still be taken back.
            drop(inner);
            if !self
                .inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unqueue(&text)
            {
                return Err(ControlError::new("The model has read it already."));
            }
            inner = lock(&self.inner);
        } else {
            // The newest follow-up with this text, which with an ID is the one the page named.
            let index = inner.deferred.iter().rposition(|(t, _)| t == &text);
            let Some(index) = index else {
                return Err(ControlError::new("The model has read it already."));
            };
            inner.deferred.remove(index);
        }
        if let Some(at) = inner.queued.iter().position(|q| *q == text) {
            inner.queued.remove(at);
        }
        let removed = if queue_id.is_empty() {
            inner
                .waiting
                .iter()
                .rposition(|e| e["text"] == text.as_str())
                .map(|i| inner.waiting.remove(i))
        } else {
            inner
                .waiting
                .iter()
                .position(|e| e["id"].as_str() == Some(queue_id))
                .map(|i| inner.waiting.remove(i))
        };
        inner.state.queued = inner.queued.clone();
        inner.state.waiting = inner.waiting.clone();
        if let Some(entry) = &removed {
            remove_queue_pictures(&self.dir, std::slice::from_ref(entry));
        }
        // `state()` takes `inner` itself, so it must run after this lock is let go.
        drop(inner);
        let event = json!({"type": "unqueued", "text": text, "queue_id": removed.as_ref().map(|e| e["id"].clone()).unwrap_or(Value::Null), "state": self.state()});
        self.emit(event);
        Ok(())
    }

    /// The messages the person sent as turns (not the ones delivered mid-turn), oldest first.
    pub fn asked(&self) -> Vec<Value> {
        timeline(&self.dir)
            .into_iter()
            .filter_map(|e| match e {
                Entry::User {
                    text,
                    queued: false,
                    images,
                    at,
                } => Some(json!({"text": text, "images": images, "ts": at})),
                _ => None,
            })
            .collect()
    }

    /// How many messages the person sent as turns, without rebuilding the timeline.
    pub fn asked_count(&self) -> usize {
        crate::export::asked_count(&self.dir)
    }

    /// The next-question suggestion for a completed turn: one request at most, cached per turn.
    pub fn suggest(&self, turn: &str, cancel: bool) -> Result<Value> {
        if cancel {
            self.suggestions
                .cancel(if turn.is_empty() { None } else { Some(turn) });
            return Ok(json!({"turn": turn, "status": "cancelled", "text": ""}));
        }
        let (cfg, _, _) = self.view();
        if !cfg.flag("next_question", false) {
            return Ok(json!({"turn": turn, "status": "disabled", "text": ""}));
        }
        let current = lock(&self.inner)
            .state
            .suggestion_turn
            .clone()
            .unwrap_or_default();
        if turn.is_empty() || turn != current {
            // A late request for a turn the conversation has left: nothing to predict from.
            return Ok(json!({"turn": turn, "status": "cancelled", "text": ""}));
        }
        let entries = crate::export::timeline(&self.dir);
        Ok(self.suggestions.request(turn, &cfg, &entries))
    }

    /// `!command`: run in the person's shell, in the working directory; the model gets the output with the next
    /// message unless `share` is off. The page's stop (Esc) ends it and everything it started.
    pub fn shell(self: &Arc<Self>, command: &str, mut share: bool) -> Result<Value> {
        let command = command.trim().to_string();
        if command.is_empty() {
            return Err(ControlError::new("There is no command."));
        }
        // The cached view, not the agent: a running turn holds the agent for as long as it runs.
        let (cfg, _, _) = self.view();
        let shell = crate::platform::shell(cfg.text("shell")).map_err(ControlError::new)?;
        self.emit(json!({"type": "shell_start", "command": command}));
        let outfile = self.dir.join(".state").join("shell.out");
        if let Some(parent) = outfile.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let out = std::fs::File::create(&outfile)
            .map_err(|e| ControlError::new(format!("the command could not run: {e}")))?;
        let mut runner = std::process::Command::new(&shell.program);
        runner
            .args(&shell.args)
            .arg(&command)
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(
                out.try_clone()
                    .map_err(|e| ControlError::new(e.to_string()))?,
            )
            .stderr(out);
        // Its own process group: stopping it stops what it started too.
        crate::platform::detach_process_group(&mut runner);
        let mut child = runner
            .spawn()
            .map_err(|e| ControlError::new(format!("the command could not run: {e}")))?;
        crate::platform::contain(&child);
        let mut stopped = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    crate::platform::release_tree(&child);
                    break status;
                }
                Ok(None) => {}
                Err(e) => {
                    crate::platform::kill_tree(&child);
                    let _ = child.wait();
                    return Err(ControlError::new(format!(
                        "the command could not be watched: {e}"
                    )));
                }
            }
            if crate::cancel::requested() {
                crate::platform::kill_tree(&child);
                stopped = true;
                let status = child.wait().map_err(|e| ControlError::new(e.to_string()))?;
                crate::platform::release_tree(&child);
                break status;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let rc = crate::platform::exit_code(status);
        let mut text = std::fs::read(&outfile)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        if stopped {
            text.push_str("\n[stopped]");
        }
        let max = cfg
            .number("tool_output_max_chars")
            .map_or(40000, |n| n as i64)
            .max(0) as usize;
        let output = crate::agent::transcript::truncate_middle(&text, max, None)
            .trim_end_matches('\n')
            .to_string();
        if share {
            let shared = format!(
                "I ran this command myself:\n$ {command}\n{}\n[exit {rc}]",
                output.trim_end()
            );
            if lock(&self.inner).state.busy {
                // It waits for the next step: a command's output is never steered into a running answer.
                self.inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_quiet(shared);
            } else {
                let mut agent = lock(&self.agent.0);
                match agent.add_user_context(&shared) {
                    Ok(()) => {
                        drop(agent);
                        self.mine();
                    }
                    Err(Stop::Busy(_)) => {
                        // Another window runs a turn of this session: its transcript is not this one's to write now.
                        drop(agent);
                        share = false;
                        lock(&self.inner).state.elsewhere = true;
                    }
                    Err(_) => {
                        drop(agent);
                    }
                }
            }
        }
        let event = json!({"type": "shell", "command": command, "rc": rc, "output": output, "shared": share});
        self.emit(event.clone());
        Ok(event)
    }
    fn work(self: Arc<Self>, text: String, images: Vec<(String, Vec<u8>)>) {
        let mut message = Some(text);
        let mut images = images;
        let mut effort: Option<String> = None;
        let mut early_problem: Option<String> = None;
        while let Some(text) = message.take() {
            if !self.turn_with_effort(&text, &images, effort.as_deref()) {
                break;
            }
            let (cfg, _, _) = self.view();
            if lock(&self.inner).state.stopping {
                break;
            }
            let (own, changed) = {
                let inner = lock(&self.inner);
                let own = next_model(&inner, &cfg);
                let changed = !inner.pending.is_empty() || own.is_some();
                (own, changed)
            };
            if changed {
                let problem = match own {
                    Some((model, connection)) => self.borrow_model(&model, &connection),
                    None => self.apply_pending(),
                };
                if let Some(problem) = problem {
                    early_problem = Some(problem);
                    break;
                }
            }
            let mut inner = lock(&self.inner);
            let next = inner.deferred.first().cloned();
            let Some((next_text, next_images)) = next else { break };
            inner.deferred.remove(0);
            let entry = inner
                .waiting
                .iter()
                .position(|e| e["text"] == next_text.as_str())
                .map(|i| inner.waiting.remove(i));
            if let Some(at) = inner.queued.iter().position(|q| *q == next_text) {
                inner.queued.remove(at);
            }
            inner.state.queued = inner.queued.clone();
            inner.state.waiting = inner.waiting.clone();
            if let Some(entry) = &entry {
                remove_queue_pictures(&self.dir, std::slice::from_ref(entry));
            }
            let next_effort = entry
                .as_ref()
                .and_then(|e| e.get("reasoning_effort"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let pics: Vec<Value> = next_images
                .iter()
                .filter_map(|(_, data)| image_part(data))
                .map(|p| p["image_url"].clone())
                .collect();
            let event = json!({"type": "user", "text": next_text, "images": next_images.len(),
                               "queue_id": entry.as_ref().map(|e| e["id"].clone()).unwrap_or(Value::Null),
                               "pics": pics, "n": self.asked_count()});
            drop(inner);
            if changed {
                self.emit(json!({"type": "queue_changed", "state": self.state()}));
            }
            self.emit(event);
            effort = next_effort;
            images = next_images;
            message = Some(next_text);
        }
        self.questions.finish_turn(true);
        self.questions.clear();
        if let Some(stop) = lock(&self.tail_stop).take() {
            *lock(&stop.0) = true;
            stop.1.notify_all();
        }
        let (stopped, returned) = {
            let mut inner = lock(&self.inner);
            let size = self.journal_size();
            inner.journal_size = size;
            inner.state.busy = false;
            inner.state.stopping = false;
            let returned: Vec<Value> = inner
                .deferred
                .iter()
                .map(|(t, imgs)| json!({"text": t, "images": imgs.len()}))
                .collect();
            let returned_images: Vec<Value> = inner
                .deferred
                .iter()
                .flat_map(|(_, imgs)| imgs.iter())
                .map(|(name, data)| json!({"name": name, "data": base64::engine::general_purpose::STANDARD.encode(data), "url": image_part(data).map(|p| p["image_url"].clone()).unwrap_or(Value::Null)}))
                .collect();
            remove_queue_pictures(&self.dir, &inner.waiting);
            inner.queued.clear();
            inner.waiting.clear();
            inner.deferred.clear();
            inner.state.queued.clear();
            inner.state.waiting.clear();
            let stopped = inner.interrupted_event.take();
            (stopped, (returned, returned_images))
        };
        if !returned.0.is_empty() {
            // A failed turn must not silently discard the follow-ups it never started.
            self.emit(json!({"type": "returned", "texts": returned.0.iter().map(|r| r["text"].clone()).collect::<Vec<_>>(), "images": returned.1}));
        }
        // The model or effort chosen while the turn ran is set now that it is over (what could not be, said).
        let problem = early_problem.or_else(|| self.apply_pending());
        {
            let agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            self.remember_view(&agent);
        }
        let state = self.state();
        if let Some(stopped) = stopped {
            let mut event = stopped;
            event["state"] = state.clone();
            self.emit(event);
        }
        let mut idle = json!({"type": "idle", "state": state});
        if let Some(problem) = problem {
            idle["problem"] = json!(problem);
        }
        self.emit(idle);
    }

    /// Takes the snapshot before a turn unless the person stopped it: waiting for the store (a background diff
    /// may still hold it) is checked against the stop flag every 20ms, so Stop does not wait for git.
    fn checkpoint_unless_stopped(&self, label: &str) -> Option<String> {
        use std::sync::TryLockError;
        loop {
            if crate::cancel::requested() {
                return None;
            }
            match self.snaps.0.try_lock() {
                Ok(mut snaps) => {
                    if crate::cancel::requested() {
                        return None;
                    }
                    return snaps.checkpoint(label);
                }
                Err(TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(TryLockError::Poisoned(e)) => {
                    let mut snaps = e.into_inner();
                    if crate::cancel::requested() {
                        return None;
                    }
                    return snaps.checkpoint(label);
                }
            }
        }
    }

    /// Wait until the latest background file snapshot has finished (before reading the snapshot index).
    fn wait_snapshot(&self) {
        let gate = self
            .last_snap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(gate) = gate {
            wait_gate(&gate);
        }
    }

    fn snapshot_commit(state: &Mutex<Option<Option<String>>>) -> Option<String> {
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .flatten()
    }

    /// A text-only reply finished before its background checkpoint: put its message record in order now (or fill
    /// its commit in later) and record the unchanged end boundary when the commit is known.
    fn finish_text_record(
        &self,
        entry: &Value,
        slot_state: &Mutex<Option<usize>>,
        commit_state: &Mutex<Option<Option<String>>>,
    ) {
        let commit = {
            let _inner = lock(&self.inner);
            let cs = commit_state.lock().unwrap_or_else(|e| e.into_inner());
            if cs.is_none() {
                let mut records = self.messages();
                let slot = records.len();
                *slot_state.lock().unwrap_or_else(|e| e.into_inner()) = Some(slot);
                records.push(entry.clone());
                self.save_messages(&records);
            }
            cs.clone().flatten()
        };
        if let Some(commit) = commit {
            let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
            let _ = snaps.finish(&commit, &commit);
        }
    }

    /// Runs one turn; returns whether another message may follow it.
    fn turn(self: &Arc<Self>, text: &str, images: &[(String, Vec<u8>)]) -> bool {
        let asked = text.to_string();
        // Turns run meanwhile by another Freehand on this session come first, and the record counts the items
        // after them.
        let at = {
            let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            agent.sync();
            agent.items.len()
        };
        let sent = home::now();
        lock(&self.inner).turn_tools = 0;
        let tools_before = self
            .agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .meta
            .get("tool_calls")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let label: String = export::splitlines(&asked)
            .first()
            .copied()
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
        let entry = json!({"items": at, "commit": Value::Null, "text": asked.chars().take(4000).collect::<String>(), "time": sent});
        let slot_state = std::sync::Arc::new(Mutex::new(None::<usize>));
        let commit_state = std::sync::Arc::new(Mutex::new(None::<Option<String>>));
        let gate: crate::agent::ToolsGate =
            std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let prev = self
            .last_snap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *self.last_snap.lock().unwrap_or_else(|e| e.into_inner()) = Some(gate.clone());
        {
            let me = Arc::clone(self);
            let gate_thread = gate.clone();
            let entry_thread = entry.clone();
            let slot_thread = slot_state.clone();
            let commit_thread = commit_state.clone();
            std::thread::spawn(move || {
                if let Some(prev) = prev {
                    wait_gate(&prev);
                }
                // Keep deletion from moving the folder while this background checkpoint writes to it.
                let _checkpoint = crate::session::checkpointing(&me.dir).ok();
                let commit = me.checkpoint_unless_stopped(&label);
                {
                    let _inner = lock(&me.inner);
                    let mut cs = commit_thread.lock().unwrap_or_else(|e| e.into_inner());
                    *cs = Some(commit.clone());
                    let mut records = me.messages();
                    let slot = slot_thread.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        let mut row = entry_thread.clone();
                        row["commit"] = commit.clone().map_or(Value::Null, Value::String);
                        records.push(row);
                        me.save_messages(&records);
                    } else if let Some(commit) = &commit
                        && let Some(at) = *slot
                        && at < records.len()
                        && records[at] == entry_thread
                    {
                        records[at]["commit"] = json!(commit);
                        me.save_messages(&records);
                    }
                }
                if let Some(commit) = &commit {
                    let snaps = me.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = snaps.finish(commit, commit);
                }
                mark_gate(&gate_thread);
            });
        }
        let caps = self
            .agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities();
        let mut parts = vec![];
        for (_, data) in images {
            let path = store_image(&self.dir, data);
            parts.push(caps.image_part(data, path.as_deref()));
        }
        let mut text = text.to_string();
        let fresh = lock(&self.inner).fresh;
        if fresh {
            let trusted = self
                .agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cfg
                .get("project_instructions")
                != &Value::Bool(false);
            let configured = self
                .agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cfg
                .text("shell")
                .map(str::to_string);
            text = session::context_block(&self.cwd, trusted, configured.as_deref()) + &text;
            lock(&self.inner).fresh = false;
        }
        let t0 = home::now();
        let result = {
            let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            // The controller answers for the turn's stop, and every agent call checks it.
            let me = Arc::clone(self);
            agent.set_inbox(self.inbox.clone());
            // Someone types into this page: a message can steer a running response.
            agent.steerable = true;
            agent.tools_gate = Some(gate.clone());
            agent.set_observer(Box::new(move |kind, data| me.observe(kind, data)));
            // The observer runs inside `submit`, on this thread, with the agent's lock held. The guard is declared
            // after the guard around `agent`, so it is dropped before that one: the pointer never outlives it.
            let _running = RunningAgent::set(&mut agent);
            // Run by `submit` while it still holds the session lock: saved after that, this could replace the turn
            // another window had started meanwhile. The part of a reply on screen when it was stopped stays in the
            // conversation, for the model too: what the person read and answers is what the model goes on from.
            let me_stop = Arc::clone(self);
            let mut stopped = move |agent: &mut Agent| {
                let (said, said_at) = {
                    let inner = lock(&me_stop.inner);
                    (inner.said.trim().to_string(), inner.said_at)
                };
                let cut = if agent.items.len() == said_at {
                    said
                } else {
                    String::new()
                };
                let kept = said_item(agent.provider, &cut).filter(|_| !cut.is_empty());
                if kept.is_some() {
                    agent.journal("assistant", json!({"text": cut}));
                }
                agent.interrupted();
                if let Some(item) = &kept {
                    agent.items.push(item.clone());
                    agent.save_transcript(true);
                    agent.save_meta();
                }
                lock(&me_stop.inner).said_kept = kept.is_some();
            };
            let outcome = agent.submit_with_images_after_stop(&text, &parts, Some(&mut stopped));
            agent.set_observer(Box::new(|_, _| {}));
            agent.tools_gate = None;
            outcome
        };
        match result {
            Ok(outcome) => {
                let tools_after = self
                    .agent
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .meta
                    .get("tool_calls")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if tools_after > tools_before {
                    // Listing what the turn changed needs a commit of the whole working tree, which on a large
                    // repository takes minutes; the turn is over and the answer is on screen, so it is reported
                    // afterwards rather than holding the turn (and its Stop button) open.
                    wait_gate(&gate);
                    let snap = Self::snapshot_commit(&commit_state);
                    let me = Arc::clone(self);
                    std::thread::spawn(move || me.report_changes(snap.as_deref()));
                } else {
                    self.finish_text_record(&entry, &slot_state, &commit_state);
                }
                let elapsed = pyjson::round(home::now() - t0, 1);
                let status = outcome.status.clone();
                self.emit(json!({"type": "turn_end", "status": status, "summary": if status == "replied" { String::new() } else { outcome.summary.clone() }, "elapsed_s": elapsed}));
                crate::hooks::run_event(
                    "post_turn",
                    [
                        (
                            "session".to_string(),
                            json!(
                                self.dir
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default()
                            ),
                        ),
                        ("cwd".to_string(), json!(self.cwd.display().to_string())),
                        ("status".to_string(), json!(status)),
                        ("elapsed_s".to_string(), json!(elapsed)),
                    ]
                    .into_iter()
                    .collect(),
                    Some(&self.cwd),
                    false,
                );
                let done = matches!(status.as_str(), "replied" | "done");
                if done && !lock(&self.inner).titling && session::auto_titles() {
                    // One try per session opened: a failed one is not repeated.
                    lock(&self.inner).titling = true;
                    let me = Arc::clone(self);
                    std::thread::spawn(move || {
                        if let Some(title) = auto_title(&me.dir) {
                            me.emit(json!({"type": "title", "title": title}));
                        }
                    });
                }
                done
            }
            Err(Stop::Cancelled) => {
                // The stopped turn was tidied by `submit`, under the session lock; this only reports it.
                let kept = lock(&self.inner).said_kept;
                lock(&self.inner).said.clear();
                {
                    let mut inner = lock(&self.inner);
                    let pending: Vec<String> =
                        inner.deferred.iter().map(|(t, _)| t.clone()).collect();
                    let returned_images: Vec<Value> = inner
                        .deferred
                        .iter()
                        .flat_map(|(_, imgs)| imgs.iter())
                        .filter_map(|(_, data)| image_part(data))
                        .map(|p| json!({"name": "image", "data": p["image_url"].as_str().and_then(|u| u.split_once(',').map(|(_, d)| d.to_string())).unwrap_or_default(), "url": p["image_url"]}))
                        .collect();
                    let give_back = inner.queued.clone();
                    remove_queue_pictures(&self.dir, &inner.waiting);
                    inner.deferred.clear();
                    inner.queued.clear();
                    inner.waiting.clear();
                    inner.state.queued.clear();
                    inner.state.waiting.clear();
                    inner.interrupted_event = Some(
                        json!({"type": "turn_end", "status": "interrupted", "summary": "",
                        "not_sent": pending, "give_back": give_back, "returned_images": returned_images, "kept": kept}),
                    );
                }
                // Never block stop on an unfinished snapshot: if it finished and tools ran, report changes; a
                // text-only reply just records its unchanged boundary.
                let tools_after = self
                    .agent
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .meta
                    .get("tool_calls")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if gate_is_ready(&gate) && tools_after > tools_before {
                    let me = Arc::clone(self);
                    let snap = Self::snapshot_commit(&commit_state);
                    std::thread::spawn(move || me.report_changes(snap.as_deref()));
                } else {
                    self.finish_text_record(&entry, &slot_state, &commit_state);
                }
                false
            }
            Err(Stop::Busy(message)) => {
                wait_gate(&gate);
                self.emit(json!({"type": "turn_end", "status": "error", "summary": message}));
                false
            }
            Err(Stop::Model(err)) => {
                wait_gate(&gate);
                let snap = Self::snapshot_commit(&commit_state);
                self.report_changes(snap.as_deref());
                self.emit(
                    json!({"type": "turn_end", "status": "error", "summary": format!("{err}")}),
                );
                false
            }
            Err(Stop::NeedLogin(message)) => {
                wait_gate(&gate);
                let snap = Self::snapshot_commit(&commit_state);
                self.report_changes(snap.as_deref());
                self.emit(json!({"type": "turn_end", "status": "error", "summary": message}));
                false
            }
        }
    }

    /// After a turn: which files it changed, kept in the journal so the conversation shows it again later.
    fn report_changes(&self, commit: Option<&str>) {
        let Some(commit) = commit else { return };
        // Background checkpoint work holds the session's checkpoint lock so deletion waits or refuses instead of
        // moving the folder out from under the index write.
        let _checkpoint = match crate::session::checkpointing(&self.dir) {
            Ok(lock) => lock,
            Err(_) => return,
        };
        let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        if snaps.disabled.is_some() {
            return;
        }
        let Ok(found) = snaps.diff(commit, None, 0, "", None) else {
            return;
        };
        let to = found["to"].as_str().unwrap_or_default().to_string();
        if snaps.finish(commit, &to).is_err() {
            return;
        }
        let files: Vec<Value> = found["files"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(200)
            .collect();
        if files.is_empty() {
            return;
        }
        drop(snaps);
        self.agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .journal(
                "changes",
                json!({"files": files, "commit": commit, "to": to}),
            );
        self.emit(json!({"type": "changes", "files": files, "commit": commit, "to": to}));
    }

    pub fn messages(&self) -> Vec<Value> {
        read_json(&self.dir.join("messages.json"))
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    pub fn save_messages(&self, records: &[Value]) {
        let _ = atomic_write_json(
            &self.dir.join("messages.json"),
            &Value::Array(records.to_vec()),
        );
    }

    pub fn interrupt(&self) {
        let first = {
            let mut inner = lock(&self.inner);
            if !inner.state.busy {
                return;
            }
            let first = !inner.state.stopping;
            inner.state.stopping = true;
            first
        };
        if first {
            self.emit(json!({"type": "stopping"}));
        }
        crate::cancel::request_for_page();
    }

    pub fn idle(&self) -> Result<()> {
        if self.busy() {
            return Err(ControlError::new("This waits until the model is done."));
        }
        Ok(())
    }

    // ---- what the page asks about a turn ---------------------------------------------------------------------- //

    /// A diff of the working directory: between two checkpoints of a turn, or (with neither) since the person's
    /// last message, which is what undo() would put back.
    pub fn changes(&self, commit: Option<&str>, to: Option<&str>) -> Result<Value> {
        self.wait_snapshot();
        let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(off) = &snaps.disabled {
            return Ok(json!({"off": off, "files": [], "patch": "", "label": ""}));
        }
        let mut label = String::new();
        let mut commit = commit.map(str::to_string);
        if commit.is_none() {
            let entries = snaps.entries();
            let Some(last) = entries.last() else {
                return Ok(json!({"files": [], "patch": "", "label": ""}));
            };
            commit = Some(last.commit.clone());
            label = last.label.clone();
        }
        let commit = commit.unwrap_or_default();
        let mut found = snaps
            .diff(&commit, to, PATCH_MAX, "", None)
            .map_err(|e| ControlError::detailed("The saved checkpoint for these changes could not be read, so they cannot be shown here. The Git panel still shows the folder's uncommitted changes.", e.to_string()))?;
        found["label"] = json!(label);
        Ok(found)
    }

    /// Put the files back as they were before the person's last message; the model is told with the next one.
    pub fn undo(&self) -> Result<Value> {
        self.idle()?;
        self.wait_snapshot();
        let mut snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(off) = &snaps.disabled {
            return Err(ControlError::new(off.clone()));
        }
        let entries = snaps.entries();
        if entries.is_empty() {
            return Err(ControlError::new("Nothing to undo in this session."));
        }
        let (last, done) = snaps
            .undo(true, false)
            .map_err(|e| ControlError::new(format!("The files could not be restored: {e}")))?
            .unwrap_or_else(|| (entries[entries.len() - 1].clone(), vec![]));
        drop(snaps);
        self.note_files(
            &done,
            &format!(
                "the user undid the file changes made since their message “{}”",
                last.label
            ),
        );
        Ok(
            json!({"label": last.label, "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>()}),
        )
    }

    /// Put some of the files back as they were before the person's last message (a part of undo()); the model is
    /// told with the next message, in the words undo uses.
    pub fn revert_files(&self, paths: &[String]) -> Result<Value> {
        self.idle()?;
        self.wait_snapshot();
        let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(off) = &snaps.disabled {
            return Err(ControlError::new(off.clone()));
        }
        let entries = snaps.entries();
        let Some(last) = entries.last() else {
            return Err(ControlError::new(
                "There is no checkpoint to put these files back to.",
            ));
        };
        let done = snaps
            .restore_paths(&last.commit, paths)
            .map_err(|e| ControlError::new(format!("The files could not be restored: {e}")))?;
        let label = last.label.clone();
        drop(snaps);
        self.note_files(
            &done,
            &format!("the user undid the file changes made since their message “{label}”"),
        );
        Ok(
            json!({"label": label, "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>()}),
        )
    }

    /// Put back the person's own changes that a forced rewind overwrote; the model is told with the next message.
    pub fn put_back(&self) -> Result<Value> {
        self.idle()?;
        self.wait_snapshot();
        let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some((before, paths)) = snaps.overwritten() else {
            return Err(ControlError::new(
                "There are no overwritten changes to put back.",
            ));
        };
        let done = snaps
            .restore_paths(&before, &paths)
            .map_err(|e| ControlError::new(format!("The files could not be restored: {e}")))?;
        // Put back once: there is nothing left to put back afterwards.
        snaps.forget_overwritten();
        drop(snaps);
        if !done.is_empty() {
            let files = done
                .iter()
                .take(20)
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let more = if done.len() > 20 {
                format!(" and {} more", done.len() - 20)
            } else {
                String::new()
            };
            self.agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_note(&format!(
                    "[harness] the user put back their own changes to these files: {files}{more}."
                ));
        }
        Ok(
            json!({"files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>()}),
        )
    }

    /// The note to the model about files that were put back, in the words undo and rewind use.
    fn note_files(&self, done: &[(String, String)], what: &str) {
        if done.is_empty() {
            return;
        }
        let files = done
            .iter()
            .take(20)
            .map(|(_, p)| p.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let more = if done.len() > 20 {
            format!(" and {} more", done.len() - 20)
        } else {
            String::new()
        };
        let note = format!(
            "[harness] {what}; these files are back to their earlier state: {files}{more}."
        );
        self.agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_note(&note);
    }

    pub fn rewind_preview(&self, n: i64) -> Result<Value> {
        self.idle()?;
        let pending = self
            .last_snap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|gate| !gate_is_ready(gate));
        if pending {
            return Ok(
                json!({"files": [], "off": "The file checkpoint is still being saved. Only the conversation will be undone."}),
            );
        }
        let count = self.asked_count() as i64;
        if n < 0 || n >= count {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let records = self.messages();
        let at = n - (count - records.len() as i64);
        let record = (at >= 0)
            .then(|| records.get(at as usize).cloned())
            .flatten();
        let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(off) = &snaps.disabled {
            return Ok(json!({"files": [], "off": off}));
        }
        let Some(commit) = record
            .as_ref()
            .map(|r| r["commit"].as_str().unwrap_or_default().to_string())
            .filter(|c| !c.is_empty())
            .filter(|c| snaps.has_checkpoint(c))
        else {
            return Ok(json!({"files": [], "off": "No saved file checkpoint for this message."}));
        };
        match snaps.preview_restore_to(&commit) {
            Ok(files) => Ok(json!({"files": files})),
            Err(e) => Ok(json!({"files": [], "off": e.to_string()})),
        }
    }

    /// Back to before the person's message number *n*: the "conversation", the "code", or "both". Returns the
    /// message's text, for the input, and the files whose changes by someone else *force* overwrote (put_back()
    /// restores them). The notes to the model are the terminal interface's.
    pub fn rewind(&self, n: i64, what: &str, force: bool) -> Result<Value> {
        self.idle()?;
        self.wait_snapshot();
        let shown = self.asked();
        if n < 0 || n as usize >= shown.len() || !matches!(what, "conversation" | "code" | "both") {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let records = self.messages();
        let offset = shown.len() as i64 - records.len() as i64; // records line up with the newest messages
        let record = (n - offset >= 0)
            .then(|| records.get((n - offset) as usize).cloned())
            .flatten();
        let firsts: Vec<String> = shown
            .iter()
            .map(|e| {
                export::splitlines(e["text"].as_str().unwrap_or_default().trim())
                    .first()
                    .copied()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        let text = shown[n as usize]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let cut = {
            let agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            cut_point(
                &agent.items,
                record.as_ref(),
                &text,
                firsts[..n as usize]
                    .iter()
                    .filter(|f| **f == firsts[n as usize])
                    .count(),
            )
        };
        // The files go back without the agent's lock: git can take its time, and a reader must not wait for it.
        let snaps = self.snaps.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut changes: Vec<(String, String)> = vec![];
        let commit = record
            .as_ref()
            .map(|r| r["commit"].as_str().unwrap_or_default().to_string())
            .filter(|c| !c.is_empty());
        if let Some(commit) = &commit
            && snaps.disabled.is_none()
            && snaps.has_checkpoint(commit)
        {
            changes = snaps.changes_since(commit).unwrap_or_default();
        }
        let code = matches!(what, "code" | "both");
        let talk = matches!(what, "conversation" | "both");
        if talk && cut.is_none() {
            return Err(ControlError::new(
                "A context edit took this message out of the transcript; only the files can go back.",
            ));
        }
        if code && !talk && changes.is_empty() {
            return Err(ControlError::new(
                "The files have not changed since this message.",
            ));
        }
        let listing = |changes: &[(String, String)]| {
            let more = if changes.len() > 20 {
                format!(" and {} more", changes.len() - 20)
            } else {
                String::new()
            };
            changes
                .iter()
                .take(20)
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
                + &more
        };
        let mut overwritten: Vec<String> = vec![];
        if code && let (Some(commit), false) = (&commit, changes.is_empty()) {
            changes = snaps
                .restore_to(commit, true, force)
                .map_err(|e| ControlError::new(format!("The files could not be restored: {e}")))?;
            overwritten = snaps
                .overwritten()
                .map(|(_, paths)| paths)
                .unwrap_or_default();
        }
        drop(snaps);
        if talk {
            if let Some(cut) = cut {
                {
                    let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
                    agent.cut_items(cut);
                    agent.save_transcript(true);
                    agent.journal("rewind", json!({"users": n}));
                    agent.save_meta();
                }
                self.mine();
                self.save_messages(&records[..(n - offset).max(0) as usize]);
                {
                    let mut inner = lock(&self.inner);
                    inner.fresh = inner.fresh || cut == 0;
                }
                if !code && !changes.is_empty() {
                    self.agent.0.lock().unwrap_or_else(|e| e.into_inner()).append_note(&format!(
                        "[harness] the user rewound the conversation to before one of their messages; the files kept the changes made after it: {}.",
                        listing(&changes)
                    ));
                }
            }
        } else if code && !changes.is_empty() {
            self.agent.0.lock().unwrap_or_else(|e| e.into_inner()).append_note(&format!("[harness] the user put the files back as they were before their message “{}”: {}.", firsts[n as usize].chars().take(80).collect::<String>(), listing(&changes)));
        }
        Ok(
            json!({"text": if talk { text } else { String::new() }, "files": if code { changes.len() } else { 0 },
                  "conversation": talk, "overwritten": overwritten}),
        )
    }

    /// A new session holding this one up to the end of the turn the person's message number *n* started.
    pub fn branch(&self, n: i64) -> Result<PathBuf> {
        if self.busy() {
            return Err(ControlError::new("This waits until the model is done."));
        }
        self.wait_snapshot();
        let shown = self.asked();
        if n < 0 || n as usize >= shown.len() {
            return Err(ControlError::new("There is no such reply to branch from."));
        }
        let records = self.messages();
        let offset = shown.len() as i64 - records.len() as i64; // records line up with the newest messages
        let mut items = self
            .agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .clone();
        let kept: Vec<Value> = records
            .iter()
            .take((n + 1 - offset).max(0) as usize)
            .cloned()
            .collect();
        if (n + 1) < shown.len() as i64 {
            // A reply before the last: cut before the next message.
            let nxt = n + 1;
            let record = (nxt - offset >= 0)
                .then(|| records.get((nxt - offset) as usize).cloned())
                .flatten();
            let firsts: Vec<String> = shown
                .iter()
                .map(|e| {
                    export::splitlines(e["text"].as_str().unwrap_or_default().trim())
                        .first()
                        .copied()
                        .unwrap_or_default()
                        .to_string()
                })
                .collect();
            let nth = firsts[..nxt as usize]
                .iter()
                .filter(|f| **f == firsts[nxt as usize])
                .count();
            let Some(cut) = cut_point(
                &items,
                record.as_ref(),
                shown[nxt as usize]["text"].as_str().unwrap_or_default(),
                nth,
            ) else {
                return Err(ControlError::new(
                    "A context edit took the next message out of the transcript, so the conversation cannot be cut after this reply.",
                ));
            };
            items.truncate(cut);
        }
        let project = self.project().is_some();
        let new =
            session::create(&self.cwd, true, &Map::new(), project).map_err(ControlError::new)?;
        for name in ["config.json", "prompt.md", "snapshots.json"] {
            if self.dir.join(name).exists() {
                let _ = fs::copy(self.dir.join(name), new.join(name));
            }
        }
        for name in ["images", "snapshots.git"] {
            if self.dir.join(name).is_dir() {
                let _ = copy_tree(&self.dir.join(name), &new.join(name));
            }
        }
        let _ = fs::create_dir_all(new.join("log"));
        session::copy_journal(&self.dir, &new);
        if (n + 1) < shown.len() as i64 {
            // What came after, taken back as a rewind takes it back.
            let turn = self
                .agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .meta
                .get("turn")
                .cloned()
                .unwrap_or(json!(0));
            let _ = home::append_line(
                &new.join("log").join("journal.jsonl"),
                &pyjson::unicode(
                    &json!({"ts": pyjson::round(home::now(), 3), "turn": turn, "kind": "rewind", "users": n + 1}),
                ),
            );
        }
        let _ = atomic_write_json(&new.join("messages.json"), &Value::Array(kept));
        let _ = fs::create_dir_all(new.join(".state"));
        let mut meta = self
            .agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .meta
            .clone();
        meta.insert("status".into(), json!("idle"));
        meta.insert("finish_summary".into(), Value::Null);
        let _ = atomic_write_json(&new.join(".state").join("meta.json"), &Value::Object(meta));
        let mut copy = Agent::open(&new).map_err(|e| ControlError::new(e.to_string()))?;
        copy.log_to_stderr = false;
        copy.start().map_err(ControlError::new)?;
        copy.items = items;
        copy.save_transcript(true);
        copy.save_meta();
        let title = session::info(&self.dir)
            .map(|s| s.title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Untitled".into());
        let _ = session::set_title(
            &new,
            &if title.ends_with("(branch)") {
                title
            } else {
                format!("{title} (branch)")
            },
        );
        Ok(new)
    }

    /// An image the model shows in a reply (`![...](path)`): read for the page, but only an image (by its bytes),
    /// and only from the working directory, its Git worktrees, the session or the temp directories, so a reply
    /// cannot put an unrelated file of the machine on the page.
    pub fn image_file(
        &self,
        raw: &str,
    ) -> std::result::Result<(Vec<u8>, &'static str), (u16, String)> {
        let cleaned = raw.strip_prefix("file://").unwrap_or(raw);
        let path = crate::server::linked_file(self, cleaned).map_err(|e| {
            (
                e.status,
                e.payload["error"]
                    .as_str()
                    .unwrap_or("No such image here.")
                    .to_string(),
            )
        })?;
        if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > IMAGE_FILE_MAX {
            return Err((413, "The image is too large to show.".into()));
        }
        let data = fs::read(&path).map_err(|_| (404u16, "No such image here.".to_string()))?;
        let kind = export::image_mime(&data);
        if kind.is_empty() {
            return Err((404, "That is not an image.".into()));
        }
        Ok((data, kind))
    }

    /// The transcript the model edits, item by item, for looking at: nothing here changes it.
    pub fn context(&self) -> Value {
        let (items, tokens, window) = if self.busy() {
            // A turn holds the agent for as long as it runs: the count it was given, as recorded, until it ends.
            let (cfg, meta, _) = self.view();
            (
                vec![],
                meta.get("last_context_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                cfg.get("context_window").clone(),
            )
        } else {
            let agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            (
                agent.items.clone(),
                agent
                    .meta
                    .get("last_context_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                agent.cfg.get("context_window").clone(),
            )
        };
        let mut rows: Vec<Value> = items.iter().map(item_summary).collect();
        let total: i64 = rows
            .iter()
            .map(|r| r["chars"].as_i64().unwrap_or(0))
            .sum::<i64>()
            .max(1);
        for r in rows.iter_mut() {
            let chars = r["chars"].as_i64().unwrap_or(0);
            r["tokens"] = json!(if tokens != 0 {
                ((tokens as f64) * chars as f64 / total as f64).round() as i64
            } else {
                (chars as f64 / 4.0).round() as i64
            });
        }
        json!({"items": rows, "tokens": tokens, "window": window, "path": self.dir.join("transcript.json").display().to_string()})
    }

    /// The model or the reasoning effort of this session (and, like /model, of new ones). Chosen while the model
    /// works, it is set when the turn is over: a turn does not change model halfway.
    /// Model ids the desktop picker can offer: the session's current model, the connection's saved list, then
    /// the provider's current models, fetched when the picker opens (bounded by `PICKER_TIMEOUT`). On failure the
    /// saved list is used and the error returned. The GUI calls this on a background thread, never per frame.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn model_choices(&self) -> (Vec<String>, Option<String>) {
        let (cfg, token) = {
            let agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            (agent.cfg.clone(), agent.list_token().ok().flatten())
        };
        let provider = cfg.text_or("provider", "openai-responses");
        let kind = crate::providers::ProviderKind::parse(Some(&provider))
            .unwrap_or(crate::providers::ProviderKind::Responses);
        let base = cfg.text_or("api_base", kind.api_base());
        let mut names: Vec<String> = Vec::new();
        let mut push = |name: String| {
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        };
        push(cfg.model());
        for name in crate::connections::saved_models(&cfg.0).unwrap_or_default() {
            push(name);
        }
        let (models, error) =
            crate::models::models_for_picker(token.as_deref().unwrap_or(""), &base, &provider);
        for model in models {
            if let Some(name) = model["slug"]
                .as_str()
                .or_else(|| model["id"].as_str())
                .or_else(|| model["name"].as_str())
            {
                push(name.to_string());
            }
        }
        (names, error)
    }

    pub fn configure(&self, key: &str, value: &Value) -> Result<()> {
        self.configure_ex(key, value, true)
    }

    pub fn configure_ex(&self, key: &str, value: &Value, remember: bool) -> Result<()> {
        let value = value.clone();
        if key == "reasoning_effort" {
            let cfg = self.view().0;
            let model = lock(&self.inner)
                .pending
                .get("model")
                .cloned()
                .unwrap_or_else(|| cfg.get("model").clone());
            let offered = model_efforts(&cfg, model.as_str());
            if !offered
                .iter()
                .any(|e| e == value.as_str().unwrap_or_default())
            {
                return Err(ControlError::new(if offered.is_empty() {
                    format!(
                        "The reasoning effort of {} cannot be set.",
                        export::pystr(&model)
                    )
                } else {
                    format!(
                        "{} takes the effort {}.",
                        export::pystr(&model),
                        efforts_text(&offered)
                    )
                }));
            }
        }
        if matches!(
            key,
            "progress_updates" | "next_question" | "request_user_input"
        ) {
            if !value.is_boolean() {
                return Err(ControlError::new(format!("{key} must be true or false.")));
            }
        } else if key == "compaction" {
            crate::compaction::validate(&value).map_err(ControlError::new)?;
        } else if !matches!(key, "model" | "reasoning_effort")
            || !value.is_string()
            || value.as_str().is_some_and(str::is_empty)
        {
            return Err(ControlError::new(format!("{key} cannot be set here.")));
        }
        {
            let mut inner = lock(&self.inner);
            if inner.state.busy {
                inner.pending.insert(key.to_string(), value);
                inner.state.pending = inner.pending.clone();
                return Ok(());
            }
        }
        let mut changes = Map::new();
        changes.insert(key.to_string(), value.clone());
        if key == "model" {
            let cfg = self
                .agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cfg
                .clone();
            if let Some(gw) = settings::gateway(&settings::load_settings()) {
                let route = settings::gateway_route(value.as_str().unwrap_or_default(), gw);
                if route.get("provider").and_then(Value::as_str)
                    != Some(
                        self.agent
                            .0
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .provider
                            .name(),
                    )
                {
                    return Err(ControlError::new(
                        "This port cannot switch the API of a session; start a new conversation for that model.",
                    ));
                }
                changes.extend(route);
            }
            changes.extend(model_changes(&cfg.0, value.as_str().unwrap_or_default()));
        }
        let path = self.dir.join("config.json");
        let mut cfg = read_json(&path)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        cfg.extend(changes.clone());
        let _ = atomic_write_json(&path, &Value::Object(cfg));
        {
            let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            let previous = agent.cfg.model();
            agent.cfg.update(&changes);
            if key == "model" {
                agent.announce_model_change(&previous);
                agent.load_prompt();
            } else if matches!(key, "progress_updates" | "request_user_input") {
                agent.load_prompt();
            }
            self.remember_view(&agent);
        }
        self.mine(); // a switch of API is journaled
        if !remember {
            return Ok(());
        }
        if matches!(key, "model" | "reasoning_effort") {
            self.save_session_setting(key, &value);
        } else {
            let _ = settings::save_setting(key, value);
        }
        Ok(())
    }

    /// A model selected in an older connection must not overwrite a different new-session default: the rule
    /// `session::save_session_setting` applies for the terminal.
    fn save_session_setting(&self, key: &str, value: &Value) {
        let cfg = self
            .agent
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cfg
            .0
            .clone();
        if let Err(problem) = session::save_session_setting(&cfg, key, value.clone()) {
            self.agent
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .log(&format!("{key} was not saved as the default: {problem}"));
        }
    }

    /// Run the next queued message on its own model. The chat's choice stays pending until the queue is done.
    fn borrow_model(&self, model: &str, connection: &str) -> Option<String> {
        let cfg = self.view().0;
        let here = cfg.text("connection_id")
            .filter(|c| !c.is_empty()).unwrap_or("current").to_string();
        {
            let mut inner = lock(&self.inner);
            inner.pending.entry("model").or_insert_with(|| cfg.get("model").clone());
            inner.pending.entry("connection").or_insert_with(|| json!(here));
            if cfg.text("reasoning_effort").is_some() {
                inner.pending.entry("reasoning_effort")
                    .or_insert_with(|| cfg.get("reasoning_effort").clone());
            }
            inner.state.pending = inner.pending.clone();
        }
        if (model, connection) == (cfg.get("model").as_str().unwrap_or_default(), here.as_str()) {
            return None;
        }
        match self.configure_ex("model", &json!(model), false) {
            Ok(()) => None,
            Err(exc) => {
                self.apply_pending(); // the message comes back; the chat keeps its own choice
                Some(exc.message)
            }
        }
    }

    /// A queued choice belongs to the whole turn, not to the session or messages queued while it runs.
    fn turn_with_effort(self: &Arc<Self>, message: &str, images: &[(String, Vec<u8>)], effort: Option<&str>) -> bool {
        let cfg = self.view().0;
        let offered = if effort.is_some() { model_efforts(&cfg, None) } else { Vec::new() };
        let level = if offered.is_empty() { String::new() } else { fit_effort(effort.unwrap_or_default(), &offered) };
        let current = cfg.text("reasoning_effort").unwrap_or("high").to_string();
        if level.is_empty() || level == current {
            return self.turn(message, images);
        }
        let mut changes = Map::new();
        changes.insert("reasoning_effort".into(), json!(level));
        {
            let mut inner = lock(&self.inner);
            inner.state.chat_effort = Some(current.clone());
            if let Some((cached, _, _)) = inner.view.as_mut() { cached.update(&changes); }
        }
        {
            let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            agent.cfg.update(&changes);
        }
        let result = self.turn(message, images);
        let mut restore = Map::new();
        restore.insert("reasoning_effort".into(), json!(current));
        {
            let mut agent = self.agent.0.lock().unwrap_or_else(|e| e.into_inner());
            agent.cfg.update(&restore);
            let mut inner = lock(&self.inner);
            if let Some((cached, _, _)) = inner.view.as_mut() { cached.update(&restore); }
            inner.state.chat_effort = None;
        }
        result
    }

    /// Under the controller lock: don't lose state that cannot be rebuilt from disk.
    pub fn can_evict(&self) -> bool {
        if self.suggestions.pending() || !self.questions.snapshot().is_empty() {
            return false;
        }
        if let Some(gate) = lock(&self.last_snap).clone() && !gate_is_ready(&gate) {
            return false;
        }
        let inner = lock(&self.inner);
        !(inner.state.busy || inner.state.elsewhere || !inner.listeners.is_empty()
            || !inner.state.pending.is_empty())
    }

    /// The model or effort chosen while the turn ran, set now that it is over; what could not be, said.
    pub fn apply_pending(&self) -> Option<String> {
        let pending = std::mem::take(&mut lock(&self.inner).pending);
        let mut pending: Vec<(String, Value)> = pending.into_iter().collect();
        pending.sort_by_key(|(k, _)| k != "model"); // the effort is the model's
        for (key, value) in pending {
            let mut value = value;
            if key == "reasoning_effort" {
                let cfg = self.view().0;
                value = json!(fit_effort(
                    value.as_str().unwrap_or_default(),
                    &model_efforts(&cfg, None)
                ));
            }
            if let Err(e) = self.configure(&key, &value) {
                return Some(e.message);
            }
        }
        None
    }
}

/// Where the transcript goes back to: before the message's item. None when a context edit took it out.
fn cut_point(items: &[Value], record: Option<&Value>, text: &str, nth: usize) -> Option<usize> {
    let snippet: String = text.trim().chars().take(200).collect();
    let found: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !snippet.is_empty() && user_item_text(item).contains(&snippet))
        .map(|(i, _)| i)
        .collect();
    if let Some(record) = record {
        let at = crate::config::int_of(&record["items"]).max(0) as usize;
        if found.iter().any(|i| at <= *i && *i <= at + 2) {
            return Some(at);
        }
    }
    found.get(nth.min(found.len().saturating_sub(1))).copied()
}

/// The text of a message the person sent (any provider's format); "" for other items.
fn user_item_text(item: &Value) -> String {
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return String::new();
    }
    match item.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|b| b.is_object())
            .map(|b| export::pystr(&b["text"]))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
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

// ---- paged history ---------------------------------------------------------------------------------------------- //

/// A turn boundary in the journal: where its first user message starts, and how many lines/images came before it.
#[derive(Clone)]
struct TurnStart {
    offset: u64,
    line: usize,
    images: usize,
    preview: String,
    at: f64,
}

/// An incremental index of journal turn boundaries. It keeps offsets and a small parsed tail — never the much
/// larger command outputs — so opening a long conversation reads only what is new and what the page needs.
/// Journal writes append, even a rewind. Image files from withdrawn messages still occupy their original slots.
struct HistoryIndex {
    lock: Mutex<IndexState>,
}

#[derive(Default)]
struct IndexState {
    stamp: Option<(u64, u64)>, // (file length, mtime ns)
    turns: Vec<TurnStart>,
    tail: VecDeque<(u64, Value)>,
    lines: usize,
    images: usize,
}

const PAGE_LINES: usize = 420;
const PAGE_BYTES: u64 = 512 * 1024;
const PAGE_TURNS: usize = 32;

/// The raw slice a page reads from the journal: records, older cursor, previews, first user index, image offset.
type PageSlice = (Vec<Value>, Option<String>, Vec<Value>, usize, usize);

impl HistoryIndex {
    fn new() -> HistoryIndex {
        HistoryIndex {
            lock: Mutex::new(IndexState::default()),
        }
    }

    /// Add whatever was appended since the last call, reading from the cached offset. `reader` is positioned by
    /// this method; `st` is held under the index lock by the caller. A record still being written (no trailing
    /// newline) is parsed but its boundary is never cached, so the next call re-reads it.
    fn extend<R: BufRead + Seek>(
        &self,
        reader: &mut R,
        st: &mut IndexState,
        len: u64,
        stamp: (u64, u64),
    ) -> std::io::Result<()> {
        let mut seek_from = 0u64;
        if let Some(prev) = st.stamp {
            if prev == stamp {
                return Ok(());
            }
            if prev.0 < len {
                seek_from = prev.0;
            }
        }
        // Reading from the start (a first call, a rewrite, or a previous half-written record that was never
        // cached) rebuilds the index from nothing; otherwise only the appended bytes are parsed.
        if seek_from == 0 {
            st.turns.clear();
            st.tail.clear();
            st.lines = 0;
            st.images = 0;
        }
        reader.seek(SeekFrom::Start(seek_from))?;
        st.stamp = None;
        let mut complete = true;
        let mut offset = seek_from;
        loop {
            if offset >= len {
                break;
            }
            // The record's own offset is its START: cursors point at the first byte of a turn's user line, and
            // tail positions are matched against page boundaries.
            let start = offset;
            let mut raw = Vec::new();
            // Read at most up to the snapshot length: a metadata snapshot taken mid-write must never read past
            // its own bound, or the cached boundary would be a position inside a line (FreeHand's readline bound).
            let n = reader
                .by_ref()
                .take(len - offset)
                .read_until(b'\n', &mut raw)?;
            if n == 0 {
                // The file shrank under us (a rewrite race): do not cache this snapshot; rebuild next time.
                complete = false;
                break;
            }
            if raw.last() != Some(&b'\n') {
                // A writer can still be finishing this record. Never cache that boundary.
                complete = false;
            }
            offset += n as u64;
            let Ok(ev) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            let kind = ev["kind"].as_str().unwrap_or_default();
            if kind == "user" {
                if !truthy(&ev["queued"]) && !truthy(&ev["context_only"]) {
                    let text = export::user_text(ev["text"].as_str().unwrap_or_default());
                    let line = st.lines;
                    let images = st.images;
                    st.turns.push(TurnStart {
                        offset: start,
                        line,
                        images,
                        preview: text.chars().take(240).collect(),
                        at: number(&ev["ts"]).unwrap_or(0.0),
                    });
                }
                st.images += crate::config::int_of(&ev["images"]).max(0) as usize;
            } else if kind == "rewind" {
                // `users` is how many visible turns remain (the rewind goes back to before user message n).
                let n = crate::config::int_of(&ev["users"]).max(0) as usize;
                st.turns.truncate(n);
            }
            st.lines += 1;
            st.tail.push_back((start, ev));
            // A single record can be larger than PAGE_BYTES; never index an emptied deque (official checks `self.tail and`).
            while !st.tail.is_empty()
                && (st.tail.len() > PAGE_LINES || offset - st.tail[0].0 > PAGE_BYTES)
            {
                st.tail.pop_front();
            }
        }
        if complete {
            st.stamp = Some(stamp);
        }
        Ok(())
    }

    /// One page of the transcript. `before` is a "user-index:offset" cursor; empty is the newest page.
    /// Returns (events, older cursor, previews), or None when the cursor no longer exists.
    fn page(&self, dir: &Path, before: &str) -> Option<PageSlice> {
        let mut file = match fs::File::open(dir.join("log").join("journal.jsonl")) {
            Ok(file) => file,
            // Official #780 treats a missing journal as an empty newest page; only a cursor asks for a change error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && before.is_empty() => {
                return Some((vec![], None, vec![], 0, 0));
            }
            Err(_) => return None,
        };
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // Snapshot only once the index lock is held, so the bounds below match the index they are applied to.
        let meta = file.metadata().ok()?;
        let len = meta.len();
        let stamp = (
            len,
            meta.modified()
                .ok()
                .and_then(|t| {
                    t.duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_nanos() as u64)
                })
                .unwrap_or(0),
        );
        let mut reader = BufReader::new(&mut file);
        self.extend(&mut reader, &mut st, len, stamp).ok()?;

        let end_turn = if before.is_empty() {
            st.turns.len()
        } else {
            let (idx_s, off_s) = before.split_once(':')?;
            let idx: usize = idx_s.parse().ok()?;
            let off: u64 = off_s.parse().ok()?;
            // The selected turn may have been rewound away; then the cursor is stale.
            if idx == 0 || idx >= st.turns.len() || st.turns[idx].offset != off {
                return None;
            }
            idx
        };
        let (stop_offset, stop_line) = if end_turn < st.turns.len() {
            (st.turns[end_turn].offset, st.turns[end_turn].line)
        } else {
            (len, st.lines)
        };
        let mut first = end_turn.saturating_sub(1);
        while first > 0 {
            let prev = &st.turns[first - 1];
            if stop_line - prev.line > PAGE_LINES || stop_offset - prev.offset > PAGE_BYTES {
                break;
            }
            first -= 1;
        }
        // Never let one page span too many turns: a turn with huge output should still page.
        first = first.max(end_turn.saturating_sub(PAGE_TURNS));
        let start = if first == 0 {
            TurnStart {
                offset: 0,
                line: 0,
                images: 0,
                preview: String::new(),
                at: 0.0,
            }
        } else {
            st.turns[first].clone()
        };
        let previews: Vec<Value> = if before.is_empty() {
            st.turns[..first]
                .iter()
                .map(|t| json!({"text": t.preview, "at": t.at}))
                .collect()
        } else {
            vec![]
        };
        let older = if first > 0 {
            Some(format!("{}:{}", first, start.offset))
        } else {
            None
        };

        // Prefer the cached tail; fall back to seeking the exact byte range.
        let records: Vec<Value> = if !st.tail.is_empty() && start.offset >= st.tail[0].0 {
            st.tail
                .iter()
                .filter(|(pos, _)| start.offset <= *pos && *pos < stop_offset)
                .map(|(_, ev)| ev.clone())
                .collect()
        } else {
            reader.seek(SeekFrom::Start(start.offset)).ok()?;
            let mut buf = Vec::new();
            reader
                .take(stop_offset.saturating_sub(start.offset))
                .read_to_end(&mut buf)
                .ok()?;
            buf.split(|b| *b == b'\n')
                .filter(|l| !l.is_empty())
                .filter_map(|l| serde_json::from_slice(l).ok())
                .collect()
        };
        drop(st);
        Some((records, older, previews, first, start.images))
    }

    /// Only the messages the person sent, for the input's ↑ history across pages.
    fn page_sent(&self, dir: &Path, before: &str) -> Option<(Vec<String>, Option<String>)> {
        let (records, older, _, first, _) = self.page(dir, before)?;
        let inputs: Vec<Value> = records
            .into_iter()
            .filter(|ev| matches!(ev["kind"].as_str().unwrap_or_default(), "user" | "rewind"))
            .collect();
        let sent: Vec<String> = timeline_from(dir, inputs, first)
            .into_iter()
            .filter_map(|e| match e {
                Entry::User { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        Some((sent, older))
    }
}

// ---- the journal as the page reads it ---------------------------------------------------------------------------- //

enum Entry {
    User {
        text: String,
        queued: bool,
        images: usize,
        at: Value,
    },
    Shared(String),
    Assistant {
        text: String,
        at: Value,
    },
    Reasoning {
        text: String,
        at: Value,
    },
    Finish {
        summary: String,
        at: Value,
    },
    Edit(Value),
    Compaction(Value),
    Interrupt {
        at: Value,
    },
    Refusal,
    TurnEnd {
        status: Value,
        summary: Value,
        at: Value,
    },
    Changes {
        files: Value,
        commit: Value,
        to: Value,
    },
    Tool {
        kind: String,
        args: Map<String, Value>,
        result: Option<Value>,
        stopped: bool,
    },
}

/// The journal read as the page's timeline: a rewind takes back everything from the message it went back before.
fn timeline(d: &Path) -> Vec<Entry> {
    timeline_from(d, export::journal(d), 0)
}

fn timeline_from(d: &Path, events: Vec<Value>, first: usize) -> Vec<Entry> {
    enum Raw {
        Entry(Box<Entry>),
        Rewind(usize),
    }
    // Only old, clipped entries need the (potentially large) transcript to recover missing text (FreeHand #780).
    let mut known: Option<HashMap<String, Value>> = None;
    let mut raw: Vec<Raw> = vec![];
    let entry = |e: Entry| Raw::Entry(Box::new(e));
    let mut pending: Option<(String, Map<String, Value>)> = None;
    for ev in &events {
        let kind = ev["kind"].as_str().unwrap_or_default();
        if matches!(kind, "user" | "interrupt" | "assistant" | "rewind")
            && let Some((tool, args)) = pending.take()
        {
            raw.push(entry(Entry::Tool {
                kind: tool,
                args,
                result: None,
                stopped: kind == "interrupt",
            }));
        }
        match kind {
            "user" => {
                let text = export::pystr(&ev["text"]);
                if truthy(&ev["context_only"]) {
                    raw.push(entry(Entry::Shared(text)));
                } else {
                    raw.push(entry(Entry::User { text: export::user_text(&text), queued: truthy(&ev["queued"]), images: crate::config::int_of(&ev["images"]).max(0) as usize, at: ev["ts"].clone() }));
                }
            }
            "assistant" => {
                let text = export::pystr(&ev["text"]);
                let whole = if text.chars().count() == 4000 {
                    known
                        .get_or_insert_with(|| known_calls(d))
                        .get(&format!("text:{text}"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                };
                raw.push(entry(Entry::Assistant { text: whole.unwrap_or(text), at: ev["ts"].clone() }));
            }
            "reasoning" => raw.push(entry(Entry::Reasoning { text: export::pystr(&ev["text"]), at: ev["ts"].clone() })),
            "tool_call" => {
                if let Some((tool, args)) = pending.take() {
                    raw.push(entry(Entry::Tool { kind: tool, args, result: None, stopped: false }));
                }
                let raw_args = ev["args"].as_str().unwrap_or_default();
                let args = if raw_args.chars().count() == 3000 {
                    export::call_args(raw_args, Some(known.get_or_insert_with(|| known_calls(d))))
                } else {
                    export::call_args(raw_args, None)
                };
                if ev["tool"] == "finish" {
                    raw.push(entry(Entry::Finish { summary: args.get("summary").map(export::pystr).unwrap_or_default(), at: ev["ts"].clone() }));
                } else {
                    pending = Some((export::pystr(&ev["tool"]), args));
                }
            }
            "tool_result" => {
                let matches_tool = pending.as_ref().is_some_and(|(tool, _)| *tool == export::pystr(&ev["tool"]));
                if matches_tool {
                    let (tool, args) = pending.take().unwrap_or_default();
                    raw.push(entry(Entry::Tool { kind: tool, args, result: Some(ev.clone()), stopped: false }));
                }
            }
            "transcript_edit" => raw.push(entry(Entry::Edit(json!({
                "you": ev["when"] == "between turns", "before": ev["items_before"], "after": ev["items_after"],
                "tokens_before": ev["tokens_before"], "tokens_after_est": ev["tokens_after_est"],
                "images_before": ev["images_before"], "images_after": ev["images_after"], "viewed": ev["viewed"],
            })))),
            "compaction" | "compaction_failed" => raw.push(entry(Entry::Compaction(json!({
                "tokens_before": ev["tokens_before"], "estimated_tokens_after": ev["estimated_tokens_after"], "error": ev["error"],
            })))),
            "interrupt" => raw.push(entry(Entry::Interrupt { at: ev["ts"].clone() })),
            "rewind" => raw.push(Raw::Rewind(crate::config::int_of(&ev["users"]).max(0) as usize)),
            "refusal" => raw.push(entry(Entry::Refusal)),
            "turn_end" => raw.push(entry(Entry::TurnEnd { status: ev["status"].clone(), summary: if ev["summary"].is_null() { json!("") } else { ev["summary"].clone() }, at: ev["ts"].clone() })),
            "changes" => raw.push(entry(Entry::Changes { files: if truthy(&ev["files"]) { ev["files"].clone() } else { json!([]) }, commit: ev["commit"].clone(), to: ev["to"].clone() })),
            _ => {}
        }
    }
    if let Some((tool, args)) = pending.take() {
        raw.push(entry(Entry::Tool {
            kind: tool,
            args,
            result: None,
            stopped: false,
        }));
    }
    let mut out: Vec<Entry> = vec![];
    for item in raw {
        match item {
            Raw::Entry(e) => out.push(*e),
            Raw::Rewind(n) => {
                let starts: Vec<usize> = out
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| matches!(e, Entry::User { queued: false, .. }))
                    .map(|(i, _)| i)
                    .collect();
                out.truncate(
                    starts
                        .get(n.saturating_sub(first))
                        .copied()
                        .unwrap_or(out.len()),
                );
            }
        }
    }
    out
}

/// Tool calls and replies still in transcript.json, keyed the way the old journal cut them, to restore them.
fn known_calls(dir: &Path) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let Some(data) = read_json(&dir.join("transcript.json")) else {
        return out;
    };
    let items = if data.is_object() {
        &data["items"]
    } else {
        &data
    };
    for item in items.as_array().into_iter().flatten() {
        if item["role"] == "assistant"
            && let Some(content) = item["content"].as_array()
        {
            let text: String = content
                .iter()
                .filter(|c| c.is_object())
                .map(|c| export::pystr(&c["text"]))
                .collect();
            if text.chars().count() > 4000 {
                out.insert(
                    format!("text:{}", text.chars().take(4000).collect::<String>()),
                    json!(text),
                );
            }
        }
        if let Some(Ok(args)) = item["arguments"]
            .as_str()
            .map(serde_json::from_str::<Value>)
            && args.is_object()
        {
            out.insert(
                pyjson::default(&args)
                    .chars()
                    .take(3000)
                    .collect::<String>(),
                args,
            );
        }
    }
    out
}

/// The name of a session's first exchange, once it has one: what `session::auto_title` makes of it, so the
/// browser and the terminal name a session the same way.
pub fn auto_title(dir: &Path) -> Option<String> {
    session::auto_title(dir)
}

/// Whether a new session here would have something to sign its requests with.
pub fn ready(settings: &Map<String, Value>) -> bool {
    if truthy(settings.get("gateway").unwrap_or(&Value::Null))
        || truthy(settings.get("active_connection").unwrap_or(&Value::Null))
    {
        return true;
    }
    let mut cfg = Config::defaults();
    for key in ["provider", "api_base", "api_key_env", "auth"] {
        if let Some(v) = settings.get(key).filter(|v| truthy(v)) {
            cfg.set(key, v.clone());
        }
    }
    settings::credentials_problem(&cfg).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page as the server's `page_history` sees it: raw journal records turned into page events.
    fn paged(
        idx: &HistoryIndex,
        dir: &Path,
        before: &str,
    ) -> Option<(Vec<Value>, Option<String>, Vec<Value>)> {
        let (records, older, previews, first, images) = idx.page(dir, before)?;
        Some((history_from(dir, records, first, images), older, previews))
    }

    #[test]
    fn paged_history_returns_recent_then_older_pages() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        // Ten messages, each with a tool exchange, so the journal has enough turns to split into pages.
        let mut lines = String::new();
        for i in 0..10 {
            lines.push_str(&format!(
                "{{\"kind\":\"user\",\"text\":\"question {i}\",\"ts\":{i}.0,\"images\":0}}\n"
            ));
            lines.push_str(&format!(
                "{{\"kind\":\"assistant\",\"text\":\"answer {i}\",\"ts\":{}.5}}\n",
                i
            ));
        }
        fs::write(root.join("log").join("journal.jsonl"), lines).unwrap();

        let idx = HistoryIndex::new();
        // This whole conversation is well under one page; the recent page must contain every turn (no older
        // cursor), not just the last one. This is the boundary that used to be wrong with stop = u64::MAX.
        let (recent, older, previews) = paged(&idx, &root, "").expect("a recent page");
        assert_eq!(recent.len(), 20, "all ten turns fit on one page");
        assert!(older.is_none(), "no older page when everything fits");
        assert!(previews.is_empty(), "no earlier turns to preview");

        // A bogus cursor is refused.
        assert!(
            paged(&idx, &root, "9999:9999").is_none(),
            "a bogus cursor is refused"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn incremental_paging_picks_up_appended_turns() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-inc-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        let j = root.join("log").join("journal.jsonl");
        let mut text = String::new();
        for i in 0..2 {
            text.push_str(
                &json!({"kind": "user", "text": format!("q{i}"), "ts": i, "images": 0}).to_string(),
            );
            text.push('\n');
            text.push_str(
                &json!({"kind": "assistant", "text": format!("a{i}"), "ts": i}).to_string(),
            );
            text.push('\n');
        }
        fs::write(&j, &text).unwrap();

        let idx = HistoryIndex::new();
        let (first, older, _) = paged(&idx, &root, "").unwrap();
        assert_eq!(first.len(), 4, "two turns, four events");
        assert!(older.is_none());

        // Append two more turns behind the index backs; the next page extends rather than restarting from zero.
        for i in 2..4 {
            text.push_str(
                &json!({"kind": "user", "text": format!("q{i}"), "ts": i, "images": 0}).to_string(),
            );
            text.push('\n');
            text.push_str(
                &json!({"kind": "assistant", "text": format!("a{i}"), "ts": i}).to_string(),
            );
            text.push('\n');
        }
        fs::write(&j, &text).unwrap();
        let (second, older2, _) = paged(&idx, &root, "").unwrap();
        assert_eq!(second.len(), 8, "the appended turns join the page");
        assert!(older2.is_none());
        let (sent, _) = idx.page_sent(&root, "").unwrap();
        assert_eq!(sent, vec!["q0", "q1", "q2", "q3"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn paging_respects_the_turn_and_byte_limits_and_covers_everything() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-limits-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        let j = root.join("log").join("journal.jsonl");

        // 50 tiny turns: only the turn cap can bound the page.
        let mut text = String::new();
        for i in 0..50 {
            text.push_str(
                &json!({"kind": "user", "text": format!("u{i}"), "ts": i, "images": 0}).to_string(),
            );
            text.push('\n');
            text.push_str(
                &json!({"kind": "assistant", "text": format!("a{i}"), "ts": i}).to_string(),
            );
            text.push('\n');
        }
        fs::write(&j, &text).unwrap();
        let idx = HistoryIndex::new();
        let (recent, older, _) = paged(&idx, &root, "").unwrap();
        let count_users = |h: &[Value]| h.iter().filter(|e| e["type"] == "user").count();
        let texts = |h: &[Value]| -> Vec<String> {
            h.iter()
                .filter(|e| e["type"] == "user")
                .filter_map(|e| e["text"].as_str().map(str::to_string))
                .collect()
        };
        assert_eq!(
            count_users(&recent),
            PAGE_TURNS,
            "a page never spans more than PAGE_TURNS turns"
        );
        assert!(older.is_some());
        let mut pages: Vec<Vec<String>> = vec![texts(&recent)];
        let mut cursor = older;
        let mut guard = 0;
        while let Some(c) = cursor {
            guard += 1;
            assert!(guard < 10, "cursor walk must terminate");
            let (h, next, _) = paged(&idx, &root, &c).unwrap();
            pages.push(texts(&h));
            cursor = next;
        }
        pages.reverse();
        let got: Vec<String> = pages.into_iter().flatten().collect();
        let want: Vec<String> = (0..50).map(|i| format!("u{i}")).collect();
        assert_eq!(got, want, "every turn is on exactly one page, in order");

        // A few huge turns: the byte limit splits them even though the turn count is small.
        let big = std::env::temp_dir().join(format!(
            "handfree-pages-bytes-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(big.join("log")).unwrap();
        let mut text = String::new();
        for i in 0..6 {
            text.push_str(
                &json!({"kind": "user", "text": format!("b{i}"), "ts": i, "images": 0}).to_string(),
            );
            text.push('\n');
            text.push_str(
                &json!({"kind": "assistant", "text": "x".repeat(200_000), "ts": i}).to_string(),
            );
            text.push('\n');
        }
        fs::write(big.join("log").join("journal.jsonl"), &text).unwrap();
        let idx2 = HistoryIndex::new();
        let (r2, o2, _) = paged(&idx2, &big, "").unwrap();
        assert!(o2.is_some(), "the byte limit must split this conversation");
        let mut all: Vec<String> = texts(&r2);
        let mut cursor = o2;
        let mut guard = 0;
        while let Some(c) = cursor {
            guard += 1;
            assert!(guard < 10);
            let (h, next, _) = paged(&idx2, &big, &c).unwrap();
            let mut t = texts(&h);
            t.extend(all);
            all = t;
            cursor = next;
        }
        let want: Vec<String> = (0..6).map(|i| format!("b{i}")).collect();
        assert_eq!(all, want);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&big);
    }

    #[test]
    fn sent_view_keeps_queued_messages_and_follows_rewind() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-sent-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        let lines = [
            json!({"kind": "user", "text": "a", "ts": 1, "images": 0}),
            json!({"kind": "user", "text": "q", "ts": 2, "images": 0, "queued": true}),
            json!({"kind": "user", "text": "b", "ts": 3, "images": 0}),
            json!({"kind": "assistant", "text": "x", "ts": 3}),
            json!({"kind": "rewind", "ts": 4, "users": 1}),
            json!({"kind": "user", "text": "c", "ts": 5, "images": 0}),
        ];
        let mut text = String::new();
        for v in &lines {
            text.push_str(&v.to_string());
            text.push('\n');
        }
        fs::write(root.join("log").join("journal.jsonl"), &text).unwrap();
        let idx = HistoryIndex::new();
        let (sent, older) = idx.page_sent(&root, "").unwrap();
        assert!(older.is_none());
        assert_eq!(
            sent,
            vec!["a", "q", "c"],
            "queued message kept; the rewound turn is gone"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_half_written_journal_record_is_not_cached() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-half-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        let j = root.join("log").join("journal.jsonl");
        // First record complete; the second is still being written (no closing brace, no newline).
        let first = json!({"kind": "user", "text": "t1", "ts": 1, "images": 0}).to_string();
        let mut partial = String::from("{");
        partial.push_str(r#""kind":"user","text":"t2","ts":2,"images":0"#);
        fs::write(&j, format!("{first}\n{partial}")).unwrap();
        let idx = HistoryIndex::new();
        let (sent, _) = idx.page_sent(&root, "").unwrap();
        assert_eq!(sent, vec!["t1"], "a partial record is not a turn yet");

        // The writer finishes the line; the next page must see the completed turn.
        let mut text = fs::read_to_string(&j).unwrap();
        text.push('}');
        text.push('\n');
        fs::write(&j, text).unwrap();
        let (sent2, _) = idx.page_sent(&root, "").unwrap();
        assert_eq!(sent2, vec!["t1", "t2"], "the completed record is picked up");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_snapshot_taken_mid_line_is_never_cached() {
        let idx = HistoryIndex::new();
        let mut st = IndexState::default();
        let mut full = json!({"kind": "user", "text": "one", "ts": 1, "images": 0}).to_string();
        full.push('\n');
        // A metadata snapshot that happened to be taken while only part of the line was on disk.
        let mut cur = std::io::Cursor::new(full.as_bytes());
        idx.extend(&mut cur, &mut st, 5, (5, 1)).unwrap();
        assert!(st.stamp.is_none(), "a mid-line snapshot must not be cached");
        assert!(st.turns.is_empty(), "a partial line is not a turn");
        // The next call sees the finished line and indexes it exactly once.
        let mut cur = std::io::Cursor::new(full.as_bytes());
        let len = full.len() as u64;
        idx.extend(&mut cur, &mut st, len, (len, 2)).unwrap();
        assert_eq!(st.turns.len(), 1);
        assert_eq!(st.stamp, Some((len, 2)));
    }

    /// A session with many turns, a rewind that keeps the first 74, and stored images must page exactly like the
    /// full replay: the index's turn boundaries and image offsets have to survive the rewind (FreeHand #780).
    #[test]
    fn paged_history_after_rewind_matches_full_history_and_images() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-rewind-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        fs::create_dir_all(root.join("images")).unwrap();
        for i in 1..=83 {
            fs::write(root.join("images").join(format!("{i:04}.png")), b"").unwrap();
        }
        let mut lines = String::new();
        for i in 0..80 {
            lines.push_str(
                &json!({"kind": "user", "ts": i, "text": format!("Question {i}"), "images": 1})
                    .to_string(),
            );
            lines.push('\n');
            lines.push_str(
                &json!({"kind": "user", "ts": i as f64 + 0.1, "text": "Also this", "queued": true})
                    .to_string(),
            );
            lines.push('\n');
            lines.push_str(&json!({"kind": "assistant", "text": "Answer"}).to_string());
            lines.push('\n');
        }
        lines.push_str(&json!({"kind": "rewind", "users": 74}).to_string());
        lines.push('\n');
        lines.push_str(
            &json!({"kind": "user", "ts": 81, "text": "Replacement", "images": 1}).to_string(),
        );
        lines.push('\n');
        fs::write(root.join("log").join("journal.jsonl"), &lines).unwrap();

        let idx = HistoryIndex::new();
        let expected = history(&root);
        let (recent, mut older, previews) = paged(&idx, &root, "").expect("a recent page");
        assert!(
            !recent.is_empty() && recent.len() < expected.len(),
            "80 turns must split into pages"
        );
        assert_eq!(recent.last().unwrap()["pictures"], json!(["0081.png"]));
        assert_eq!(recent.last().unwrap()["n"], json!(74));
        assert_eq!(previews.len(), recent[0]["n"].as_u64().unwrap() as usize);
        assert_eq!(previews[0]["text"], json!("Question 0"));
        let stale = older.clone().expect("80 turns need older pages");
        let mut combined = recent;
        while let Some(cursor) = older {
            let (page_history, next, _) = paged(&idx, &root, &cursor).unwrap();
            assert_eq!(page_history[0]["type"], "user");
            assert!(page_history[0].get("n").is_some());
            let sent: Vec<String> = page_history
                .iter()
                .filter(|e| e["type"] == "user")
                .filter_map(|e| e["text"].as_str().map(str::to_string))
                .collect();
            let (sent_view, _) = idx.page_sent(&root, &cursor).unwrap();
            assert_eq!(sent_view, sent);
            combined = [page_history, combined].concat();
            older = next;
        }
        assert_eq!(combined, expected, "pages together equal the full replay");

        let mut more = lines.clone();
        more.push_str(&json!({"kind": "rewind", "users": 1}).to_string());
        more.push('\n');
        fs::write(root.join("log").join("journal.jsonl"), more).unwrap();
        assert!(
            paged(&idx, &root, &stale).is_none(),
            "a rewound-away cursor is stale"
        );
        assert!(
            paged(&idx, &root, "").is_some(),
            "the recent page rebuilds after the rewrite"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// FreeHand #780: an oversized turn stays whole, and a partially written tool result is picked up on the next
    /// read once its newline arrives.
    #[test]
    fn an_oversized_turn_stays_whole_and_an_incomplete_result_is_retried() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-partial-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        let journal = root.join("log").join("journal.jsonl");
        let mut text = String::new();
        for v in [
            json!({"kind": "user", "text": "Earlier"}),
            json!({"kind": "assistant", "text": "First answer"}),
            json!({"kind": "user", "text": "Long task"}),
            json!({"kind": "assistant", "text": "x".repeat(PAGE_BYTES as usize)}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{}"}),
        ] {
            text.push_str(&v.to_string());
            text.push('\n');
        }
        fs::write(&journal, &text).unwrap();
        let result = json!({"kind": "tool_result", "tool": "bash", "exit_code": 0}).to_string();
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(&journal).unwrap();
        file.write_all(&result.as_bytes()[..12]).unwrap();
        drop(file);

        let idx = HistoryIndex::new();
        let (recent, older, _) = paged(&idx, &root, "").expect("a page");
        assert!(older.is_some());
        assert_eq!(recent[0]["n"], json!(1), "the page starts at the long turn");
        assert_eq!(recent.last().unwrap()["done"], json!(false));
        let mut file = fs::OpenOptions::new().append(true).open(&journal).unwrap();
        file.write_all(&result.as_bytes()[12..]).unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        let (recent2, older2, _) = paged(&idx, &root, "").expect("a page after completion");
        assert_eq!(recent2.last().unwrap()["done"], json!(true));
        let (older_page, _, _) = paged(&idx, &root, older2.as_deref().unwrap_or("")).unwrap();
        assert_eq!(
            [older_page, recent2].concat(),
            history(&root),
            "the complete journal replays whole"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A single journal record larger than PAGE_BYTES must not panic while pruning the tail cache.
    #[test]
    fn an_oversized_single_record_pages_without_panicking() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-huge-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(root.join("log")).unwrap();
        let mut text = String::new();
        text.push_str(&json!({"kind": "user", "text": "big", "ts": 1, "images": 0}).to_string());
        text.push('\n');
        text.push_str(
            &json!({"kind": "assistant", "text": "x".repeat(PAGE_BYTES as usize + 4096), "ts": 2})
                .to_string(),
        );
        text.push('\n');
        fs::write(root.join("log").join("journal.jsonl"), &text).unwrap();
        let idx = HistoryIndex::new();
        let (recent, older, _) = paged(&idx, &root, "").expect("a page");
        assert!(older.is_none());
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0]["text"], json!("big"));
        assert_eq!(recent[1]["type"], "assistant");
        let _ = fs::remove_dir_all(&root);
    }

    /// A missing journal is an empty newest page; only a cursor asks for the conversation-changed error.
    #[test]
    fn a_missing_journal_is_an_empty_page_without_a_cursor() {
        let root = std::env::temp_dir().join(format!(
            "handfree-pages-missing-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        fs::create_dir_all(&root).unwrap();
        let idx = HistoryIndex::new();
        let (recent, older, previews) = paged(&idx, &root, "").expect("an empty page");
        assert!(recent.is_empty() && older.is_none() && previews.is_empty());
        assert!(paged(&idx, &root, "1:0").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_shell_command_runs_and_returns_its_output() {
        let root = std::env::temp_dir().join(format!(
            "handfree-shell-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        std::fs::create_dir_all(&root).expect("a temp session");
        let controller = Controller::open(&root, &root).expect("a controller");
        let out = controller
            .shell("echo hello-shell", false)
            .expect("a command");
        assert_eq!(out["rc"], 0, "{out}");
        assert!(
            out["output"]
                .as_str()
                .unwrap_or_default()
                .contains("hello-shell"),
            "{out}"
        );
        assert_eq!(out["shared"], false);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_command_is_refused() {
        let root = std::env::temp_dir().join(format!(
            "handfree-shell-empty-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        std::fs::create_dir_all(&root).expect("a temp session");
        let controller = Controller::open(&root, &root).expect("a controller");
        assert!(controller.shell("   ", false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

    fn temp_session(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "handfree-{tag}-{}-{}",
            std::process::id(),
            crate::home::uuid4_hex()
        ));
        std::fs::create_dir_all(&root).expect("a temp session");
        root
    }

    #[test]
    fn a_model_switch_is_visible_in_controller_state_immediately() {
        let _home = crate::settings::test_home::scratch_home("configure-model-state");
        let root = temp_session("configure-model-state");
        std::fs::write(
            root.join("config.json"),
            json!({
                "provider": "openai-chat",
                "model": "old-model",
                "api_base": "https://example.test/v1",
                "auth": "api_key",
                "api_key_env": "TEST_KEY"
            })
            .to_string(),
        )
        .unwrap();
        let controller = Controller::open(&root, &root).expect("a controller");
        assert_eq!(controller.state()["model"], json!("old-model"));
        controller
            .configure("model", &json!("new-model"))
            .expect("switch the model");
        assert_eq!(controller.state()["model"], json!("new-model"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A message queued with images while the turn runs shows a preview picture from `.state/queue/images`;
    /// taking the message back deletes that picture with the queue entry, so nothing is left behind.
    #[test]
    fn a_queued_message_takes_its_preview_picture_away_when_it_is_taken_back() {
        let root = temp_session("queue-picture");
        let controller = Controller::open(&root, &root).expect("a controller");
        lock(&controller.inner).state.busy = true;
        let result = controller
            .send(
                "look at this",
                vec![("clipboard".into(), PNG.to_vec())],
                "queue",
            )
            .expect("a queued send");
        assert_eq!(result, "queued");
        let pictures = queue_picture_dir(&root);
        assert_eq!(
            fs::read_dir(&pictures).expect("preview pictures").count(),
            1,
            "one preview picture while the message waits"
        );
        controller.unqueue("look at this", "").expect("taken back");
        assert!(
            fs::read_dir(&pictures)
                .into_iter()
                .flatten()
                .flatten()
                .next()
                .is_none(),
            "the preview picture goes with the message"
        );
        assert!(lock(&controller.inner).waiting.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Dropping one waiting entry removes only the pictures that entry names.
    #[test]
    fn a_dropped_queue_entry_removes_only_its_own_picture() {
        let root = temp_session("queue-pictures");
        let pictures = queue_picture_dir(&root);
        fs::create_dir_all(&pictures).expect("picture folder");
        fs::write(pictures.join("0001.png"), PNG).expect("first picture");
        fs::write(pictures.join("0002.png"), PNG).expect("second picture");
        let removed = json!({
            "text": "look at this",
            "images": [{"name": "clipboard", "picture": "0001.png"}]
        });
        remove_queue_pictures(&root, &[removed]);
        assert!(
            !pictures.join("0001.png").exists(),
            "the removed entry's picture is gone"
        );
        assert!(
            pictures.join("0002.png").exists(),
            "another waiting message keeps its picture"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A preview left by a process that ended mid-turn is swept when the session is opened, but a fresh one
    /// that may still belong to another window's queue is left alone.
    #[test]
    fn opening_a_session_sweeps_only_stale_queue_pictures() {
        use std::time::{Duration, SystemTime};
        let root = temp_session("queue-stale");
        let pictures = queue_picture_dir(&root);
        fs::create_dir_all(&pictures).expect("picture folder");
        let old = pictures.join("0001.png");
        let fresh = pictures.join("0002.png");
        fs::write(&old, PNG).expect("old picture");
        fs::write(&fresh, PNG).expect("fresh picture");
        let aged = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
        fs::OpenOptions::new()
            .write(true)
            .open(&old)
            .expect("old picture")
            .set_modified(aged)
            .expect("backdated");
        let controller = Controller::open(&root, &root).expect("a controller");
        assert!(!old.exists(), "a day-old preview is cleared on open");
        assert!(fresh.exists(), "a fresh preview may still be in use");
        drop(controller);
        let _ = std::fs::remove_dir_all(&root);
    }
}
