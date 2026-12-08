//! A transcript in one API's format written in another's (a session moved to a model another API serves, and the
//! compaction prompt, which reads every format as Responses items). Earlier reasoning is left out: it only verifies
//! for the model that wrote it.

use super::{ProviderKind, chat, data_url};
use crate::config::truthy;
use crate::home::sha256_hex;
use crate::pyjson;
use serde_json::{Value, json};
use std::collections::HashMap;

const OTHER_URL_IMAGE: &str =
    "[harness] an image that was not inline data was left out when the transcript changed format";

fn valid_anthropic_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v if !truthy(v) => String::new(),
        v => pyjson::default(v),
    }
}

/// Anthropic rejects tool_use IDs outside `^[a-zA-Z0-9_-]{1,64}$` (Responses IDs may have `|` or be longer).
fn anthropic_id(raw: &Value, mapping: &mut HashMap<String, String>) -> String {
    let s = py_str(raw);
    if let Some(id) = mapping.get(&s) {
        return id.clone();
    }
    if valid_anthropic_id(&s) && !mapping.values().any(|v| *v == s) {
        mapping.insert(s.clone(), s.clone());
        return s;
    }
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem: String = cleaned
        .chars()
        .take(48)
        .collect::<String>()
        .trim_matches('_')
        .to_string();
    let stem = if stem.is_empty() {
        "call".to_string()
    } else {
        stem
    };
    let cand: String = format!("{stem}_{}", &sha256_hex(s.as_bytes())[..12])
        .chars()
        .take(64)
        .collect();
    mapping.insert(s, cand.clone());
    cand
}

fn plain(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| {
                matches!(
                    p["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .map(|p| py_str(&p["text"]))
            .collect(),
        _ => String::new(),
    }
}

fn image_url(p: &Value) -> String {
    let raw = &p["image_url"];
    let url = if raw.is_object() { &raw["url"] } else { raw };
    py_str(url)
}

fn anthropic_parts(content: &Value) -> Vec<Value> {
    if let Value::String(s) = content {
        return if s.is_empty() {
            Vec::new()
        } else {
            vec![json!({"type": "text", "text": s})]
        };
    }
    let mut out = Vec::new();
    for p in content.as_array().cloned().unwrap_or_default() {
        match p["type"].as_str() {
            Some("input_text" | "output_text" | "text") if truthy(&p["text"]) => {
                out.push(json!({"type": "text", "text": p["text"]}))
            }
            Some("refusal") if truthy(&p["refusal"]) => {
                out.push(json!({"type": "text", "text": p["refusal"]}))
            }
            Some("input_image" | "image_url") => {
                let url = image_url(&p);
                out.push(match data_url(&url) {
                    Some((media, data)) => json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}}),
                    None => json!({"type": "text", "text": OTHER_URL_IMAGE}),
                });
            }
            _ => {}
        }
    }
    out
}

/// A Responses transcript as Messages API messages.
pub fn to_anthropic(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut ids = HashMap::new();
    let push = |out: &mut Vec<Value>, role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if role == "assistant" && out.last().is_some_and(|l| l["role"] == "assistant") {
            if let Some(content) = out.last_mut().and_then(|l| l["content"].as_array_mut()) {
                content.extend(blocks);
            }
        } else {
            out.push(json!({"role": role, "content": blocks}));
        }
    };
    for it in items {
        match (it["type"].as_str(), it["role"].as_str()) {
            (Some("function_call"), _) => {
                let args = it["arguments"]
                    .as_str()
                    .filter(|a| !a.is_empty())
                    .unwrap_or("{}");
                let input = serde_json::from_str::<Value>(args)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let id = anthropic_id(&it["call_id"], &mut ids);
                push(
                    &mut out,
                    "assistant",
                    vec![json!({"type": "tool_use", "id": id, "name": it["name"], "input": input})],
                );
            }
            (Some("function_call_output"), _) => {
                let o = &it["output"];
                let content = if o.is_string() {
                    o.clone()
                } else {
                    let parts = anthropic_parts(o);
                    if parts.is_empty() {
                        json!("")
                    } else {
                        Value::Array(parts)
                    }
                };
                let id = anthropic_id(&it["call_id"], &mut ids);
                push(
                    &mut out,
                    "user",
                    vec![json!({"type": "tool_result", "tool_use_id": id, "content": content})],
                );
            }
            (Some("reasoning"), _) => {}
            (_, Some("developer" | "system")) => {
                out.push(json!({"role": "system", "content": plain(&it["content"])}))
            }
            (_, Some(role @ ("user" | "assistant"))) => {
                push(&mut out, role, anthropic_parts(&it["content"]))
            }
            _ => {}
        }
    }
    out
}

fn responses_parts(blocks: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text" | "input_text" | "output_text") if truthy(&b["text"]) => {
                out.push(json!({"type": "input_text", "text": b["text"]}))
            }
            Some("image") => {
                let src = &b["source"];
                out.push(if src["type"] == "base64" {
                    json!({"type": "input_image", "image_url": format!("data:{};base64,{}", py_none(&src["media_type"]), py_none(&src["data"]))})
                } else {
                    json!({"type": "input_text", "text": OTHER_URL_IMAGE})
                });
            }
            Some("image_url") => {
                let url = image_url(b);
                if !url.is_empty() {
                    out.push(json!({"type": "input_image", "image_url": url}));
                }
            }
            Some("input_image") if truthy(&b["image_url"]) => {
                out.push(json!({"type": "input_image", "image_url": py_str(&b["image_url"])}))
            }
            _ => {}
        }
    }
    out
}

/// Python's `str(x)` in an f-string, where a missing value reads "None".
fn py_none(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(s) => s.clone(),
        other => pyjson::default(other),
    }
}

/// A Messages API transcript as Responses items; an image inside a tool result follows the output as a user message.
pub fn to_responses(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        let role = it["role"].as_str().unwrap_or_default();
        let c = &it["content"];
        if role == "system" {
            out.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": plain(c)}]}));
            continue;
        }
        let blocks: Vec<Value> = match c {
            Value::String(s) => vec![json!({"type": "text", "text": s})],
            Value::Array(b) => b.iter().filter(|b| b.is_object()).cloned().collect(),
            _ => Vec::new(),
        };
        if role == "assistant" {
            let mut texts: Vec<Value> = Vec::new();
            for b in &blocks {
                if b["type"] == "text" && truthy(&b["text"]) {
                    texts.push(json!({"type": "output_text", "text": b["text"]}));
                } else if b["type"] == "tool_use" {
                    if !texts.is_empty() {
                        out.push(json!({"type": "message", "role": "assistant", "content": std::mem::take(&mut texts)}));
                    }
                    let input = if truthy(&b["input"]) {
                        b["input"].clone()
                    } else {
                        json!({})
                    };
                    out.push(json!({"type": "function_call", "call_id": b["id"], "name": b["name"], "arguments": pyjson::default(&input)}));
                }
            }
            if !texts.is_empty() {
                out.push(json!({"type": "message", "role": "assistant", "content": texts}));
            }
        } else if role == "user" {
            let mut parts = Vec::new();
            for b in &blocks {
                if b["type"] == "tool_result" {
                    let rc = &b["content"];
                    let (sub, text) = match rc {
                        Value::Array(list) => (responses_parts(list), plain(rc)),
                        other => (Vec::new(), py_str(other)),
                    };
                    out.push(json!({"type": "function_call_output", "call_id": b["tool_use_id"], "output": text}));
                    let images: Vec<Value> = sub
                        .into_iter()
                        .filter(|p| p["type"] == "input_image")
                        .collect();
                    if !images.is_empty() {
                        out.push(json!({"type": "message", "role": "user", "content": images}));
                    }
                } else {
                    parts.extend(responses_parts(std::slice::from_ref(b)));
                }
            }
            if !parts.is_empty() {
                out.push(json!({"type": "message", "role": "user", "content": parts}));
            }
        }
    }
    out
}

/// A Responses transcript as Chat Completions messages.
pub fn responses_to_chat(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let role = it["role"].as_str().unwrap_or_default();
        match it["type"].as_str() {
            Some("reasoning") => continue,
            Some("function_call") => {
                let call = json!({"id": it["call_id"], "type": "function", "function": {
                    "name": if truthy(&it["name"]) { it["name"].clone() } else { json!("") },
                    "arguments": it["arguments"].as_str().filter(|a| !a.is_empty()).unwrap_or("{}"),
                }});
                match out.last_mut().filter(|l| l["role"] == "assistant") {
                    Some(last) => {
                        if let Some(calls) = last["tool_calls"].as_array_mut() {
                            calls.push(call);
                        } else {
                            last["tool_calls"] = json!([call]);
                        }
                    }
                    None => {
                        out.push(json!({"role": "assistant", "content": "", "tool_calls": [call]}))
                    }
                }
                continue;
            }
            Some("function_call_output") => {
                let o = &it["output"];
                let content = if o.is_string() {
                    o.clone()
                } else {
                    json!(plain(o))
                };
                out.push(
                    json!({"role": "tool", "tool_call_id": it["call_id"], "content": content}),
                );
                continue;
            }
            _ => {}
        }
        match role {
            "developer" | "system" => out.push(ProviderKind::Chat.note(&plain(&it["content"]))),
            "user" => {
                let c = &it["content"];
                out.push(if c.is_string() {
                    json!({"role": "user", "content": c})
                } else {
                    chat::user(&responses_parts(
                        c.as_array().map(Vec::as_slice).unwrap_or_default(),
                    ))
                });
            }
            "assistant" => {
                let text = plain(&it["content"]);
                if !text.is_empty() {
                    match out
                        .last_mut()
                        .filter(|l| l["role"] == "assistant" && !truthy(&l["tool_calls"]))
                    {
                        Some(last) => {
                            let before = py_str(&last["content"]);
                            last["content"] = json!(before + &text);
                        }
                        None => out.push(json!({"role": "assistant", "content": text})),
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A Chat Completions transcript as Responses items; vendor-specific reasoning fields are left out.
pub fn chat_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        let c = &it["content"];
        match it["role"].as_str() {
            Some("system" | "developer") => {
                out.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": plain(c)}]}))
            }
            Some("user") => {
                let parts = match c {
                    Value::String(s) => vec![json!({"type": "input_text", "text": s})],
                    other => responses_parts(other.as_array().map(Vec::as_slice).unwrap_or_default()),
                };
                if !parts.is_empty() {
                    out.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
            Some("assistant") => {
                let text = plain(c);
                if !text.is_empty() {
                    out.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}));
                }
                for tc in it["tool_calls"].as_array().cloned().unwrap_or_default() {
                    let args = tc["function"]["arguments"].as_str().filter(|a| !a.is_empty()).unwrap_or("{}");
                    out.push(json!({"type": "function_call", "call_id": tc["id"], "name": tc["function"]["name"], "arguments": args}));
                }
            }
            Some("tool") => {
                let output = if c.is_string() { c.clone() } else { json!(plain(c)) };
                out.push(json!({"type": "function_call_output", "call_id": it["tool_call_id"], "output": output}));
            }
            _ => {}
        }
    }
    out
}

/// `items` in the transcript format of `dst`.
pub fn convert(items: &[Value], src: ProviderKind, dst: ProviderKind) -> Vec<Value> {
    if src == dst {
        return items.to_vec();
    }
    let responses = match src {
        ProviderKind::Responses => items.to_vec(),
        ProviderKind::Anthropic => to_responses(items),
        ProviderKind::Chat => chat_to_responses(items),
    };
    match dst {
        ProviderKind::Responses => responses,
        ProviderKind::Anthropic => to_anthropic(&responses),
        ProviderKind::Chat => responses_to_chat(&responses),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_through_anthropic_keeps_calls_and_outputs() {
        let items = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}),
            json!({"type": "reasoning", "encrypted_content": "x"}),
            json!({"type": "function_call", "call_id": "call|1", "name": "bash", "arguments": "{\"command\": \"ls\"}"}),
            json!({"type": "function_call_output", "call_id": "call|1", "output": "a"}),
        ];
        let claude = to_anthropic(&items);
        assert_eq!(claude.len(), 3);
        let id = claude[1]["content"][0]["id"].as_str().unwrap().to_string();
        assert!(valid_anthropic_id(&id));
        assert_eq!(claude[2]["content"][0]["tool_use_id"], json!(id));
        let back = to_responses(&claude);
        assert_eq!(back[1]["type"], "function_call");
        assert_eq!(back[2]["output"], "a");
    }

    #[test]
    fn chat_conversion_groups_calls_on_one_assistant_message() {
        let items = vec![
            json!({"type": "function_call", "call_id": "a", "name": "bash", "arguments": "{}"}),
            json!({"type": "function_call", "call_id": "b", "name": "bash", "arguments": "{}"}),
        ];
        let chat = responses_to_chat(&items);
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(chat_to_responses(&chat).len(), 2);
    }
}
