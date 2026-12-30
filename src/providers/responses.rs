//! OpenAI Responses API (also the ChatGPT sign-in route). The transcript is the `input` item list.
//!
//! The WebSocket mode (steering a running response with a message typed meanwhile) is not ported: it only serves an
//! interface someone types into, and `handfree` runs headless. Every call goes over HTTP with server-sent events.

use super::{
    Digest, Exchange, Request, SendError, ToolCall, check_json_reply, deployment, http,
    response_timeout, sse, stall_timeout, text_of, ws,
};
use crate::config::Config;
use crate::config::truthy;
use crate::providers::ProviderKind;
use crate::pyjson;
use serde_json::{Map, Value, json};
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
                    kept.push(pick(
                        it,
                        &["type", "id", "summary", "encrypted_content", "content"],
                    ));
                }
            }
            Some("message") if it["role"] == "user" => kept.push(it.clone()),
            Some("message") => {
                let mut msg = json!({
                    "type": "message",
                    "role": it.get("role").cloned().unwrap_or_else(|| json!("assistant")),
                    "id": it["id"],
                    "content": it.get("content").cloned().unwrap_or_else(|| json!([])),
                });
                if let Some(phase) = it["phase"].as_str().filter(|phase| !phase.is_empty()) {
                    msg["phase"] = json!(phase);
                }
                kept.push(msg);
                text.push_str(&text_of(&it["content"]));
            }
            Some("function_call") => {
                kept.push(pick(it, &["type", "id", "call_id", "name", "arguments"]))
            }
            _ => kept.push(it.clone()),
        }
    }
    let calls = output
        .iter()
        .filter(|it| it["type"] == "function_call")
        .map(|it| ToolCall {
            call_id: it["call_id"].clone(),
            name: it["name"].clone(),
            arguments: it["arguments"]
                .as_str()
                .filter(|a| !a.is_empty())
                .unwrap_or("{}")
                .to_string(),
            invalid: None,
        })
        .collect();
    Digest {
        items: kept,
        calls,
        text,
    }
}

/// Drop reasoning items the API already removed from the request (prefix or organization mismatch).
pub fn prune_transformations(
    items: &mut Vec<Value>,
    entries: &[Value],
    keep_ids: Option<&HashSet<String>>,
) -> usize {
    let mut removed_ids: HashSet<String> = entries
        .iter()
        .filter(|e| {
            e["type"] == "reasoning"
                && e["action"] == "removed"
                && e["id"].as_str().is_some_and(|id| !id.is_empty())
        })
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    if let Some(keep) = keep_ids {
        for id in keep {
            removed_ids.remove(id);
        }
    }
    if removed_ids.is_empty() {
        return 0;
    }
    let before = items.len();
    items.retain(|it| {
        !(it["type"] == "reasoning" && it["id"].as_str().is_some_and(|id| removed_ids.contains(id)))
    });
    before - items.len()
}

pub fn open_calls(items: &[Value]) -> Vec<Value> {
    let answered: HashSet<String> = items
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .map(|i| pyjson::default(&i["call_id"]))
        .collect();
    items
        .iter()
        .filter(|i| {
            i["type"] == "function_call" && !answered.contains(&pyjson::default(&i["call_id"]))
        })
        .map(|i| i["call_id"].clone())
        .collect()
}

/// Each output goes after the run of calls and outputs its call belongs to.
pub fn pair_calls(items: &mut Vec<Value>, text: &str) -> usize {
    let have: HashSet<String> = items
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .map(|i| pyjson::default(&i["call_id"]))
        .collect();
    let mut out = Vec::with_capacity(items.len());
    let mut pending: Vec<Value> = Vec::new();
    let mut added = 0;
    let mut flush = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        added += pending.len();
        out.extend(
            pending
                .drain(..)
                .map(|c| json!({"type": "function_call_output", "call_id": c, "output": text})),
        );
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
fn sendable(items: &[Value], persistent: bool) -> Vec<Value> {
    const TIMING: [&str; 4] = [
        "reasoning_deadline",
        "current_time_reminder",
        "clock_call",
        "clock_call_output",
    ];
    items
        .iter()
        .filter(|it| !(it["type"] == "reasoning" && !truthy(&it["encrypted_content"])))
        .filter(|it| {
            persistent
                || !it["type"]
                    .as_str()
                    .is_some_and(|kind| TIMING.contains(&kind))
        })
        .map(|it| {
            let mut it = it.clone();
            if matches!(
                it["type"].as_str(),
                Some("message" | "reasoning" | "function_call")
            ) && let Some(obj) = it.as_object_mut()
            {
                obj.shift_remove("id");
            }
            it
        })
        .collect()
}

pub fn body(req: &Request, plan: bool) -> Value {
    let cfg = req.cfg;
    let effort = cfg.text_or("reasoning_effort", "medium");
    let persistent = effort == "persistent";
    let model = deployment(&cfg.model(), cfg.get("accounts"));
    let compacting = req.tools.as_array().is_some_and(Vec::is_empty);
    let mut items = sendable(req.items, persistent);
    let mut instructions = req.prompt.to_string();
    // Astra renders top-level instructions after the last cacheable message. Keep the prefix off the transcript.
    if model == "gpt-6.3-astra"
        && !req.prompt.is_empty()
        && !truthy(cfg.get("gateway"))
        && cfg
            .text_or("api_base", ProviderKind::Responses.api_base())
            .trim_end_matches('/')
            == ProviderKind::Responses.api_base()
        && !persistent
        && !compacting
    {
        items.insert(
            0,
            json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": req.prompt}],
            }),
        );
        instructions = String::new();
    }
    let mut body = json!({
        "model": model,
        "instructions": instructions,
        "input": items,
        "tools": req.tools,
        "parallel_tool_calls": cfg.flag("parallel_tool_calls", true),
        "reasoning": {"effort": effort},
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "stream": cfg.flag("stream", true) || plan,
    });
    if persistent {
        // A separate summary request must not start its own clock. The task replays its original cutoff.
        if compacting {
            if let Some(obj) = body.as_object_mut() {
                obj.shift_remove("reasoning");
            }
        } else {
            body["reasoning"] = json!({"experimental": {"persistent": {"deadline": "24h"}}});
            if let Some(list) = body["tools"].as_array_mut() {
                list.push(json!({"type": "clock"}));
            }
        }
    }
    if cfg.is_set("reasoning_summary") && body.get("reasoning").is_some_and(Value::is_object) {
        body["reasoning"]["summary"] = cfg.get("reasoning_summary").clone();
    }
    if cfg.flag("prompt_cache_key", true) {
        body["prompt_cache_key"] = json!(req.session_id);
    }
    if !plan && let Some(n) = cfg.number("max_output_tokens") {
        body["max_output_tokens"] = json!(n as i64);
    }
    body
}

/// Output items of one response: a replayed `output_item.done` replaces the item at that `output_index`
/// instead of appending a second copy, while unindexed items keep arrival order. Reset for each continuation.
#[derive(Default)]
struct ResponseItems {
    items: Vec<(i64, bool, Value)>,
}

impl ResponseItems {
    fn add(&mut self, event: &Value) {
        let item = event["item"].clone();
        match event.get("output_index").and_then(Value::as_i64) {
            Some(index) => {
                if let Some(slot) = self
                    .items
                    .iter_mut()
                    .find(|(i, indexed, _)| *indexed && *i == index)
                {
                    slot.2 = item;
                } else {
                    self.items.push((index, true, item));
                }
            }
            None => {
                let position = self.items.len() as i64;
                self.items.push((position, false, item));
            }
        }
    }

    fn finish(&mut self, event: &Value) -> Value {
        let mut final_ = if event["response"].is_object() {
            event["response"].clone()
        } else {
            json!({})
        };
        if !self.items.is_empty() {
            let mut sorted = std::mem::take(&mut self.items);
            sorted.sort_by_key(|(i, _, _)| *i);
            final_["output"] = Value::Array(sorted.into_iter().map(|(_, _, it)| it).collect());
        }
        final_
    }
}

/// Assembles a streamed call into the response a non-streamed call returns: output items from
/// `response.output_item.done`, status and usage from the final `response.completed` / `response.incomplete`.
pub fn read_stream(
    reader: impl std::io::BufRead,
    stall_s: f64,
    ex: &mut dyn Exchange,
) -> Result<Value, SendError> {
    let mut items = ResponseItems::default();
    let mut result: Option<Value> = None;
    let mut watch = sse::StallWatch::new(stall_s);
    sse::for_each(reader, Some(&mut watch), |event, data| {
        if data.trim() == "[DONE]" {
            return Ok(true);
        }
        let Ok(d) = serde_json::from_str::<Value>(data) else {
            return Ok(false);
        };
        let kind = d["type"]
            .as_str()
            .filter(|k| !k.is_empty())
            .or(event)
            .unwrap_or("")
            .to_string();
        ex.on_stream(&kind, &d)?;
        match kind.as_str() {
            "response.output_item.done" if d["item"].is_object() => items.add(&d),
            "response.completed" | "response.incomplete" => {
                result = Some(items.finish(&d));
                return Ok(true);
            }
            "response.failed" => {
                let err = d["response"]["error"].clone();
                let err = if truthy(&err) { err } else { json!({}) };
                let code = err["code"].as_str().map(str::to_string);
                return Err(SendError::stream_failure(
                    code,
                    pyjson::default(&json!({"error": err})),
                ));
            }
            "error" => {
                let code = d["code"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .or_else(|| d["error"]["code"].as_str())
                    .map(str::to_string);
                return Err(SendError::stream_failure(code, data.to_string()));
            }
            _ => {}
        }
        Ok(false)
    })?;
    result
        .ok_or_else(|| SendError::Interrupted("the stream ended before response.completed".into()))
}

/// Reads a reply: a stream when one came (or was asked for and the reply is not JSON), else one JSON object.
pub fn read_reply(
    mut resp: http::Response,
    streamed: bool,
    read_stream: impl FnOnce(&mut http::Response) -> Result<Value, SendError>,
) -> Result<Value, SendError> {
    if resp.content_type.contains("event-stream")
        || (streamed && !resp.content_type.contains("json"))
    {
        return read_stream(&mut resp).map_err(|err| match err {
            SendError::StreamFailure {
                code,
                body,
                retry_after: None,
            } => SendError::StreamFailure {
                code,
                body,
                retry_after: resp.retry_after,
            },
            other => other,
        });
    }
    let text = http::read_all(&mut resp)?;
    serde_json::from_str(&text).map_err(|_| SendError::Unparseable(pyjson::decode_error(&text)))
}

/// The URL, headers and body of one call, shared by the HTTP and the WebSocket transport.
pub fn request_parts(req: &Request, chatgpt: bool) -> (String, Vec<(String, String)>, Value) {
    let cfg = req.cfg;
    let body = body(req, chatgpt);
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(token) = req.token {
        headers.push(("Authorization".into(), format!("Bearer {token}")));
    }
    if cfg.flag("prompt_cache_key", true) {
        // Session affinity: without it the ChatGPT route sent each call to a different prompt cache.
        headers.push((
            "session_id".into(),
            crate::home::dashed_uuid(req.session_id),
        ));
    }
    let base = cfg.text_or("api_base", "");
    super::push_opencode_session_header(&mut headers, &base, req.opencode_session);
    let url = format!("{}/responses", base.trim_end_matches('/'));
    (url, headers, body)
}

pub fn send(req: Request, ex: &mut dyn Exchange) -> Result<Value, SendError> {
    let cfg = req.cfg;
    let (url, headers, body) = request_parts(&req, req.chatgpt);
    ex.sending(&body, "input", None);
    let resp = http::post(
        &url,
        &headers,
        pyjson::default(&body).as_bytes(),
        response_timeout(cfg),
    )?;
    let streamed = truthy(&body["stream"]);
    let out = read_reply(resp, streamed, |r| {
        let out = read_stream(&mut r.body, stall_timeout(cfg), ex);
        // The stream ends at its completion event, and the rest of the response is the end of the connection:
        // reading it frees the socket (and, with the shared agent, lets the next call reuse it) instead of
        // leaving a reader thread to hold it until the read timeout.
        if out.is_ok() {
            r.body
                .get_mut()
                .drain_briefly(std::time::Duration::from_millis(200));
        }
        out
    })?;
    check_json_reply(out, |d| {
        matches!(d["status"].as_str(), Some("completed" | "incomplete"))
            && (d.get("output").is_none() || d["output"].is_array())
    })
}

/// Clears the steer slot however the call ends, so a finished call never leaves a stale sender behind.
struct SteerSlotGuard<'a>(&'a super::SteerSlot);

impl Drop for SteerSlotGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// One model call over the Responses API's WebSocket mode, steerable while it runs.
///
/// A message the person sends meanwhile goes out as `response.steer`; once accepted, the service ends the response at
/// its current item and continues in a new one that has the message. The responses of such a chain come back as one:
/// their output items in order, with each steered message as a user message where it went in (`_steered` lists them,
/// so the agent takes them out of its inbox), and the last one's status. Earlier responses carry usage, which the
/// agent accounts for from `_earlier`. A response that ends in a tool call is not continued by the service: what was
/// steered at it stays in the inbox for the next call.
pub fn send_ws(
    cfg: &Config,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    ex: &mut dyn Exchange,
    steer: &super::SteerSlot,
) -> Result<Value, SendError> {
    use std::sync::{Arc, Mutex};
    let ws_url = match url.strip_prefix("http://") {
        Some(rest) => format!("ws://{rest}"),
        None => match url.strip_prefix("https://") {
            Some(rest) => format!("wss://{rest}"),
            None => url.to_string(),
        },
    };
    let socket = Arc::new(
        ws::Ws::connect(&ws_url, headers, response_timeout(cfg)).map_err(ws::to_send_error)?,
    );
    // Keep-alives reset the socket timeout but are not a reply: this one is measured in reply data.
    let stall_s = stall_timeout(cfg);
    let mut last_data = std::time::Instant::now();
    // The WebSocket request carries no stream flag and names itself instead of being a bare body.
    let mut request = body.clone();
    if let Some(obj) = request.as_object_mut() {
        obj.shift_remove("stream");
        obj.shift_remove("background");
        obj.insert("type".into(), json!("response.create"));
    }
    struct Chain {
        current: Option<String>,
        pending: Vec<String>,
        accepted: Vec<String>,
        early: Vec<String>,
        open: bool,
    }
    let chain = Arc::new(Mutex::new(Chain {
        current: None,
        pending: Vec::new(),
        accepted: Vec::new(),
        early: Vec::new(),
        open: true,
    }));
    let sender = Arc::clone(&socket);
    let shared = Arc::clone(&chain);
    let steer_fn: ws::SteerFn = Arc::new(move |text: &str| {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        if !st.open {
            return false;
        }
        if st.current.is_none() {
            // Before the response has an id: sent as soon as it has one.
            st.early.push(text.to_string());
            return true;
        }
        let payload =
            json!({"type": "response.steer", "previous_response_id": st.current, "input": text});
        if !sender.send_json(&payload) {
            return false;
        }
        st.pending.push(text.to_string());
        true
    });
    *steer.lock().unwrap_or_else(|e| e.into_inner()) = Some(steer_fn);
    let _guard = SteerSlotGuard(steer);
    if !socket.send_json(&request) {
        return Err(SendError::WsFallback(
            "the WebSocket closed before the request went out".into(),
        ));
    }
    let mut output: Vec<Value> = Vec::new();
    let mut consumed: Vec<String> = Vec::new();
    let mut earlier: Vec<Value> = Vec::new();
    let mut items = ResponseItems::default();
    let mut last: Option<Value> = None;
    let mut streaming = true;
    loop {
        if ex.cancelled() {
            return Err(SendError::Cancelled);
        }
        let text = match socket.recv_json(std::time::Duration::from_millis(100)) {
            None => {
                if last_data.elapsed().as_secs_f64() >= stall_s {
                    return Err(SendError::Interrupted(format!(
                        "the WebSocket stalled: only keep-alives and no reply data for {stall_s} s"
                    )));
                }
                continue;
            }
            Some(Ok(text)) => text,
            Some(Err(err)) => {
                return Err(SendError::Interrupted(format!(
                    "the WebSocket closed before the response finished ({err})"
                )));
            }
        };
        last_data = std::time::Instant::now();
        let Ok(d) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if !d.is_object() {
            continue;
        }
        let kind = d["type"].as_str().unwrap_or("").to_string();
        let mut ended = false;
        if kind == "response.steer.accepted" {
            let mut st = chain.lock().unwrap_or_else(|e| e.into_inner());
            if !st.pending.is_empty() {
                let text = st.pending.remove(0);
                st.accepted.push(text);
            }
        } else if kind == "response.steer.failed" {
            let mut st = chain.lock().unwrap_or_else(|e| e.into_inner());
            if !st.pending.is_empty() {
                st.pending.remove(0);
            }
        } else {
            if kind == "response.created" {
                let mut st = chain.lock().unwrap_or_else(|e| e.into_inner());
                if st.current.is_some() {
                    // A continuation: it carries what was steered in, as user messages where they went in.
                    for text in std::mem::take(&mut st.accepted) {
                        output.push(user_message(&text));
                        consumed.push(text);
                    }
                }
                st.current = d["response"]["id"].as_str().map(str::to_string);
                let early = std::mem::take(&mut st.early);
                for text in early {
                    let payload = json!({"type": "response.steer", "previous_response_id": st.current, "input": text});
                    if socket.send_json(&payload) {
                        st.pending.push(text);
                    }
                }
                drop(st);
                items = ResponseItems::default();
                streaming = true;
            }
            ex.on_stream(&kind, &d)?;
            match kind.as_str() {
                "response.output_item.done" if d["item"].is_object() => items.add(&d),
                "response.completed" | "response.incomplete" => {
                    let fin = items.finish(&d);
                    if let Some(previous) = last.replace(fin) {
                        earlier.push(previous);
                    }
                    if let Some(items) = last.as_ref().and_then(|l| l["output"].as_array()) {
                        output.extend(items.iter().cloned());
                    }
                    streaming = false;
                    ended = true;
                }
                "response.failed" => {
                    let err = d["response"]["error"].clone();
                    let err = if truthy(&err) { err } else { json!({}) };
                    let code = err["code"].as_str().map(str::to_string);
                    if steer_refused(code.as_deref(), err["message"].as_str().unwrap_or_default()) {
                        return Err(SendError::WsFallback(
                            err["message"].as_str().unwrap_or_default().to_string(),
                        ));
                    }
                    return Err(SendError::stream_failure(
                        code,
                        pyjson::default(&json!({"error": err})),
                    ));
                }
                "error" => {
                    let code = d["code"]
                        .as_str()
                        .filter(|c| !c.is_empty())
                        .or_else(|| d["error"]["code"].as_str())
                        .map(str::to_string);
                    let message = d["message"]
                        .as_str()
                        .or_else(|| d["error"]["message"].as_str())
                        .unwrap_or_default();
                    if steer_refused(code.as_deref(), message) {
                        // The service takes `response.create` here but not steering: HTTPS from now on, and the
                        // message waits in the inbox for the next step.
                        return Err(SendError::WsFallback(message.to_string()));
                    }
                    return Err(SendError::stream_failure(code, text.clone()));
                }
                _ => {}
            }
        }
        if !streaming && (ended || kind.starts_with("response.steer.")) {
            let mut st = chain.lock().unwrap_or_else(|e| e.into_inner());
            let calls = last
                .as_ref()
                .and_then(|l| l["output"].as_array())
                .is_some_and(|out| out.iter().any(|it| it["type"] == "function_call"));
            if calls || (st.pending.is_empty() && st.accepted.is_empty()) {
                // What is left waits in the inbox for the next call.
                st.current = None;
                st.open = false;
                break;
            }
        }
    }
    let mut result = last.unwrap_or_else(|| json!({}));
    result["output"] = Value::Array(output);
    result["_steered"] = json!(consumed);
    if !earlier.is_empty() {
        result["_earlier"] = Value::Array(earlier);
    }
    check_json_reply(result, |d| {
        matches!(d["status"].as_str(), Some("completed" | "incomplete"))
            && (d.get("output").is_none() || d["output"].is_array())
    })
}

/// Whether an error says this service took the socket's `response.create` but cannot steer a response.
fn steer_refused(code: Option<&str>, message: &str) -> bool {
    if code == Some("unsupported_message") {
        return message.to_ascii_lowercase().contains("steer");
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("response.steer") && (lower.contains("not") || lower.contains("unsupported"))
}

/// A user message from text, in this API's item shape (a steered message's place in the chain).
fn user_message(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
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
    fn opencode_responses_requests_carry_the_opencode_session_header() {
        let mut cfg = Config::defaults();
        cfg.set(
            "api_base",
            json!("https://opencode.ai/inference/go/openai/v1"),
        );
        let tools = json!([]);
        let items = vec![json!({"type": "message", "role": "user", "content": []})];
        let mut request_ends = Vec::new();
        let mut no_stream_options = false;
        let req = Request {
            cfg: &cfg,
            prompt: "p",
            items: &items,
            tools: &tools,
            session_id: "0123456789abcdef0123456789abcdef",
            opencode_session: "ses_stable",
            request_ends: &mut request_ends,
            no_stream_options: &mut no_stream_options,
            token: None,
            chatgpt: false,
            keepalive: false,
        };
        let (_, headers, _) = request_parts(&req, false);
        assert!(headers.contains(&("x-opencode-session".to_string(), "ses_stable".to_string())));
    }

    #[test]
    fn stream_output_comes_from_item_events_in_index_order() {
        let stream = "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"b\"}}\n\n\
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"a\"}}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
        let resp = read_stream(stream.as_bytes(), 3600.0, &mut Quiet).unwrap();
        assert_eq!(resp["output"][0]["type"], "a");
        assert_eq!(resp["output"][1]["type"], "b");
    }

    #[test]
    fn a_stream_without_its_final_event_is_interrupted() {
        let err = read_stream(
            "data: {\"type\":\"response.created\"}\n\n".as_bytes(),
            3600.0,
            &mut Quiet,
        )
        .unwrap_err();
        assert!(matches!(err, SendError::Interrupted(_)));
    }

    #[test]
    fn failed_stream_reports_its_code() {
        let stream = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n";
        match read_stream(stream.as_bytes(), 3600.0, &mut Quiet).unwrap_err() {
            SendError::StreamFailure { code, .. } => {
                assert_eq!(code.as_deref(), Some("server_error"))
            }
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
        assert_eq!(
            items[3],
            json!({"type": "function_call_output", "call_id": "b", "output": "lost"})
        );
        assert_eq!(items[4]["type"], "message");
    }

    /// A fake Responses service over a plain socket: the handshake, a response steered mid-stream, and the
    /// continuation the service sends back. Verifies the whole client state machine without a real service.
    #[test]
    fn a_steer_continues_the_response_and_is_reported() {
        use base64::Engine;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0x80 | opcode];
            match payload.len() {
                n if n < 126 => out.push(n as u8),
                n if n < 65536 => {
                    out.push(126);
                    out.extend_from_slice(&(n as u16).to_be_bytes());
                }
                n => {
                    out.push(127);
                    out.extend_from_slice(&(n as u64).to_be_bytes());
                }
            }
            out.extend_from_slice(payload);
            out
        }

        fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
            let mut head = [0u8; 2];
            stream.read_exact(&mut head).unwrap();
            let mut len = (head[1] & 0x7F) as usize;
            if len == 126 {
                let mut size = [0u8; 2];
                stream.read_exact(&mut size).unwrap();
                len = u16::from_be_bytes(size) as usize;
            } else if len == 127 {
                let mut size = [0u8; 8];
                stream.read_exact(&mut size).unwrap();
                len = u64::from_be_bytes(size) as usize;
            }
            let mut mask = [0u8; 4];
            stream.read_exact(&mut mask).unwrap();
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).unwrap();
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            (head[0] & 0x0F, payload)
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let key = text
                .lines()
                .find_map(|l| {
                    l.strip_prefix("Sec-WebSocket-Key: ")
                        .map(|v| v.trim().to_string())
                })
                .expect("a key");
            let accept = base64::engine::general_purpose::STANDARD
                .encode(ws::sha1(format!("{key}{}", ws::GUID).as_bytes()));
            let reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            stream.write_all(reply.as_bytes()).unwrap();
            let (op, body) = read_frame(&mut stream);
            assert_eq!(op, 1);
            let create: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(create["type"], "response.create");
            for event in [
                r#"{"type":"response.created","response":{"id":"r1"}}"#,
                r#"{"type":"response.output_text.delta","delta":"hello"}"#,
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}}"#,
            ] {
                stream.write_all(&frame(1, event.as_bytes())).unwrap();
            }
            let (op, body) = read_frame(&mut stream);
            assert_eq!(op, 1);
            let steer: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(steer["type"], "response.steer");
            assert_eq!(steer["previous_response_id"], "r1");
            for event in [
                r#"{"type":"response.steer.accepted"}"#,
                r#"{"type":"response.completed","response":{"id":"r1","status":"completed","usage":{"input_tokens":1,"output_tokens":1}}}"#,
                r#"{"type":"response.created","response":{"id":"r2"}}"#,
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ping"}]}}"#,
                r#"{"type":"response.completed","response":{"id":"r2","status":"completed","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            ] {
                stream.write_all(&frame(1, event.as_bytes())).unwrap();
            }
        });

        struct SteerOnFirstDelta {
            slot: super::super::SteerSlot,
            sent: bool,
        }
        impl Exchange for SteerOnFirstDelta {
            fn sending(&mut self, _: &Value, _: &str, _: Option<&[usize]>) {}
            fn on_stream(&mut self, kind: &str, _: &Value) -> Result<(), SendError> {
                if kind == "response.output_text.delta" && !self.sent {
                    self.sent = true;
                    let sent = self
                        .slot
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|steer| steer("also say ping"));
                    assert!(
                        sent,
                        "the steer function must be installed while the call runs"
                    );
                }
                Ok(())
            }
            fn cancelled(&self) -> bool {
                false
            }
        }

        let mut cfg = crate::config::Config::defaults();
        cfg.set("api_base", json!(format!("http://127.0.0.1:{port}/v1")));
        let slot: super::super::SteerSlot = Default::default();
        let mut exchange = SteerOnFirstDelta {
            slot: slot.clone(),
            sent: false,
        };
        let body =
            json!({"model": "m", "instructions": "", "input": [], "stream": true, "store": false});
        let url = format!("http://127.0.0.1:{port}/v1/responses");
        let out = send_ws(&cfg, &url, &[], &body, &mut exchange, &slot).expect("a response");
        assert_eq!(out["_steered"], json!(["also say ping"]));
        let output = out["output"].as_array().expect("output");
        assert_eq!(output.len(), 3, "{output:?}");
        assert_eq!(output[1]["role"], "user");
        assert_eq!(out["_earlier"].as_array().map(Vec::len), Some(1));
        server.join().unwrap();
    }
    /// A real call over the WebSocket mode against the service in `HANDFREE_WS_URL`, steering once mid-response.
    /// Not run by default: it costs one small request. `HANDFREE_WS_MODEL` names the model.
    #[test]
    #[ignore]
    fn live_steer() {
        let Ok(url) = std::env::var("HANDFREE_WS_URL") else {
            return;
        };
        let model = std::env::var("HANDFREE_WS_MODEL").unwrap_or_else(|_| "gpt-6".into());
        let mut cfg = crate::config::Config::defaults();
        cfg.set("api_base", json!(url));
        cfg.set("model", json!(model));
        let body = json!({
            "model": cfg.model(),
            "instructions": "You are terse.",
            "input": [{"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "Say the word: pong"}]}],
            "stream": true,
            "store": false,
        });
        let slot: super::super::SteerSlot = Default::default();
        let steered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = steered.clone();
        let slot_for_thread = slot.clone();
        std::thread::spawn(move || {
            // Wait until the call has left its steer function, then push one message into the running response.
            for _ in 0..200 {
                if slot_for_thread.lock().unwrap().is_some() {
                    std::thread::sleep(std::time::Duration::from_millis(800));
                    if let Some(steer) = slot_for_thread.lock().unwrap().as_ref() {
                        flag.store(
                            steer("Also say the word: ping"),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                    }
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        struct Sink;
        impl Exchange for Sink {
            fn sending(&mut self, _: &Value, _: &str, _: Option<&[usize]>) {}
            fn on_stream(&mut self, _: &str, _: &Value) -> Result<(), SendError> {
                Ok(())
            }
            fn cancelled(&self) -> bool {
                false
            }
        }
        let mut sink = Sink;
        let out = match send_ws(
            &cfg,
            &format!("{url}/responses"),
            &[],
            &body,
            &mut sink,
            &slot,
        ) {
            Ok(out) => out,
            Err(SendError::WsFallback(detail)) => {
                eprintln!("the service refused steering (falling back to HTTPS): {detail}");
                return;
            }
            Err(err) => panic!("a response, not {err:?}"),
        };
        eprintln!(
            "steered={} output={}",
            steered.load(std::sync::atomic::Ordering::SeqCst),
            out["output"]
        );
        assert!(matches!(
            out["status"].as_str(),
            Some("completed" | "incomplete")
        ));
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
