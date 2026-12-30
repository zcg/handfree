//! Claude through the Messages API, spoken directly over HTTP the way the official SDK's streaming helper does it
//! (`POST /v1/messages?beta=true`, events accumulated into the final message). The transcript is the `messages`
//! list; assistant turns are kept exactly as returned, thinking blocks and signatures included.
//!
//! Adaptive thinking, the model's maximum output, harness notes as mid-conversation system messages where the model
//! takes them, and prompt-cache breakpoints where the last requests ended.

use super::{
    Digest, Exchange, IMAGE_REMOVED, Request, SendError, ToolCall, data_url, deployment, http,
    response_timeout, stall_timeout,
};
use crate::calltrace::mark_cache_points;
use crate::config::truthy;
use crate::pyjson;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

const MAX_TOKENS: i64 = 128000;
const CACHE_BREAKPOINTS: usize = 4;
const VERSION: &str = "2023-06-01";
const SYSTEM_MESSAGES: [&str; 9] = [
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-mythos",
];
const NO_ADAPTIVE_THINKING: [&str; 7] = [
    "claude-haiku-4-5",
    "claude-sonnet-4-5",
    "claude-opus-4-5",
    "claude-opus-4-1",
    "claude-opus-4-0",
    "claude-sonnet-4-0",
    "claude-3",
];

/// The Claude model name inside a gateway's (my-gateway-claude-opus-5-5 -> claude-opus-5-5).
pub fn claude_name(model: &str) -> &str {
    model.find("claude-").map_or(model, |i| &model[i..])
}

/// Whether the model takes mid-conversation system messages.
pub fn takes_system(model: &str) -> bool {
    let name = claude_name(model).to_lowercase();
    if SYSTEM_MESSAGES.iter().any(|p| name.starts_with(p)) {
        return true;
    }
    for family in [
        "claude-opus-",
        "claude-sonnet-",
        "claude-haiku-",
        "claude-fable-",
    ] {
        if let Some(rest) = name.strip_prefix(family) {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            return digits.len() >= 2 || digits.chars().next().is_some_and(|c| c >= '6');
        }
    }
    false
}

pub fn user(parts: &[Value]) -> Value {
    let content: Vec<Value> = parts
        .iter()
        .map(|p| match (p["type"].as_str(), data_url(p["image_url"].as_str().unwrap_or(""))) {
            (Some("input_image"), Some((media, data))) => {
                json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}})
            }
            _ => json!({"type": "text", "text": p.get("text").cloned().unwrap_or_else(|| json!(""))}),
        })
        .collect();
    json!({"role": "user", "content": content})
}

/// A mid-conversation system message where the model takes one: only after a user message (one right after a
/// system message is merged into it). Anywhere else the note is user text.
pub fn add_note(items: &mut Vec<Value>, model: &str, text: &str) {
    let system = takes_system(model);
    let last_role = items
        .last()
        .map(|l| l["role"].clone())
        .unwrap_or(Value::Null);
    if system && last_role == "system" && items.last().is_some_and(|l| l["content"].is_string()) {
        if let Some(last) = items.last_mut() {
            let before = last["content"].as_str().unwrap_or_default().to_string();
            last["content"] = json!(format!("{before}\n{text}"));
        }
    } else if system && last_role == "user" {
        items.push(json!({"role": "system", "content": text}));
    } else {
        items.push(json!({"role": "user", "content": [{"type": "text", "text": text}]}));
    }
}

fn tool_use_ids(item: &Value) -> Vec<Value> {
    if item["role"] != "assistant" {
        return Vec::new();
    }
    item["content"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| b["id"].clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Missing results go in a user message right after their assistant message (the API merges it with the user
/// message that follows, so the tool_result blocks come first, as they must).
pub fn pair_calls(items: &mut Vec<Value>, text: &str) -> usize {
    let missing: HashSet<String> = open_calls(items).iter().map(pyjson::default).collect();
    let mut added = 0;
    let mut i = 0;
    while i < items.len() {
        let blocks: Vec<Value> = tool_use_ids(&items[i])
            .into_iter()
            .filter(|t| missing.contains(&pyjson::default(t)))
            .map(|t| json!({"type": "tool_result", "tool_use_id": t, "content": text, "is_error": true}))
            .collect();
        if !blocks.is_empty() {
            added += blocks.len();
            items.insert(i + 1, json!({"role": "user", "content": blocks}));
            i += 1;
        }
        i += 1;
    }
    added
}

pub fn open_calls(items: &[Value]) -> Vec<Value> {
    let answered: HashSet<String> = items
        .iter()
        .filter(|i| i["role"] == "user")
        .flat_map(|i| i["content"].as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "tool_result")
        .map(|b| pyjson::default(&b["tool_use_id"]))
        .collect();
    items
        .iter()
        .flat_map(tool_use_ids)
        .filter(|id| !answered.contains(&pyjson::default(id)))
        .collect()
}

/// Messages that get an explicit prompt-cache breakpoint: where each of the last three requests ended. A read only
/// finds an entry written at an earlier breakpoint within about 20 blocks, so when the transcript is edited near its
/// end, a breakpoint where an earlier request ended leaves an entry from before the edit.
pub fn cache_points(ends: &[usize], messages: &[Value]) -> Vec<usize> {
    let cacheable = |m: &Value| {
        let Some(c) = m["content"].as_array().filter(|c| !c.is_empty()) else {
            return false;
        };
        if !matches!(m["role"].as_str(), Some("user" | "assistant")) {
            return false;
        }
        let last = &c[c.len() - 1];
        last.is_object()
            && !matches!(
                last["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
            && !(last["type"] == "text" && !truthy(&last["text"]))
            && last.get("cache_control").is_none()
    };
    let used = messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|b| b.get("cache_control").is_some())
        .count();
    let mut sorted: Vec<usize> = ends
        .iter()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    let mut points: Vec<usize> = Vec::new();
    for end in sorted {
        if points.len() as i64 >= CACHE_BREAKPOINTS as i64 - 1 - used as i64 {
            break;
        }
        let mut i = (end as i64 - 1).min(messages.len() as i64 - 2);
        while i >= 0 && !cacheable(&messages[i as usize]) {
            i -= 1;
        }
        if i >= 0 && !points.contains(&(i as usize)) {
            points.push(i as usize);
        }
    }
    points.sort_unstable();
    points
}

fn clean_block(block: &Value) -> Value {
    match block {
        Value::Object(obj) => Value::Object(
            obj.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

pub fn digest(resp: &Value, keep_reasoning: bool) -> Digest {
    let blocks: Vec<Value> = resp["output"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|b| {
            keep_reasoning || !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))
        })
        .map(clean_block)
        .collect();
    let text: String = blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap_or_default())
        .collect();
    let cut = matches!(
        resp["stop_reason"].as_str(),
        Some("max_tokens" | "refusal" | "model_context_window_exceeded")
    );
    let calls = blocks
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| ToolCall {
            call_id: b["id"].clone(),
            name: b["name"].clone(),
            arguments: pyjson::default(&b["input"]),
            invalid: cut.then(|| {
                "the response was cut off before this call was complete; it was not run".to_string()
            }),
        })
        .collect();
    let items = if blocks.is_empty() {
        Vec::new()
    } else {
        vec![json!({"role": "assistant", "content": blocks})]
    };
    Digest { items, calls, text }
}

fn strip_image_blocks(content: &[Value], removed: &mut usize) -> Vec<Value> {
    content
        .iter()
        .map(|b| {
            if b["type"] == "image" {
                *removed += 1;
                json!({"type": "text", "text": IMAGE_REMOVED})
            } else if b["type"] == "tool_result" && b["content"].is_array() {
                let mut b = b.clone();
                b["content"] = Value::Array(strip_image_blocks(
                    b["content"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                    removed,
                ));
                b
            } else {
                b.clone()
            }
        })
        .collect()
}

pub fn strip_images(items: &mut [Value]) -> usize {
    let mut removed = 0;
    for it in items.iter_mut() {
        if let Some(content) = it["content"].as_array().cloned() {
            it["content"] = Value::Array(strip_image_blocks(&content, &mut removed));
        }
    }
    removed
}

pub fn strip_reasoning(items: &mut [Value]) -> usize {
    let mut removed = 0;
    for it in items.iter_mut() {
        if it["role"] != "assistant" {
            continue;
        }
        if let Some(content) = it.get_mut("content").and_then(Value::as_array_mut) {
            let before = content.len();
            content
                .retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
            removed += before - content.len();
        }
    }
    removed
}

/// What of the transcript can go out; the transcript itself keeps everything. The API rejects a thinking block
/// without its signature, redacted thinking without data, an empty text block, and a message left with no content.
/// Consecutive user messages made only of tool results go out as one; the transcript keeps one per result.
///
/// Anthropic's own API joins them itself. An Anthropic-compatible endpoint that does not finds the later results of
/// parallel calls missing from the message after the calls and refuses every request of the session (FreeHand #298).
fn joined_results(messages: Vec<Value>) -> Vec<Value> {
    let results = |m: &Value| {
        m["role"] == "user"
            && m["content"]
                .as_array()
                .is_some_and(|c| !c.is_empty() && c.iter().all(|b| b["type"] == "tool_result"))
    };
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for message in messages {
        if out.last().is_some_and(results) && results(&message) {
            let last = out.last_mut().expect("checked by is_some_and");
            let mut content = last["content"].as_array().cloned().unwrap_or_default();
            content.extend(message["content"].as_array().cloned().unwrap_or_default());
            last["content"] = Value::Array(content);
        } else {
            out.push(message);
        }
    }
    out
}

fn sendable(items: &[Value]) -> Vec<Value> {
    let ok = |b: &Value| match b["type"].as_str() {
        _ if !b.is_object() => true,
        Some("thinking") => truthy(&b["signature"]),
        Some("redacted_thinking") => truthy(&b["data"]),
        Some("text") => truthy(&b["text"]),
        _ => true,
    };
    let mut out = Vec::new();
    for m in items {
        match &m["content"] {
            Value::Array(c) => {
                let kept: Vec<Value> = c.iter().filter(|b| ok(b)).cloned().collect();
                if kept.is_empty() {
                    continue;
                }
                if kept.len() == c.len() {
                    out.push(m.clone());
                } else {
                    let mut m = m.clone();
                    m["content"] = Value::Array(kept);
                    out.push(m);
                }
            }
            c if !truthy(c) => continue,
            _ => out.push(m.clone()),
        }
    }
    out
}

pub fn tools(specs: &Value) -> Value {
    Value::Array(
        specs
            .as_array()
            .map(|specs| {
                specs
                    .iter()
                    .map(|t| json!({"name": t["name"], "description": t["description"], "input_schema": t["parameters"], "eager_input_streaming": true}))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

pub fn params(req: &Request) -> Value {
    let cfg = req.cfg;
    let model = cfg.model();
    let old = NO_ADAPTIVE_THINKING
        .iter()
        .any(|p| claude_name(&model).starts_with(p));
    let max_tokens = cfg
        .number("max_output_tokens")
        .map_or(if old { 64000 } else { MAX_TOKENS }, |n| n as i64);
    let messages = joined_results(sendable(req.items));
    let system = takes_system(&model);
    // A system message must precede an assistant message or end the list; any other goes as user text on the wire.
    let messages: Vec<Value> = messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let stays =
                system && (i + 1 == messages.len() || messages[i + 1]["role"] == "assistant");
            if m["role"] == "system" && !stays {
                let mut m = m.clone();
                m["role"] = json!("user");
                m
            } else {
                m.clone()
            }
        })
        .collect();
    let mut params = json!({
        "model": deployment(&model, cfg.get("accounts")),
        "max_tokens": max_tokens,
        "system": req.prompt,
        "messages": messages,
        "tools": tools(req.tools),
        "cache_control": {"type": "ephemeral"},
    });
    if !old {
        let mut thinking = json!({"type": "adaptive"});
        if cfg.is_set("reasoning_summary") {
            thinking["display"] = json!("summarized");
        }
        params["thinking"] = thinking;
        params["output_config"] = json!({"effort": cfg.text_or("reasoning_effort", "medium")});
    }
    if !cfg.flag("parallel_tool_calls", true) {
        params["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
    }
    params
}

/// A JSON error body as the SDK hands it on: parsed, and written again by Python's json.dumps.
fn sdk_body(body: &str) -> String {
    match serde_json::from_str::<Value>(body) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => pyjson::default(&v),
        _ => body.to_string(),
    }
}

/// Partial-mode JSON as the SDK parses a tool input still streaming in; a complete document parses as it is.
fn parse_tool_input(buf: &str) -> Value {
    serde_json::from_str(buf).unwrap_or_else(|_| json!({}))
}

/// The message the stream builds, event by event, as the SDK's accumulator does.
struct Snapshot {
    message: Value,
    json_bufs: BTreeMap<usize, String>,
}

impl Snapshot {
    fn apply(&mut self, event: &Value) {
        match event["type"].as_str() {
            Some("content_block_start") => {
                if let Some(content) = self.message["content"].as_array_mut() {
                    content.push(event["content_block"].clone());
                }
                if event["content_block"]["type"] == "fallback" {
                    self.message["model"] = event["content_block"]["to"]["model"].clone();
                }
            }
            Some("content_block_delta") => {
                let index = event["index"].as_u64().unwrap_or(0) as usize;
                let delta = &event["delta"];
                let Some(content) = self.message["content"].get_mut(index) else {
                    return;
                };
                let append = |content: &mut Value, key: &str, piece: &Value| {
                    let before = content[key].as_str().unwrap_or_default().to_string();
                    content[key] = json!(before + piece.as_str().unwrap_or_default());
                };
                match delta["type"].as_str() {
                    Some("text_delta") if content["type"] == "text" => {
                        append(content, "text", &delta["text"])
                    }
                    Some("input_json_delta") => {
                        let buf = self.json_bufs.entry(index).or_default();
                        buf.push_str(delta["partial_json"].as_str().unwrap_or_default());
                        if !buf.is_empty() {
                            content["input"] = parse_tool_input(buf);
                        }
                    }
                    Some("citations_delta") if content["type"] == "text" => {
                        if let Some(list) = content["citations"].as_array_mut() {
                            list.push(delta["citation"].clone());
                        } else {
                            content["citations"] = json!([delta["citation"]]);
                        }
                    }
                    Some("thinking_delta") if content["type"] == "thinking" => {
                        append(content, "thinking", &delta["thinking"])
                    }
                    Some("signature_delta") if content["type"] == "thinking" => {
                        content["signature"] = delta["signature"].clone()
                    }
                    Some("compaction_delta") if content["type"] == "compaction" => {
                        content["content"] = delta["content"].clone();
                        content["encrypted_content"] = delta["encrypted_content"].clone();
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                let delta = &event["delta"];
                let m = &mut self.message;
                m["stop_reason"] = delta["stop_reason"].clone();
                m["stop_sequence"] = delta["stop_sequence"].clone();
                m["stop_details"] = delta["stop_details"].clone();
                if !delta["container"].is_null() {
                    m["container"] = delta["container"].clone();
                }
                let usage = &event["usage"];
                m["usage"]["output_tokens"] = usage["output_tokens"].clone();
                if !event["context_management"].is_null() {
                    m["context_management"] = event["context_management"].clone();
                }
                if !event["input_transformations"].is_null() {
                    m["input_transformations"] = event["input_transformations"].clone();
                }
                for key in [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                    "server_tool_use",
                    "output_tokens_details",
                    "iterations",
                    "fallback_credit",
                ] {
                    if !usage[key].is_null() {
                        m["usage"][key] = usage[key].clone();
                    }
                }
            }
            _ => {}
        }
    }
}

/// Passes streamed events on in the Responses event names the display understands.
fn relay(
    ex: &mut dyn Exchange,
    event: &Value,
    kinds: &mut BTreeMap<i64, String>,
) -> Result<(), SendError> {
    let index = event["index"].as_i64().unwrap_or(0);
    match event["type"].as_str() {
        Some("content_block_start") => {
            let kind = event["content_block"]["type"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if kind == "thinking" {
                ex.on_stream("response.reasoning_summary_part.added", &json!({}))?;
            }
            kinds.insert(index, kind);
        }
        Some("content_block_delta") => match event["delta"]["type"].as_str() {
            Some("text_delta") => ex.on_stream(
                "response.output_text.delta",
                &json!({"delta": event["delta"]["text"]}),
            )?,
            Some("thinking_delta") => ex.on_stream(
                "response.reasoning_summary_text.delta",
                &json!({"delta": event["delta"]["thinking"]}),
            )?,
            _ => {}
        },
        Some("content_block_stop") => {
            let kind = if kinds.get(&index).map(String::as_str) == Some("thinking") {
                "response.reasoning_summary_part.done"
            } else {
                "response.output_item.done"
            };
            ex.on_stream(kind, &json!({}))?;
        }
        Some("message_stop") => ex.on_stream("response.completed", &json!({}))?,
        _ => {}
    }
    if ex.cancelled() {
        return Err(SendError::Cancelled);
    }
    Ok(())
}

fn read_stream(
    reader: impl std::io::BufRead,
    stall_s: f64,
    ex: &mut dyn Exchange,
) -> Result<Value, SendError> {
    let mut snapshot: Option<Snapshot> = None;
    let mut kinds = BTreeMap::new();
    let mut watch = super::sse::StallWatch::new(stall_s);
    super::sse::for_each(reader, Some(&mut watch), |event, data| {
        match event {
            None | Some("ping") => return Ok(false),
            Some("error") => {
                let body = sdk_body(data);
                return Err(SendError::Status {
                    status: 200,
                    body,
                    retry_after: None,
                });
            }
            _ => {}
        }
        if data.is_empty() {
            return Ok(false);
        }
        let parsed: Value = serde_json::from_str(data)
            .map_err(|e| SendError::Interrupted(format!("an event could not be read ({e})")))?;
        match snapshot.as_mut() {
            None if parsed["type"] == "message_start" => {
                let mut message = parsed["message"].clone();
                if !message["content"].is_array() {
                    message["content"] = json!([]);
                }
                snapshot = Some(Snapshot {
                    message,
                    json_bufs: BTreeMap::new(),
                });
            }
            None => {
                return Err(SendError::Interrupted(format!(
                    "unexpected event order, got {} before \"message_start\"",
                    parsed["type"]
                )));
            }
            Some(s) => s.apply(&parsed),
        }
        relay(ex, &parsed, &mut kinds)?;
        Ok(false)
    })?;
    let mut message = snapshot
        .map(|s| s.message)
        .ok_or_else(|| SendError::Interrupted("the stream ended before message_start".into()))?;
    // The SDK hands its models on with their fields in declaration order, which is alphabetical.
    if let Some(blocks) = message["content"].as_array_mut() {
        for block in blocks.iter_mut() {
            *block = sorted_fields(block);
        }
    }
    message["stop_details"] = sorted_fields(&message["stop_details"]);
    Ok(message)
}

fn sorted_fields(value: &Value) -> Value {
    match value {
        Value::Object(obj) => {
            let mut keys: Vec<&String> = obj.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), obj[k].clone()))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// Anthropic's reported usage in the Responses shape every provider normalizes to: the input count includes cache
/// reads and writes, which are broken out beside it.
pub fn usage(data: &Value) -> Value {
    let u = &data["usage"];
    let int = |v: &Value| v.as_i64().unwrap_or(0);
    let read = int(&u["cache_read_input_tokens"]);
    let written = int(&u["cache_creation_input_tokens"]);
    json!({
        "input_tokens": int(&u["input_tokens"]) + read + written,
        "input_tokens_details": {"cached_tokens": read, "cache_write_tokens": written},
        "output_tokens": int(&u["output_tokens"]),
        "output_tokens_details": {"reasoning_tokens": 0},
    })
}

/// Refreshes the prompt cache of a request that ended in `tool_use`: the same Messages request with zero output
/// tokens, non-streaming. It never generates a reply. Returns the normalized usage.
pub fn keepalive(
    cfg: &crate::config::Config,
    token: &str,
    wire: &Value,
    opencode_session: &str,
) -> Result<Value, SendError> {
    let mut body = wire.clone();
    if let Some(map) = body.as_object_mut() {
        map.insert("max_tokens".into(), json!(0));
        map.remove("stream");
    }
    let base = cfg.text_or("api_base", "https://api.anthropic.com");
    let url = format!("{}/v1/messages?beta=true", base.trim_end_matches('/'));
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".into(), "application/json".into()),
        ("x-api-key".into(), token.to_string()),
        ("anthropic-version".into(), VERSION.into()),
    ];
    super::push_opencode_session_header(&mut headers, &base, opencode_session);
    let timeout = response_timeout(cfg).min(30.0);
    let mut resp = http::post(&url, &headers, pyjson::default(&body).as_bytes(), timeout)?;
    let text = http::read_all(&mut resp)?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| SendError::Unparseable(e.to_string()))?;
    Ok(usage(&data))
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

pub fn send(req: Request, ex: &mut dyn Exchange) -> Result<Value, SendError> {
    let cfg = req.cfg;
    let Some(token) = req.token else {
        let need = match super::key_env(cfg, super::ProviderKind::Anthropic) {
            Some(env) => format!("set {env}"),
            None => "name the variable that holds the key for this address (\"api_key_env\")"
                .to_string(),
        };
        return Err(SendError::Status {
            status: 401,
            body: pyjson::default(
                &json!({"error": {"type": "authentication_error", "message": need}}),
            ),
            retry_after: None,
        });
    };
    let params = params(&req);
    let messages = params["messages"].as_array().cloned().unwrap_or_default();
    let points = cache_points(req.request_ends, &messages);
    ex.sending(
        &params,
        "messages",
        if points.is_empty() {
            None
        } else {
            Some(&points)
        },
    );
    let mut wire = params.clone();
    wire["messages"] = Value::Array(mark_cache_points(&messages, &points));
    wire["stream"] = json!(true);
    let base = cfg.text_or("api_base", "https://api.anthropic.com");
    let url = format!("{}/v1/messages?beta=true", base.trim_end_matches('/'));
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".into(), "application/json".into()),
        ("x-api-key".into(), token.to_string()),
        ("anthropic-version".into(), VERSION.into()),
    ];
    super::push_opencode_session_header(&mut headers, &base, req.opencode_session);
    let started = std::time::Instant::now(); // generation time counts against the cache lifetime
    let mut resp = match http::post(
        &url,
        &headers,
        pyjson::default(&wire).as_bytes(),
        response_timeout(cfg),
    ) {
        Err(SendError::Status {
            status,
            body,
            retry_after,
        }) => {
            return Err(SendError::Status {
                status,
                body: sdk_body(&body),
                retry_after,
            });
        }
        other => other?,
    };
    let data = read_stream(&mut resp.body, stall_timeout(cfg), ex)?;
    if !truthy(&data["stop_reason"]) {
        // A stream cut before message_delta / message_stop (a dropped connection, a proxy that closes cleanly on an
        // upstream failure) leaves a message with no stop reason, often a thinking block without its signature.
        return Err(SendError::Interrupted(
            "the stream ended before message_stop (no stop_reason)".into(),
        ));
    }
    req.request_ends.push(messages.len());
    let excess = req.request_ends.len().saturating_sub(3);
    req.request_ends.drain(..excess);
    let usage = usage(&data);
    let stop = data["stop_reason"].as_str().unwrap_or_default();
    ex.remember_cache(None, 0, None);
    if stop == "tool_use" && req.keepalive {
        let tokens = int(&usage["input_tokens_details"]["cached_tokens"])
            + int(&usage["input_tokens_details"]["cache_write_tokens"]);
        if tokens > 0 {
            // The transcript can change after the call. A different prefix would pay for a new write.
            let mut cache_wire = wire.clone();
            if let Some(map) = cache_wire.as_object_mut() {
                map.remove("stream");
            }
            ex.remember_cache(Some(cache_wire), tokens, Some(started));
        }
    }
    let mut details = Map::new();
    details.insert("reason".into(), json!(stop));
    if truthy(&data["stop_details"]) {
        details.insert("stop_details".into(), data["stop_details"].clone());
    }
    let refusal = if stop == "refusal" {
        if truthy(&data["stop_details"]) {
            data["stop_details"].clone()
        } else {
            json!({"type": "refusal"})
        }
    } else {
        Value::Null
    };
    Ok(json!({
        "output": if truthy(&data["content"]) { data["content"].clone() } else { json!([]) },
        "model": data["model"],
        "stop_reason": stop,
        "status": if matches!(stop, "max_tokens" | "model_context_window_exceeded") { "incomplete" } else { "completed" },
        "incomplete_details": if matches!(stop, "max_tokens" | "refusal" | "model_context_window_exceeded") { Value::Object(details) } else { Value::Null },
        "refusal": refusal,
        "input_transformations": data["input_transformations"],
        "usage": usage,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_keeps_cache_reads_and_writes_inside_the_input_count() {
        let data = json!({"usage": {"input_tokens": 10, "cache_read_input_tokens": 20,
                                    "cache_creation_input_tokens": 5, "output_tokens": 3}});
        let u = usage(&data);
        assert_eq!(u["input_tokens"], 35);
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 20);
        assert_eq!(u["input_tokens_details"]["cache_write_tokens"], 5);
        assert_eq!(u["output_tokens"], 3);
    }

    #[test]
    fn system_messages_on_new_models_only() {
        assert!(takes_system("claude-opus-5-5"));
        assert!(takes_system("gw-claude-sonnet-7"));
        assert!(takes_system("claude-opus-12"));
        assert!(!takes_system("claude-sonnet-4-5"));
    }

    #[test]
    fn notes_merge_into_a_trailing_system_message() {
        let mut items = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        add_note(&mut items, "claude-opus-5-5", "a");
        add_note(&mut items, "claude-opus-5-5", "b");
        assert_eq!(items[1], json!({"role": "system", "content": "a\nb"}));
        add_note(&mut items[..1].to_vec(), "claude-sonnet-4-5", "c");
    }

    #[test]
    fn cache_points_mark_where_earlier_requests_ended() {
        let msg = |t: &str| json!({"role": "user", "content": [{"type": "text", "text": t}]});
        let messages: Vec<Value> = (0..6).map(|i| msg(&i.to_string())).collect();
        assert_eq!(cache_points(&[2, 4], &messages), vec![1, 3]);
        assert_eq!(cache_points(&[6], &messages), vec![4]);
    }

    #[test]
    fn stream_accumulates_blocks_like_the_sdk() {
        let stream = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"content\":[],\"usage\":{\"input_tokens\":1}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"bash\",\"input\":{}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\": \"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls\\\"}\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n";
        struct Quiet;
        impl Exchange for Quiet {
            fn sending(&mut self, _: &Value, _: &str, _: Option<&[usize]>) {}
            fn on_stream(&mut self, _: &str, _: &Value) -> Result<(), SendError> {
                Ok(())
            }
            fn cancelled(&self) -> bool {
                false
            }
        }
        let msg = read_stream(stream.as_bytes(), 3600.0, &mut Quiet).unwrap();
        assert_eq!(msg["content"][0]["input"], json!({"command": "ls"}));
        assert_eq!(msg["stop_reason"], "tool_use");
        assert_eq!(msg["usage"]["output_tokens"], 7);
    }

    fn tool_use(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "bash", "input": {}})
    }

    fn tool_result(id: &str) -> Value {
        json!({"type": "tool_result", "tool_use_id": id, "content": "ok"})
    }

    #[test]
    fn parallel_results_go_out_in_one_message() {
        let items = vec![
            json!({"role": "assistant", "content": [tool_use("a"), tool_use("b")]}),
            json!({"role": "user", "content": [tool_result("a")]}),
            json!({"role": "user", "content": [tool_result("b")]}),
            json!({"role": "user", "content": [{"type": "text", "text": "go on"}]}),
        ];
        let before = json!(items);
        let sent = joined_results(sendable(&items));
        assert_eq!(json!(items), before, "the transcript is not rewritten");
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(sent[1]["content"][0]["tool_use_id"], "a");
        assert_eq!(sent[1]["content"][1]["tool_use_id"], "b");
    }

    #[test]
    fn only_messages_made_of_results_are_joined() {
        let items = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "task"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "more"}]}),
            json!({"role": "assistant", "content": [tool_use("a"), tool_use("b")]}),
            json!({"role": "user", "content": [tool_result("a")]}),
            json!({"role": "user", "content": [tool_result("b"), {"type": "text", "text": "note"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "status"}]}),
        ];
        let sent = joined_results(sendable(&items));
        assert_eq!(sent.len(), items.len());
        assert_eq!(sent[3]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_crashed_result_joins_the_ones_already_there() {
        let items = vec![
            json!({"role": "assistant", "content": [tool_use("a"), tool_use("b")]}),
            json!({"role": "user", "content": [tool_result("a")]}),
            json!({"role": "user", "content": [tool_result("b")]}),
        ];
        let sent = joined_results(sendable(&items));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["content"].as_array().unwrap().len(), 2);
    }
}
