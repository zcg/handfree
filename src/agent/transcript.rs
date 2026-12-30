//! What the agent reads out of transcript items: images, sizes, and what an edit did.

use base64::Engine;
use serde_json::{Map, Value, json};
use std::collections::HashSet;

const IMAGE_TOKENS_EST: i64 = 1500;
const IMAGE_TYPES: [&str; 3] = ["input_image", "image", "image_url"];
/// Text a model may add beside the images it views ("[screenshot of ...]").
const VIEW_LABEL_CHARS: usize = 400;

pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    let total = text.chars().count();
    if limit == 0 || total <= limit {
        return text.to_string();
    }
    let head = limit / 2;
    let tail = limit - head;
    let where_ = full_path
        .map(|p| format!("; full output: {p}"))
        .unwrap_or_default();
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text.chars().skip(total - tail).collect();
    format!(
        "{head_text}\n…[{} chars truncated{where_}]…\n{tail_text}",
        total - head - tail
    )
}

/// The one tool, bash; its description names the account commands run as.
pub fn tool_specs(user: &str, configured_shell: Option<&str>) -> Value {
    // The tool is called `bash` for every shell, because that is the name the transcript, the journal and the
    // goldens use; what the description promises is the shell the command really runs in.
    let shell = crate::platform::shell_label(configured_shell);
    let background = crate::platform::background_hint(configured_shell);
    json!([{
        "type": "function",
        "name": "bash",
        "description": format!("Run a shell command ({shell}) as {user} in the workdir from config.json. Returns combined stdout+stderr and the exit code; the process group is killed after timeout_s seconds (default from config.json). For a job that should keep running, start it detached and log to a file: {background}  then read LOG later."),
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"},
                "description": {
                    "type": "string",
                    "description": "Required: a clear, concise description of what this command does, in active voice and in the person's language. Never use words like 'complex' or 'risk'; just describe what it does. Use plain words, not internal reasoning. Do not echo the command's text, flags or file paths: the person often reads this description without seeing the command. For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English words, or similarly concise in the person's language): ls → 'List files in current directory'; git status → 'Show working tree status'; npm install → 'Install package dependencies'. For commands harder to parse at a glance (pipes, obscure flags, etc.), add enough context to clarify what they do: find . -name '*.tmp' -delete → 'Find and delete temporary files recursively'; git reset --hard origin/main → 'Discard all local changes and match remote main'; curl -s url | jq '.data[]' → 'Fetch JSON from URL and extract data array elements'."
                }
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }
    }])
}

/// Why a tool call cannot run as given. Streamed tool inputs can arrive truncated or mistyped.
pub fn invalid_arguments(name: &str, args: &Value) -> Option<String> {
    let Value::Object(map) = args else {
        return Some(format!(
            "{name}: arguments must be a JSON object; nothing was run"
        ));
    };
    if name == "bash" && !map.get("command").is_some_and(Value::is_string) {
        let received: String = crate::pyjson::default(args).chars().take(500).collect();
        return Some(format!(
            "{name}: missing or invalid argument(s) command; nothing was run. Received: {received}"
        ));
    }
    if name == "bash" {
        let ok = match map.get("timeout_s") {
            None | Some(Value::Null) | Some(Value::Number(_)) | Some(Value::Bool(_)) => true,
            Some(Value::String(s)) => {
                !s.trim().is_empty() && s.trim().chars().all(|c| c.is_ascii_digit())
            }
            _ => false,
        };
        if !ok {
            return Some("bash: timeout_s must be a number of seconds; nothing was run".into());
        }
    }
    None
}

fn strip_images(v: &Value, images: &mut i64) -> Value {
    match v {
        Value::Object(obj) => {
            if obj
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| IMAGE_TYPES.contains(&t))
            {
                *images += 1;
                return json!({"type": obj["type"]});
            }
            Value::Object(
                obj.iter()
                    .map(|(k, x)| (k.clone(), strip_images(x, images)))
                    .collect(),
            )
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|x| strip_images(x, images)).collect())
        }
        other => other.clone(),
    }
}

/// (JSON characters without image data, number of images): an image is hundreds of KB of base64 but only a thousand
/// or two tokens, so a context estimate scaled by size must leave images out.
pub fn text_size(items: &[Value]) -> (usize, i64) {
    let mut images = 0;
    let stripped = strip_images(&Value::Array(items.to_vec()), &mut images);
    (crate::pyjson::unicode(&stripped).chars().count(), images)
}

/// The context after an edit, from the context before it: text scaled by its size, images counted.
pub fn estimate_tokens(t0: i64, before: &[Value], after: &[Value]) -> (Option<i64>, i64, i64) {
    let ((b, bi), (a, ai)) = (text_size(before), text_size(after));
    if t0 == 0 || b == 0 {
        return (None, bi, ai);
    }
    let text = (t0 - bi * IMAGE_TOKENS_EST).max(0) as f64;
    let est = text * a as f64 / b as f64 + (ai * IMAGE_TOKENS_EST) as f64;
    (Some(round_half_even(est)), bi, ai)
}

fn round_half_even(x: f64) -> i64 {
    let r = x.round();
    if (x - x.trunc()).abs() == 0.5 && r as i64 % 2 != 0 {
        (r - x.signum()) as i64
    } else {
        r as i64
    }
}

/// An image part's data (a data: URL, base64, or a URL), whichever of the three formats it is in.
pub fn image_payload(part: &Map<String, Value>) -> String {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        v if !crate::config::truthy(v) => String::new(),
        v => crate::pyjson::default(v),
    };
    if part.get("type").and_then(Value::as_str) == Some("image") {
        let src = part.get("source").cloned().unwrap_or(Value::Null);
        return if crate::config::truthy(&src["data"]) {
            text(&src["data"])
        } else {
            text(&src["url"])
        };
    }
    let url = part.get("image_url").cloned().unwrap_or(Value::Null);
    if url.is_object() {
        text(&url["url"])
    } else {
        text(&url)
    }
}

/// {"kb", "w", "h"} of a base64 image (width and height when its header gives them).
pub fn image_size(payload: &str) -> Value {
    let b64 = if payload.starts_with("data:") {
        payload.split_once("base64,").map_or(payload, |(_, d)| d)
    } else {
        payload
    };
    // Python's `len(b64)` and `b64[:87_384]` both count characters; a byte count here misreports a payload that
    // is not ASCII and, worse, cuts a multi-byte character in half at the 87_384 mark (a panic).
    let mut out = json!({"kb": b64.chars().count() * 3 / 4 / 1024});
    let mut head_b64: String = b64.chars().take(87_384).collect();
    while !head_b64.len().is_multiple_of(4) {
        head_b64.push('=');
    }
    let Ok(head) = base64::engine::general_purpose::STANDARD.decode(head_b64.as_bytes()) else {
        return out;
    };
    let be = |s: &[u8]| s.iter().fold(0u64, |acc, b| acc << 8 | u64::from(*b));
    let le = |s: &[u8]| s.iter().rev().fold(0u64, |acc, b| acc << 8 | u64::from(*b));
    if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.len() >= 24 {
        out["w"] = json!(be(&head[16..20]));
        out["h"] = json!(be(&head[20..24]));
    } else if (head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a")) && head.len() >= 10 {
        out["w"] = json!(le(&head[6..8]));
        out["h"] = json!(le(&head[8..10]));
    } else if head.starts_with(b"\xff\xd8\xff") {
        let mut i = 2;
        while i + 9 < head.len() && head[i] == 0xFF {
            let marker = head[i + 1];
            let length = be(&head[i + 2..i + 4]) as usize;
            if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
                out["h"] = json!(be(&head[i + 5..i + 7]));
                out["w"] = json!(be(&head[i + 7..i + 9]));
                break;
            }
            i += 2 + length;
        }
    }
    out
}

#[derive(PartialEq, Clone, Debug)]
enum Token {
    Text(String),
    Image(String),
    UserFields(String),
    Other(String),
}

/// A transcript flattened for comparing two versions of it. A string content and a list of one text block are the
/// same text, so turning one into the other is not a change.
fn edit_tokens(value: &Value, out: &mut Vec<Token>) {
    match value {
        Value::String(s) => out.push(Token::Text(s.clone())),
        Value::Array(items) => items.iter().for_each(|v| edit_tokens(v, out)),
        Value::Object(obj) => {
            let kind = obj.get("type");
            let kind_str = kind.and_then(Value::as_str);
            if kind_str.is_some_and(|t| IMAGE_TYPES.contains(&t)) {
                out.push(Token::Image(image_payload(obj)));
            } else if matches!(kind, None | Some(Value::Null))
                || matches!(kind_str, Some("text" | "input_text" | "output_text"))
            {
                if let (Some(Value::String(text)), false) =
                    (obj.get("text"), obj.contains_key("content"))
                {
                    out.push(Token::Text(text.clone()));
                    return;
                }
                own_fields(obj, out);
            } else {
                own_fields(obj, out);
            }
        }
        Value::Null => {}
        other => out.push(Token::Other(crate::pyjson::default(other))),
    }
}

fn own_fields(obj: &Map<String, Value>, out: &mut Vec<Token>) {
    let own: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| *k != "content")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let text = crate::pyjson::unicode(&crate::compaction::sorted_keys(&Value::Object(own.clone())));
    let message = match own.get("type") {
        None | Some(Value::Null) => true,
        Some(t) => t == "message",
    };
    let user = own.get("role").and_then(Value::as_str) == Some("user") && message;
    out.push(if user {
        Token::UserFields(text)
    } else {
        Token::Other(text)
    });
    edit_tokens(obj.get("content").unwrap_or(&Value::Null), out);
}

/// A user image with optional text, independent of the journal's label limit and image deduplication.
pub fn image_message(item: &Value) -> bool {
    if item["role"] != "user" || !matches!(item["type"].as_str(), None | Some("message")) {
        return false;
    }
    let mut parts = Vec::new();
    edit_tokens(item.get("content").unwrap_or(&Value::Null), &mut parts);
    parts.iter().any(|t| matches!(t, Token::Image(_)))
        && parts
            .iter()
            .all(|t| matches!(t, Token::Image(_) | Token::Text(_)))
}

/// When an edit only puts images into the transcript, the way the prompt tells the model to view one, the new
/// images' sizes; None when it changed anything else.
pub fn viewed_images(before: &[Value], after: &[Value]) -> Option<Vec<Value>> {
    let (mut a, mut b) = (Vec::new(), Vec::new());
    edit_tokens(&Value::Array(before.to_vec()), &mut a);
    edit_tokens(&Value::Array(after.to_vec()), &mut b);
    let had: HashSet<&String> = a
        .iter()
        .filter_map(|t| {
            if let Token::Image(d) = t {
                Some(d)
            } else {
                None
            }
        })
        .collect();
    let added: Vec<String> = b
        .iter()
        .filter_map(|t| {
            if let Token::Image(d) = t {
                Some(d)
            } else {
                None
            }
        })
        .filter(|d| !had.contains(d))
        .cloned()
        .collect();
    if added.is_empty() {
        return None;
    }
    let a: Vec<&Token> = a.iter().filter(|t| !matches!(t, Token::Image(_))).collect();
    let b: Vec<&Token> = b.iter().filter(|t| !matches!(t, Token::Image(_))).collect();
    let (mut i, mut label) = (0, 0);
    for t in b {
        if i < a.len() && t == a[i] {
            i += 1;
        } else if let Token::Text(s) = t {
            label += s.chars().count();
        } else if !matches!(t, Token::UserFields(_)) {
            return None;
        }
    }
    if i < a.len() || label > VIEW_LABEL_CHARS {
        return None;
    }
    Some(added.iter().map(|d| image_size(d)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X2: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x02\x08\x02\0\0\0";

    fn png_url() -> String {
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(PNG_1X2)
        )
    }

    #[test]
    fn image_size_reads_png_dimensions() {
        let size = image_size(&png_url());
        assert_eq!(size["w"], 1);
        assert_eq!(size["h"], 2);
    }

    #[test]
    fn adding_an_image_is_viewing_it_but_rewriting_text_is_not() {
        let msg = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]});
        let image = json!({"type": "input_image", "image_url": png_url()});
        let viewed = json!({"type": "message", "role": "user", "content": [image, {"type": "input_text", "text": "[shot]"}]});
        assert_eq!(
            viewed_images(std::slice::from_ref(&msg), &[msg.clone(), viewed])
                .unwrap()
                .len(),
            1
        );
        let edited = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "bye"}]});
        assert!(viewed_images(std::slice::from_ref(&msg), &[edited]).is_none());
    }

    #[test]
    fn invalid_arguments_name_the_problem() {
        assert!(
            invalid_arguments("bash", &json!([]))
                .unwrap()
                .contains("must be a JSON object")
        );
        assert!(
            invalid_arguments("bash", &json!({"command": 1}))
                .unwrap()
                .contains("command")
        );
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "x"})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "30"})).is_none());
    }

    #[test]
    fn estimate_scales_text_and_counts_images() {
        let before = vec![json!({"text": "x".repeat(100)})];
        let after = vec![json!({"text": "x".repeat(50)})];
        let (est, _, _) = estimate_tokens(1000, &before, &after);
        assert!(est.unwrap() < 1000);
    }

    /// The description promises the shell the command really runs in, and the background-job idiom of that shell.
    #[test]
    fn the_description_follows_the_configured_shell() {
        let ps = tool_specs("me", Some("pwsh"))[0]["description"]
            .as_str()
            .unwrap()
            .to_string();
        // `pwsh` and `cmd` are found through the PATH, so on a system without them the description names the shell
        // the command really runs in, which is the POSIX one. The PowerShell and cmd wording is Windows-only.
        if cfg!(windows) {
            assert!(ps.contains("pwsh -NoProfile -Command"), "{ps}");
            assert!(ps.contains("Start-Process"), "{ps}");
            assert!(!ps.contains("nohup"), "{ps}");
        }

        let bash = tool_specs("me", Some("bash"))[0]["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(bash.contains("bash -lc"), "{bash}");
        assert!(bash.contains("nohup CMD > LOG 2>&1 &"), "{bash}");

        if cfg!(windows) {
            let cmd = tool_specs("me", Some("cmd"))[0]["description"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(cmd.contains("cmd /c"), "{cmd}");
            assert!(cmd.contains("start /b"), "{cmd}");
        }

        // The tool keeps its name, and the rest of the wording is FreeHand's.
        for spec in [
            tool_specs("me", Some("pwsh")),
            tool_specs("me", Some("bash")),
        ] {
            assert_eq!(spec[0]["name"], "bash");
            let d = spec[0]["description"].as_str().unwrap();
            assert!(d.contains("as me in the workdir from config.json"), "{d}");
            assert!(
                d.contains("combined stdout+stderr and the exit code"),
                "{d}"
            );
        }
    }
}
