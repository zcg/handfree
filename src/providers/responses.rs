//! OpenAI Responses API (also the ChatGPT sign-in route). The transcript is the `input` item list.
//!
//! The WebSocket mode (steering a running response with a message typed meanwhile) is not ported: it only serves an
//! interface someone types into, and `tokencode` runs headless. Every call goes over HTTP with server-sent events.

use super::{check_json_reply, deployment, http, response_timeout, sse, text_of, Digest, Exchange, Request, SendError, ToolCall};
use crate::config::truthy;
use crate::pyjson;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

fn pick(item: &Value, keys: &[&str]) -> Value {
    let mut kept = Map::new();
    for key in keys {
        if let Some(value) = item.get(*key) {
            kept.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(kept)
}

pub fn digest(resp: &Value, keep_reasoning: bool) -> Digest {
    let mut kept = Vec::new();
    let mut text = String::new();
    let output = resp["output"].as_array().cloned().unwrap_or_default();
    for it in &output {
        match it["type"].as_str() {
            Some("reasoning") => {
                if keep_reasoning && truthy(&it["encrypted_content"]) {
                    kept.push(pick(it, &["type", "id", "summary", "encrypted_content", "content"]));
                }
            }
            Some("message") if it["role"] == "user" => kept.push(it.clone()),
            Some("message") => {
                kept.push(json!({
                    "type": "message",
                    "role": it.get("role").cloned().unwrap_or_else(|| json!("assistant")),
                    "id": it["id"],
                    "content": it.get("content").cloned().unwrap_or_else(|| json!([])),
                }));
                text.push_str(&text_of(&it["content"]));
            }
            Some("function_call") => kept.push(pick(it, &["type", "id", "call_id", "name", "arguments"])),
            _ => kept.push(it.clone()),
        }
    }
    let calls = output
        .iter()
        .filter(|it| it["type"] == "function_call")
        .map(|it| ToolCall {
            call_id: it["call_id"].clone(),
            name: it["name"].clone(),
            arguments: it["arguments"].as_str().filter(|a| !a.is_empty()).unwrap_or("{}").to_string(),
            invalid: None,
        })
        .collect();
    Digest { items: kept, calls, text }
}

pub fn open_calls(items: &[Value]) -> Vec<Value> {
    let answered: HashSet<String> =
        items.iter().filter(|i| i["type"] == "function_call_output").map(|i| pyjson::default(&i["call_id"])).collect();
    items
        .iter()
        .filter(|i| i["type"] == "function_call" && !answered.contains(&pyjson::default(&i["call_id"])))
        .map(|i| i["call_id"].clone())
        .collect()
}

/// Each output goes after the run of calls and outputs its call belongs to.
pub fn pair_calls(items: &mut Vec<Value>, text: &str) -> usize {
    let have: HashSet<String> =
        items.iter().filter(|i| i["type"] == "function_call_output").map(|i| pyjson::default(&i["call_id"])).collect();
    let mut out = Vec::with_capacity(items.len());
    let mut pending: Vec<Value> = Vec::new();
    let mut added = 0;
    let mut flush = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        added += pending.len();
        out.extend(pending.drain(..).map(|c| json!({"type": "function_call_output", "call_id": c, "output": text})));
    };
    for it in items.drain(..) {
        let kind = it["type"].as_str().unwrap_or_default().to_string();
        if !pending.is_empty() && kind != "function_call" && kind != "function_call_output" {
            flush(&mut out, &mut pending);
        }
        if kind == "function_call" && !have.contains(&pyjson::default(&it["call_id"])) {
            pending.push(it["call_id"].clone());
        }
        out.push(it);
    }
    flush(&mut out, &mut pending);
    *items = out;
    added
}

/// What of the transcript can go out. With store=false a reasoning item verifies only by its encrypted content, so
/// one without it would fail every later request; it stays in the transcript. Output items go back without their
/// IDs: nothing refers to them, and an upstream that pools connections rejects an ID minted on another connection.
fn sendable(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter(|it| !(it["type"] == "reasoning" && !truthy(&it["encrypted_content"])))
        .map(|it| {
            let mut it = it.clone();
            if matches!(it["type"].as_str(), Some("message" | "reasoning" | "function_call")) {
                if let Some(obj) = it.as_object_mut() {
                    obj.shift_remove("id");
                }
            }
            it
        })
        .collect()
}

pub fn body(req: &Request, plan: bool) -> Value {
    let cfg = req.cfg;
    let effort = cfg.text_or("reasoning_effort", "medium");
    let mut body = json!({
        "model": deployment(&cfg.model(), cfg.get("accounts")),
        "instructions": req.prompt,
        "input": sendable(req.items),
        "tools": req.tools,
        "parallel_tool_calls": cfg.flag("parallel_tool_calls", true),
        "reasoning": {"effort": effort},
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "stream": cfg.flag("stream", true) || plan,
    });
    if cfg.is_set("reasoning_summary") {
        body["reasoning"]["summary"] = cfg.get("reasoning_summary").clone();
    }
    if cfg.flag("prompt_cache_key", true) {
        body["prompt_cache_key"] = json!(req.session_id);
    }
    if !plan {
        if let Some(n) = cfg.number("max_output_tokens") {
            body["max_output_tokens"] = json!(n as i64);
        }
    }
    body
}

/// Assembles a streamed call into the response a non-streamed call returns: output items from
/// `response.output_item.done`, status and usage from the final `response.completed` / `response.incomplete`.
pub fn read_stream(reader: impl std::io::BufRead, ex: &mut dyn Exchange) -> Result<Value, SendError> {
    let mut items: Vec<(i64, Value)> = Vec::new();
    let mut result: Option<Value> = None;
    sse::for_each(reader, |event, data| {
        if data.trim() == "[DONE]" {
            return Ok(true);
        }
        let Ok(d) = serde_json::from_str::<Value>(data) else { return Ok(false) };
        let kind = d["type"].as_str().filter(|k| !k.is_empty()).or(event).unwrap_or("").to_string();
        ex.on_stream(&kind, &d)?;
        match kind.as_str() {
            "response.output_item.done" if d["item"].is_object() => {
                let index = d["output_index"].as_i64().unwrap_or(items.len() as i64);
                items.push((index, d["item"].clone()));
            }
            "response.completed" | "response.incomplete" => {
                let mut fin = if d["response"].is_object() { d["response"].clone() } else { json!({}) };
                if !items.is_empty() {
                    items.sort_by_key(|(i, _)| *i);
                    fin["output"] = Value::Array(items.drain(..).map(|(_, it)| it).collect());
                }
                result = Some(fin);
                return Ok(true);
            }
            "response.failed" => {
                let err = d["response"]["error"].clone();
                let err = if truthy(&err) { err } else { json!({}) };
                let code = err["code"].as_str().map(str::to_string);
                return Err(SendError::stream_failure(code, pyjson::default(&json!({"error": err}))));
            }
            "error" => {
                let code = d["code"].as_str().filter(|c| !c.is_empty()).or_else(|| d["error"]["code"].as_str()).map(str::to_string);
                return Err(SendError::stream_failure(code, data.to_string()));
            }
            _ => {}
        }
        Ok(false)
    })?;
    result.ok_or_else(|| SendError::Interrupted("the stream ended before response.completed".into()))
}

/// Reads a reply: a stream when one came (or was asked for and the reply is not JSON), else one JSON object.
pub fn read_reply(
    mut resp: http::Response,
    streamed: bool,
    read_stream: impl FnOnce(&mut http::Response) -> Result<Value, SendError>,
) -> Result<Value, SendError> {
    if resp.content_type.contains("event-stream") || (streamed && !resp.content_type.contains("json")) {
        return read_stream(&mut resp).map_err(|err| match err {
            SendError::StreamFailure { code, body, retry_after: None } => {
                SendError::StreamFailure { code, body, retry_after: resp.retry_after }
            }
            other => other,
        });
    }
    let text = http::read_all(&mut resp)?;
    serde_json::from_str(&text).map_err(|_| SendError::Unparseable(pyjson::decode_error(&text)))
}

pub fn send(req: Request, ex: &mut dyn Exchange) -> Result<Value, SendError> {
    let cfg = req.cfg;
    let body = body(&req, req.chatgpt);
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(token) = req.token {
        headers.push(("Authorization".into(), format!("Bearer {token}")));
    }
    if cfg.flag("prompt_cache_key", true) {
        // Session affinity: without it the ChatGPT route sent each call to a different prompt cache.
        headers.push(("session_id".into(), crate::home::dashed_uuid(req.session_id)));
    }
    let url = format!("{}/responses", cfg.text_or("api_base", "").trim_end_matches('/'));
    ex.sending(&body, "input", None);
    let resp = http::post(&url, &headers, pyjson::default(&body).as_bytes(), response_timeout(cfg))?;
    let streamed = truthy(&body["stream"]);
    let out = read_reply(resp, streamed, |r| read_stream(&mut r.body, ex))?;
    check_json_reply(out, |d| {
        matches!(d["status"].as_str(), Some("completed" | "incomplete"))
            && (d.get("output").is_none() || d["output"].is_array())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn stream_output_comes_from_item_events_in_index_order() {
        let stream = "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"b\"}}\n\n\
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"a\"}}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
        let resp = read_stream(stream.as_bytes(), &mut Quiet).unwrap();
        assert_eq!(resp["output"][0]["type"], "a");
        assert_eq!(resp["output"][1]["type"], "b");
    }

    #[test]
    fn a_stream_without_its_final_event_is_interrupted() {
        let err = read_stream("data: {\"type\":\"response.created\"}\n\n".as_bytes(), &mut Quiet).unwrap_err();
        assert!(matches!(err, SendError::Interrupted(_)));
    }

    #[test]
    fn failed_stream_reports_its_code() {
        let stream = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n";
        match read_stream(stream.as_bytes(), &mut Quiet).unwrap_err() {
            SendError::StreamFailure { code, .. } => assert_eq!(code.as_deref(), Some("server_error")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn pairing_puts_results_after_the_run_of_calls() {
        let mut items = vec![
            json!({"type": "function_call", "call_id": "a"}),
            json!({"type": "function_call", "call_id": "b"}),
            json!({"type": "function_call_output", "call_id": "a", "output": "x"}),
            json!({"type": "message", "role": "user"}),
        ];
        assert_eq!(pair_calls(&mut items, "lost"), 1);
        assert_eq!(items[3], json!({"type": "function_call_output", "call_id": "b", "output": "lost"}));
        assert_eq!(items[4]["type"], "message");
    }

    #[test]
    fn digest_keeps_calls_and_text_and_drops_bare_reasoning() {
        let resp = json!({"output": [
            {"type": "reasoning", "id": "r1", "summary": []},
            {"type": "reasoning", "id": "r2", "summary": [], "encrypted_content": "e"},
            {"type": "message", "id": "m", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hi"}]},
            {"type": "function_call", "id": "f", "call_id": "c", "name": "bash", "arguments": "{}", "status": "completed"}
        ]});
        let d = digest(&resp, true);
        assert_eq!(d.text, "hi");
        assert_eq!(d.items.len(), 3);
        assert!(d.items[1].get("status").is_none());
        assert_eq!(d.calls[0].name(), "bash");
    }
}
