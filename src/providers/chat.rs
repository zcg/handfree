//! OpenAI-compatible Chat Completions (OpenRouter, Gemini, DeepSeek, Kimi, Qwen, vLLM, Ollama, ...). The transcript
//! is the `messages` list without the system message, which comes from prompt.md.

use super::{
    Digest, Exchange, Request, SendError, ToolCall, check_json_reply, deployment, http,
    response_timeout, responses::read_reply, sse, stall_timeout, text_of,
};
use crate::config::truthy;
use crate::home::sha256_hex;
use crate::pyjson;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

const REASONING_KEYS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_details"];
const INTERLEAVED_HOSTS: [&str; 12] = [
    "deepseek.com",
    "moonshot.ai",
    "moonshot.cn",
    "kimi.ai",
    "kimi.com",
    "bigmodel.cn",
    "z.ai",
    "minimax.io",
    "minimax.cn",
    "minimaxi.com",
    "aliyuncs.com",
    "qwencloud.com",
];
const MISTRAL_MODELS: [&str; 5] = ["mistral", "codestral", "devstral", "ministral", "pixtral"];

pub fn user(parts: &[Value]) -> Value {
    if parts.iter().all(|p| p["type"] == "input_text") {
        let text: String = parts
            .iter()
            .map(|p| p["text"].as_str().unwrap_or_default())
            .collect();
        return json!({"role": "user", "content": text});
    }
    let content: Vec<Value> = parts
        .iter()
        .map(|p| {
            if p["type"] == "input_image" {
                json!({"type": "image_url", "image_url": {"url": p.get("image_url").cloned().unwrap_or(Value::Null)}})
            } else {
                json!({"type": "text", "text": p.get("text").cloned().unwrap_or_else(|| json!(""))})
            }
        })
        .collect();
    json!({"role": "user", "content": content})
}

pub fn pair_calls(items: &mut Vec<Value>, text: &str) -> usize {
    let missing: HashSet<String> = open_calls(items).iter().map(pyjson::default).collect();
    let mut added = 0;
    let mut i = 0;
    while i < items.len() {
        let ids: Vec<Value> = if items[i]["role"] == "assistant" {
            items[i]["tool_calls"]
                .as_array()
                .map(|c| c.iter().map(|c| c["id"].clone()).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let new: Vec<Value> = ids
            .into_iter()
            .filter(|c| missing.contains(&pyjson::default(c)))
            .map(|c| json!({"role": "tool", "tool_call_id": c, "content": text}))
            .collect();
        let n = new.len();
        items.splice(i + 1..i + 1, new);
        added += n;
        i += 1 + n;
    }
    added
}

pub fn digest(resp: &Value, keep_reasoning: bool) -> Digest {
    let mut msg = match &resp["output"] {
        Value::Object(m) if !m.is_empty() => m.clone(),
        _ => json!({"role": "assistant", "content": ""})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    };
    if !keep_reasoning {
        for k in REASONING_KEYS {
            msg.shift_remove(k);
        }
    }
    let calls = msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .map(|c| ToolCall {
                    call_id: c["id"].clone(),
                    name: c["function"]["name"].clone(),
                    arguments: c["function"]["arguments"]
                        .as_str()
                        .filter(|a| !a.is_empty())
                        .unwrap_or("{}")
                        .to_string(),
                    invalid: None,
                })
                .collect()
        })
        .unwrap_or_default();
    let text = text_of(msg.get("content").unwrap_or(&Value::Null));
    Digest {
        items: vec![Value::Object(msg)],
        calls,
        text,
    }
}

pub fn open_calls(items: &[Value]) -> Vec<Value> {
    let answered: HashSet<String> = items
        .iter()
        .filter(|i| i["role"] == "tool")
        .map(|i| pyjson::default(&i["tool_call_id"]))
        .collect();
    items
        .iter()
        .filter(|i| i["role"] == "assistant")
        .flat_map(|i| i["tool_calls"].as_array().cloned().unwrap_or_default())
        .filter(|c| !answered.contains(&pyjson::default(&c["id"])))
        .map(|c| c["id"].clone())
        .collect()
}

pub fn strip_reasoning(items: &mut [Value]) -> usize {
    let mut removed = 0;
    for it in items.iter_mut() {
        if let Some(obj) = it.as_object_mut() {
            for key in REASONING_KEYS {
                if obj.shift_remove(key).is_some() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

pub fn tools(specs: &Value) -> Value {
    Value::Array(
        specs
            .as_array()
            .map(|specs| {
                specs
                    .iter()
                    .map(|t| json!({"type": "function", "function": {"name": t["name"], "description": t["description"], "parameters": t["parameters"]}}))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// (host, model as given in lower case, the model's own slug).
fn target(api_base: &str, model: &str) -> (String, String, String) {
    let raw = model.to_lowercase();
    let slug = raw
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .to_string();
    (http::host_of(api_base), raw, slug)
}

fn starts_with_any(s: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| s.starts_with(p))
}

/// Whether `host` is `domain` itself or one of its subdomains (never a look-alike suffix such as evil-domain).
fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn ends_with_any(s: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|p| domain_matches(s, p))
}

/// Model families that expect their earlier reasoning back during tool-call turns.
fn interleaved_model(slug: &str) -> bool {
    let digit = |s: &str, lo: char| {
        s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() && c >= lo)
    };
    if let Some(rest) = slug.strip_prefix("deepseek-") {
        return rest.starts_with("reasoner")
            || rest.strip_prefix('r').is_some_and(|r| digit(r, '0'))
            || rest.starts_with("v3.2")
            || rest.strip_prefix('v').is_some_and(|r| digit(r, '4'))
            || rest.starts_with("flash");
    }
    if let Some(rest) = slug.strip_prefix("kimi-k") {
        return digit(rest, '2');
    }
    if let Some(rest) = slug.strip_prefix("glm-") {
        return rest.strip_prefix("4.").is_some_and(|r| digit(r, '5')) || digit(rest, '5');
    }
    if let Some(rest) = slug.strip_prefix("minimax-m") {
        return digit(rest, '2');
    }
    if let Some(rest) = slug.strip_prefix("qwen") {
        return digit(rest, '3');
    }
    slug.starts_with("qwq")
}

fn fills_empty_model(slug: &str) -> bool {
    let digit = |s: &str, lo: char| {
        s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() && c >= lo)
    };
    if let Some(rest) = slug.strip_prefix("deepseek-") {
        return rest.starts_with("reasoner")
            || rest.strip_prefix('r').is_some_and(|r| digit(r, '0'))
            || rest.strip_prefix('v').is_some_and(|r| digit(r, '4'));
    }
    if let Some(rest) = slug.strip_prefix("kimi-k") {
        return digit(rest, '2');
    }
    slug.starts_with("glm-")
}

/// (send earlier reasoning, fill an empty reasoning_content on tool-call turns).
fn sends_reasoning(setting: &Value, host: &str, slug: &str, items: &[Value]) -> (bool, bool) {
    let interleaved = INTERLEAVED_HOSTS.iter().any(|h| domain_matches(host, h))
        || interleaved_model(slug)
        || items.iter().any(|i| truthy(&i["reasoning_details"]));
    let fill_empty = ends_with_any(
        host,
        &[
            "deepseek.com",
            "moonshot.ai",
            "moonshot.cn",
            "kimi.ai",
            "kimi.com",
            "bigmodel.cn",
            "z.ai",
        ],
    ) || fills_empty_model(slug);
    match setting {
        Value::Bool(true) => return (true, fill_empty),
        Value::Bool(false) => return (false, false),
        Value::String(s) if matches!(s.as_str(), "on" | "true" | "always") => {
            return (true, fill_empty);
        }
        Value::String(s) if matches!(s.as_str(), "off" | "false" | "never") => {
            return (false, false);
        }
        _ => {}
    }
    (
        interleaved || domain_matches(host, "openrouter.ai"),
        fill_empty,
    )
}

/// The provider's field names for a reasoning effort, without changing the level. `request_extra` overrides them.
fn effort_fields(effort: &Value, host: &str, slug: &str) -> Value {
    if !truthy(effort) {
        return json!({});
    }
    let eff = match effort {
        Value::String(s) => s.clone(),
        other => pyjson::default(other),
    };
    let off = eff == "none" || eff == "off";
    if domain_matches(host, "openrouter.ai") {
        return json!({"reasoning": {"effort": if off { "none" } else { eff.as_str() }}});
    }
    if domain_matches(host, "deepseek.com")
        || starts_with_any(slug, &["deepseek-reasoner", "deepseek-v3.2", "deepseek-v4"])
    {
        if off {
            return json!({"thinking": {"type": "disabled"}});
        }
        let mut out = json!({"thinking": {"type": "enabled"}});
        if starts_with_any(slug, &["deepseek-v4", "deepseek-flash"]) {
            out["reasoning_effort"] = json!(eff);
        }
        return out;
    }
    if ends_with_any(host, &["moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com"])
        || starts_with_any(slug, &["kimi-k2", "kimi-k3"])
    {
        if slug.starts_with("kimi-k3") {
            return if off {
                json!({})
            } else {
                json!({"reasoning_effort": eff})
            };
        }
        if slug.starts_with("kimi-k2.7") {
            return json!({"thinking": {"type": "enabled"}});
        }
        if starts_with_any(slug, &["kimi-k2.5", "kimi-k2.6"]) {
            return json!({"thinking": {"type": if off { "disabled" } else { "enabled" }}});
        }
        return json!({});
    }
    if ends_with_any(host, &["bigmodel.cn", "z.ai"])
        || starts_with_any(slug, &["glm-4.5", "glm-4.6", "glm-4.7", "glm-5"])
    {
        if slug.starts_with("glm-5.3") {
            return if off {
                json!({"thinking": {"type": "enabled"}})
            } else {
                json!({"thinking": {"type": "enabled"}, "reasoning_effort": eff})
            };
        }
        return json!({"thinking": {"type": if off { "disabled" } else { "enabled" }}});
    }
    if ends_with_any(host, &["minimax.io", "minimax.cn", "minimaxi.com"])
        || starts_with_any(slug, &["minimax-m2", "minimax-m3"])
    {
        if slug.starts_with("minimax-m3.1") {
            return json!({});
        }
        if slug.starts_with("minimax-m3") {
            return json!({"thinking": {"type": if off { "disabled" } else { "adaptive" }}});
        }
        return json!({});
    }
    if ends_with_any(host, &["aliyuncs.com", "qwencloud.com"]) {
        if off {
            return json!({"enable_thinking": false});
        }
        let mut out = json!({"enable_thinking": true});
        if starts_with_any(slug, &["qwen3.8", "qwen4"]) {
            out["reasoning_effort"] = json!(eff);
        }
        return out;
    }
    if domain_matches(host, "mistral.ai")
        || starts_with_any(
            slug,
            &["mistral-large-4", "mistral-medium-26", "mistral-medium-3"],
        )
    {
        if slug.starts_with("mistral-large-4") {
            return if off {
                json!({})
            } else {
                json!({"reasoning_effort": eff})
            };
        }
        if starts_with_any(slug, &["mistral-medium-26", "mistral-medium-3"]) {
            return json!({"reasoning_effort": if off { "none" } else { eff.as_str() }});
        }
        return json!({});
    }
    if domain_matches(host, "groq.com") && starts_with_any(slug, &["gpt-oss", "qwen3"]) {
        if off {
            return if slug.starts_with("qwen3") {
                json!({"reasoning_effort": "none"})
            } else {
                json!({})
            };
        }
        return json!({"reasoning_effort": eff});
    }
    let google = domain_matches(host, "generativelanguage.googleapis.com");
    if google
        || starts_with_any(
            slug,
            &[
                "gemini-2.5",
                "gemini-3",
                "gemini-4",
                "o1",
                "o3",
                "o4",
                "gpt-5",
                "gpt-6",
                "grok-3-mini",
                "grok-4",
                "qwen3",
                "qwen4",
            ],
        )
    {
        if off && google {
            return json!({});
        }
        return json!({"reasoning_effort": eff});
    }
    json!({})
}

fn mistral_id(raw: &Value, mapping: &mut HashMap<String, String>) -> String {
    let s = match raw {
        Value::String(s) => s.clone(),
        v if !truthy(v) => String::new(),
        v => pyjson::default(v),
    };
    if let Some(id) = mapping.get(&s) {
        return id.clone();
    }
    let clean: String = s.chars().filter(|c| c.is_alphanumeric()).collect();
    let digest = sha256_hex(s.as_bytes());
    let mut cand: String = if clean.chars().count() >= 9 {
        clean.chars().take(9).collect()
    } else {
        (clean + &digest).chars().take(9).collect()
    };
    if cand.is_empty() {
        cand = "call00001".into();
    }
    let used: HashSet<&String> = mapping.values().collect();
    while used.contains(&cand) {
        cand = sha256_hex(format!("{cand}x").as_bytes())[..9].to_string();
    }
    mapping.insert(s, cand.clone());
    cand
}

/// OpenRouter forwards Anthropic `cache_control` breakpoints on `anthropic/*` models.
fn mark_anthropic_cache(messages: &mut [Value]) {
    let n = messages.len();
    let targets: Vec<usize> = if n > 1 { vec![0, n - 1] } else { vec![0] };
    for idx in targets {
        let Some(m) = messages.get_mut(idx) else {
            continue;
        };
        match m["content"].clone() {
            Value::String(c) if !c.is_empty() => {
                m["content"] =
                    json!([{"type": "text", "text": c, "cache_control": {"type": "ephemeral"}}]);
            }
            Value::Array(mut blocks)
                if blocks
                    .last()
                    .is_some_and(|b| b.is_object() && b.get("cache_control").is_none()) =>
            {
                if let Some(last) = blocks.last_mut() {
                    last["cache_control"] = json!({"type": "ephemeral"});
                }
                m["content"] = Value::Array(blocks);
            }
            _ => {}
        }
    }
}

/// Check the source schema, not the payload: existing API-native images must keep their bytes and URLs.
fn valid_image_source(source: &Value) -> bool {
    match source["type"].as_str() {
        Some("url") => source["url"].as_str().is_some_and(|u| !u.is_empty()),
        Some("base64") => {
            matches!(
                source["media_type"].as_str(),
                Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
            ) && source["data"].as_str().is_some_and(|d| !d.is_empty())
        }
        _ => false,
    }
}

/// Repair known content-part wrappers on send; the editable transcript keeps the original attachments and block
/// names. A Chat Completions message takes `text` and `image_url` parts, while an edited transcript may carry the
/// other APIs' `input_text`, `output_text`, `input_image` and `image` blocks.
fn normalize_parts(items: &[Value]) -> Vec<Value> {
    fn cache(obj: &Map<String, Value>) -> Map<String, Value> {
        obj.get("cache_control")
            .map(|c| Map::from_iter([("cache_control".to_string(), c.clone())]))
            .unwrap_or_default()
    }
    fn part(block: &Value) -> Value {
        let Some(obj) = block.as_object() else {
            return block.clone();
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or_default();
        let cached = cache(obj);
        if matches!(kind, "input_text" | "output_text")
            && let Some(text) = obj.get("text").and_then(Value::as_str)
        {
            let mut out = Map::from_iter([
                ("type".to_string(), json!("text")),
                ("text".to_string(), json!(text)),
            ]);
            out.extend(cached);
            return Value::Object(out);
        }
        if !matches!(kind, "image_url" | "input_image" | "image") {
            return block.clone();
        }
        let mut raw = obj.get("image_url").cloned().unwrap_or(Value::Null);
        if kind == "image_url"
            && raw.as_object().is_some_and(|r| {
                r.get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty())
            })
        {
            return block.clone();
        }
        let mut detail = obj.get("detail").cloned();
        if kind == "image" {
            let source = obj.get("source").cloned().unwrap_or(Value::Null);
            raw = Value::Null;
            if valid_image_source(&source) {
                raw = if source["type"] == "url" {
                    source["url"].clone()
                } else {
                    json!(format!(
                        "data:{};base64,{}",
                        source["media_type"].as_str().unwrap_or("image/png"),
                        source["data"].as_str().unwrap_or("")
                    ))
                };
            }
        }
        // Models sometimes paste an entire image block into its own image_url field.
        while let Some(inner) = raw.as_object() {
            if let Some(d) = inner.get("detail") {
                detail = Some(d.clone());
            }
            if inner
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|u| !u.is_empty())
            {
                raw = inner["url"].clone();
                break;
            }
            raw = inner.get("image_url").cloned().unwrap_or(Value::Null);
        }
        if let Some(url_text) = raw.as_str().filter(|u| !u.is_empty()) {
            let mut url = Map::from_iter([("url".to_string(), json!(url_text))]);
            if matches!(
                detail.as_ref().and_then(Value::as_str),
                Some("auto" | "low" | "high")
            ) {
                url.insert("detail".into(), detail.unwrap_or(Value::Null));
            }
            let mut out = Map::from_iter([
                ("type".to_string(), json!("image_url")),
                ("image_url".to_string(), Value::Object(url)),
            ]);
            out.extend(cached);
            return Value::Object(out);
        }
        let mut out = Map::from_iter([
            ("type".to_string(), json!("text")),
            (
                "text".to_string(),
                json!("[harness] image not sent: missing or invalid image URL or source."),
            ),
        ]);
        out.extend(cached);
        Value::Object(out)
    }
    items
        .iter()
        .map(|m| {
            let Some(obj) = m.as_object() else {
                return m.clone();
            };
            let Some(content) = obj.get("content").and_then(Value::as_array) else {
                return m.clone();
            };
            let mut out = obj.clone();
            out.insert(
                "content".into(),
                Value::Array(content.iter().map(part).collect()),
            );
            Value::Object(out)
        })
        .collect()
}

pub fn body(req: &Request) -> Value {
    let cfg = req.cfg;
    let (host, raw, slug) = target(&cfg.text_or("api_base", ""), &cfg.text_or("model", ""));
    let setting = cfg
        .0
        .get("send_reasoning")
        .cloned()
        .unwrap_or_else(|| json!("auto"));
    let (send_reasoning, fill_empty) = sends_reasoning(&setting, &host, &slug, req.items);
    let mistral = domain_matches(&host, "mistral.ai") || starts_with_any(&slug, &MISTRAL_MODELS);
    let mut id_map = HashMap::new();
    let mut messages: Vec<Value> = vec![json!({"role": "system", "content": req.prompt})];
    let items = normalize_parts(req.items);
    for it in &items {
        let role = it["role"].as_str().unwrap_or_default();
        if role == "assistant" {
            let mut m: Map<String, Value> = it.as_object().cloned().unwrap_or_default();
            if !send_reasoning {
                for k in REASONING_KEYS {
                    m.shift_remove(k);
                }
            }
            let get = |m: &Map<String, Value>, k: &str| m.get(k).is_some_and(truthy);
            let has_reasoning = REASONING_KEYS.iter().any(|k| get(&m, k));
            if !get(&m, "content") && !get(&m, "tool_calls") && !(send_reasoning && has_reasoning) {
                continue;
            }
            if m.get("content").is_none_or(Value::is_null) {
                m.insert("content".into(), json!(""));
            }
            if send_reasoning
                && fill_empty
                && get(&m, "tool_calls")
                && !m.contains_key("reasoning_content")
            {
                let r = match m.get("reasoning") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) if truthy(v) => pyjson::default(v),
                    _ => String::new(),
                };
                m.insert("reasoning_content".into(), json!(r));
            }
            if mistral && get(&m, "tool_calls") {
                let calls: Vec<Value> = m["tool_calls"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|mut tc| {
                        let id = mistral_id(&tc["id"], &mut id_map);
                        tc["id"] = json!(id);
                        tc
                    })
                    .collect();
                m.insert("tool_calls".into(), Value::Array(calls));
            }
            messages.push(Value::Object(m));
        } else if role == "tool" && mistral {
            let mut m = it.clone();
            m["tool_call_id"] = json!(mistral_id(&it["tool_call_id"], &mut id_map));
            messages.push(m);
        } else {
            if mistral && role == "user" && messages.last().is_some_and(|l| l["role"] == "tool") {
                messages.push(json!({"role": "assistant", "content": "Done."}));
            }
            messages.push(it.clone());
        }
    }
    if domain_matches(&host, "openrouter.ai")
        && (raw.contains("anthropic/") || slug.starts_with("claude-"))
    {
        mark_anthropic_cache(&mut messages);
    }
    let stream = cfg.flag("stream", true);
    let mut body = json!({
        "model": deployment(&cfg.model(), cfg.get("accounts")),
        "messages": messages,
        "tools": tools(req.tools),
        "stream": stream,
    });
    if stream && !*req.no_stream_options {
        body["stream_options"] = json!({"include_usage": true});
    }
    if let Some(n) = cfg.number("max_output_tokens") {
        let key = if starts_with_any(&slug, &["o1", "o3", "o4", "gpt-5", "gpt-6"]) {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[key] = json!(n as i64);
    }
    merge(
        &mut body,
        &effort_fields(cfg.get("reasoning_effort"), &host, &slug),
    );
    merge(&mut body, cfg.get("request_extra"));
    body
}

fn merge(body: &mut Value, extra: &Value) {
    if let (Some(body), Value::Object(extra)) = (body.as_object_mut(), extra) {
        for (k, v) in extra {
            body.insert(k.clone(), v.clone());
        }
    }
}

fn usage(u: &Value) -> Value {
    let details = &u["prompt_tokens_details"];
    let int = |v: &Value| crate::config::number(v).unwrap_or(0.0) as i64;
    let cached = if truthy(&details["cached_tokens"]) {
        int(&details["cached_tokens"])
    } else {
        int(&u["prompt_cache_hit_tokens"])
    };
    let mut out = json!({
        "input_tokens": int(&u["prompt_tokens"]),
        "input_tokens_details": {"cached_tokens": cached, "cache_write_tokens": int(&details["cache_write_tokens"])},
        "output_tokens": int(&u["completion_tokens"]),
        "output_tokens_details": {"reasoning_tokens": int(&u["completion_tokens_details"]["reasoning_tokens"])},
    });
    if let Some(cost) = u["cost"].as_f64() {
        out["cost_usd"] = json!(cost);
    }
    if u["is_byok"] == true {
        let upstream = u["cost_details"]["upstream_inference_cost"].as_f64();
        out["byok_cost_usd"] = match upstream {
            Some(upstream) if upstream.is_finite() && upstream >= 0.0 => {
                json!(out["cost_usd"].as_f64().unwrap_or(0.0) + upstream)
            }
            _ => Value::Null,
        };
    }
    out
}

fn normalized(
    msg: Value,
    usage_raw: &Value,
    model: Value,
    finish: Option<&str>,
    refused: bool,
) -> Value {
    let length = finish == Some("length");
    json!({
        "output": msg,
        "usage": usage(usage_raw),
        "model": model,
        "status": if length { "incomplete" } else { "completed" },
        "refusal": if refused || finish == Some("content_filter") { json!({"type": "refusal"}) } else { Value::Null },
        "incomplete_details": if length { json!({"reason": "length"}) } else { Value::Null },
    })
}

fn from_json(data: &Value, used: &HashSet<String>) -> Value {
    let choice = data["choices"].get(0).cloned().unwrap_or_else(|| json!({}));
    let msg = &choice["message"];
    let content = if truthy(&msg["content"]) {
        msg["content"].clone()
    } else {
        json!("")
    };
    let mut out = json!({"role": "assistant", "content": content});
    if truthy(&msg["tool_calls"]) {
        let mut calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
        fill_chat_call_ids(&mut calls, used);
        out["tool_calls"] = Value::Array(calls);
    }
    if truthy(&msg["reasoning_content"]) || truthy(&msg["reasoning"]) {
        out["reasoning_content"] = if truthy(&msg["reasoning_content"]) {
            msg["reasoning_content"].clone()
        } else {
            msg["reasoning"].clone()
        };
    }
    if truthy(&msg["reasoning_details"]) {
        out["reasoning_details"] = msg["reasoning_details"].clone();
    }
    let finish = choice["finish_reason"].as_str();
    normalized(
        out,
        &data["usage"],
        data["model"].clone(),
        finish,
        truthy(&msg["refusal"]),
    )
}

/// Accumulates streamed indexed dicts (such as OpenRouter `reasoning_details`).
fn merge_stream_list(acc: &mut Vec<Value>, incoming: &Value) {
    let Some(incoming) = incoming.as_array() else {
        return;
    };
    for item in incoming.iter().filter(|i| i.is_object()) {
        let idx = item["index"]
            .as_i64()
            .filter(|i| *i >= 0 && (*i as usize) < acc.len())
            .map(|i| i as usize);
        match idx {
            Some(i) if acc[i]["type"] == item["type"] => {
                let cur = &mut acc[i];
                for (k, v) in item.as_object().into_iter().flatten() {
                    if matches!(k.as_str(), "text" | "summary" | "data" | "signature")
                        && v.is_string()
                    {
                        let before = cur[k.as_str()].as_str().unwrap_or_default().to_string();
                        cur[k.as_str()] = json!(before + v.as_str().unwrap_or_default());
                    } else if !v.is_null() {
                        cur[k.as_str()] = v.clone();
                    }
                }
            }
            _ => acc.push(item.clone()),
        }
    }
}

/// Tool-call IDs already in the transcript, so synthetic fallback IDs never collide across turns.
fn used_call_ids(items: &[Value]) -> HashSet<String> {
    let mut used = HashSet::new();
    for item in items {
        if item["role"] != "assistant" {
            continue;
        }
        for call in item["tool_calls"].as_array().into_iter().flatten() {
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                used.insert(id.to_string());
            }
        }
    }
    used
}

fn fill_chat_call_ids(calls: &mut [Value], used: &HashSet<String>) {
    let mut seen: HashSet<String> = used.clone();
    for call in calls.iter() {
        if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
            seen.insert(id.to_string());
        }
    }
    for (n, call) in calls.iter_mut().enumerate() {
        let has_id = call["id"].as_str().is_some_and(|id| !id.is_empty());
        if !has_id {
            let mut k = n;
            while seen.contains(&format!("call_{k}")) {
                k += 1;
            }
            let id = format!("call_{k}");
            seen.insert(id.clone());
            call["id"] = json!(id);
        }
    }
}

/// Assemble streamed Chat Completions tool_calls deltas when `index` is omitted, null, or reused.
#[derive(Default)]
struct ChatCallAssembler {
    slots: Vec<((i64, usize), Value)>,
    by_index: HashMap<i64, usize>,
    by_id: HashMap<String, usize>,
    reused: HashSet<i64>,
    last: Option<usize>,
}

impl ChatCallAssembler {
    fn parse_index(raw: &Value) -> Option<i64> {
        match raw {
            Value::Bool(_) | Value::Null => None,
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    fn complete_json(text: &str) -> bool {
        !text.trim().is_empty() && serde_json::from_str::<Value>(text).is_ok()
    }

    fn new_slot(&mut self, idx: Option<i64>, tc_id: Option<&str>) -> usize {
        let next_idx = match idx {
            Some(idx) => idx,
            None => self
                .slots
                .iter()
                .map(|((idx, _), _)| *idx)
                .max()
                .map_or(0, |m| m + 1),
        };
        let order = self.slots.len();
        let slot =
            json!({"id": null, "type": "function", "function": {"name": "", "arguments": ""}});
        self.slots.push(((next_idx, order), slot));
        let at = self.slots.len() - 1;
        if let Some(idx) = idx {
            self.by_index.insert(idx, at);
        }
        if let Some(id) = tc_id {
            self.by_id.insert(id.to_string(), at);
        }
        at
    }

    fn pick_slot(
        &mut self,
        idx: Option<i64>,
        tc_id: Option<&str>,
        fn_name: &str,
    ) -> Result<usize, SendError> {
        // A continuation without an ID must not complete a different parallel command by accident.
        if tc_id.is_none()
            && self.slots.len() > 1
            && (idx.is_none() || idx.is_some_and(|i| self.reused.contains(&i)))
        {
            let pending: Vec<usize> = self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, ((index, _), slot))| {
                    (idx.is_none() || Some(*index) == idx)
                        && !Self::complete_json(
                            slot["function"]["arguments"].as_str().unwrap_or_default(),
                        )
                })
                .map(|(at, _)| at)
                .collect();
            if pending.len() > 1 {
                return Err(SendError::Interrupted(
                    "ambiguous tool-call continuation without a unique index or ID".into(),
                ));
            }
            if let Some(&at) = pending.first() {
                return Ok(at);
            }
        }
        if let Some(idx) = idx {
            if let Some(&existing) = self.by_index.get(&idx) {
                if let Some(id) = tc_id {
                    let old_id = self.slots[existing].1["id"].as_str().unwrap_or_default();
                    if !old_id.is_empty() && old_id != id {
                        self.reused.insert(idx);
                        let slot = match self.by_id.get(id).copied() {
                            Some(found) => found,
                            None => self.new_slot(Some(idx), Some(id)),
                        };
                        self.by_index.insert(idx, slot);
                        return Ok(slot);
                    }
                    self.by_id.insert(id.to_string(), existing);
                }
                return Ok(existing);
            }
            if let Some(id) = tc_id
                && let Some(&slot) = self.by_id.get(id)
            {
                self.by_index.insert(idx, slot);
                return Ok(slot);
            }
            return Ok(self.new_slot(Some(idx), tc_id));
        }
        if let Some(id) = tc_id {
            if let Some(&slot) = self.by_id.get(id) {
                return Ok(slot);
            }
            if let Some(last) = self.last
                && self.slots[last].1["id"].is_null()
                && fn_name.is_empty()
            {
                self.by_id.insert(id.to_string(), last);
                return Ok(last);
            }
            return Ok(self.new_slot(None, Some(id)));
        }
        if let Some(last) = self.last {
            // Start a new slot only when an unindexed, un-ID'd delta starts a new call after complete JSON args.
            let old_name = self.slots[last].1["function"]["name"]
                .as_str()
                .unwrap_or_default();
            let old_args = self.slots[last].1["function"]["arguments"]
                .as_str()
                .unwrap_or_default();
            if !fn_name.is_empty() && !old_name.is_empty() && Self::complete_json(old_args) {
                return Ok(self.new_slot(None, None));
            }
            return Ok(last);
        }
        Ok(self.new_slot(None, None))
    }

    fn add(&mut self, tc: &Value) -> Result<(), SendError> {
        let idx = Self::parse_index(&tc["index"]);
        let tc_id = tc["id"].as_str().filter(|id| !id.is_empty());
        let fn_obj = tc["function"].as_object();
        let fn_name = fn_obj
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let fn_args = fn_obj
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let slot = self.pick_slot(idx, tc_id, fn_name)?;
        self.last = Some(slot);
        if let Some(id) = tc_id {
            self.slots[slot].1["id"] = json!(id);
        }
        {
            let obj = &mut self.slots[slot].1;
            let name = format!(
                "{}{}",
                obj["function"]["name"].as_str().unwrap_or_default(),
                fn_name
            );
            let arguments = format!(
                "{}{}",
                obj["function"]["arguments"].as_str().unwrap_or_default(),
                fn_args
            );
            obj["function"]["name"] = json!(name);
            obj["function"]["arguments"] = json!(arguments);
        }
        // Keep vendor tool-call fields (e.g. Gemini `extra_content.google.thought_signature`).
        for (k, v) in tc.as_object().into_iter().flatten() {
            if matches!(k.as_str(), "index" | "id" | "type" | "function") || v.is_null() {
                continue;
            }
            let slot_obj = &mut self.slots[slot].1;
            match (v, slot_obj.get(k.as_str())) {
                (Value::Object(new), Some(Value::Object(old))) => {
                    let mut merged = old.clone();
                    for (nk, nv) in new {
                        merged.insert(nk.clone(), nv.clone());
                    }
                    slot_obj[k.as_str()] = Value::Object(merged);
                }
                _ => slot_obj[k.as_str()] = v.clone(),
            }
        }
        Ok(())
    }

    fn finish(mut self, used: &HashSet<String>) -> Vec<Value> {
        self.slots.sort_by_key(|(key, _)| *key);
        let mut calls: Vec<Value> = self.slots.into_iter().map(|(_, call)| call).collect();
        fill_chat_call_ids(&mut calls, used);
        calls
    }
}

fn read_stream(
    reader: impl std::io::BufRead,
    stall_s: f64,
    ex: &mut dyn Exchange,
    used_ids: &HashSet<String>,
) -> Result<Value, SendError> {
    let mut watch = sse::StallWatch::new(stall_s);
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut model = Value::Null;
    let mut finish: Option<String> = None;
    let mut reasoning_details: Vec<Value> = Vec::new();
    let mut calls = ChatCallAssembler::default();
    let mut usage_raw = json!({});
    let mut done = false;
    let mut started_reasoning = false;
    let mut refused = false;
    sse::for_each(reader, Some(&mut watch), |_event, data| {
        if data.trim() == "[DONE]" {
            done = true;
            return Ok(true);
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Ok(false);
        };
        if truthy(&chunk["error"]) {
            let err = if chunk["error"].is_object() {
                chunk["error"].clone()
            } else {
                json!({"message": chunk["error"].as_str().map_or_else(|| pyjson::default(&chunk["error"]), str::to_string)})
            };
            let code = err["code"]
                .as_str()
                .or_else(|| err["type"].as_str())
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            return Err(SendError::stream_failure(
                code,
                pyjson::default(&json!({"error": err})),
            ));
        }
        if truthy(&chunk["model"]) {
            model = chunk["model"].clone();
        }
        if truthy(&chunk["usage"]) {
            usage_raw = chunk["usage"].clone();
        }
        for choice in chunk["choices"].as_array().cloned().unwrap_or_default() {
            let delta = &choice["delta"];
            refused = refused || truthy(&delta["refusal"]);
            if truthy(&delta["reasoning_details"]) {
                merge_stream_list(&mut reasoning_details, &delta["reasoning_details"]);
            }
            let piece = if truthy(&delta["reasoning_content"]) {
                &delta["reasoning_content"]
            } else {
                &delta["reasoning"]
            };
            if let Some(piece) = piece.as_str().filter(|p| !p.is_empty()) {
                if !started_reasoning {
                    started_reasoning = true;
                    ex.on_stream("response.reasoning_summary_part.added", &json!({}))?;
                }
                reasoning.push_str(piece);
                ex.on_stream(
                    "response.reasoning_summary_text.delta",
                    &json!({"delta": piece}),
                )?;
            }
            if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
                content.push_str(text);
                ex.on_stream("response.output_text.delta", &json!({"delta": text}))?;
            }
            for tc in delta["tool_calls"].as_array().cloned().unwrap_or_default() {
                calls.add(&tc)?;
            }
            if let Some(f) = choice["finish_reason"].as_str().filter(|f| !f.is_empty()) {
                finish = Some(f.to_string());
            }
        }
        Ok(false)
    })?;
    if !done && finish.is_none() {
        return Err(SendError::Interrupted(
            "the stream ended before its final chunk".into(),
        ));
    }
    if started_reasoning {
        ex.on_stream("response.reasoning_summary_part.done", &json!({}))?;
    }
    ex.on_stream("response.output_item.done", &json!({}))?;
    ex.on_stream("response.completed", &json!({}))?;
    let mut msg = json!({"role": "assistant", "content": if !content.is_empty() { json!(content) } else if calls.slots.is_empty() { Value::Null } else { json!("") }});
    let list = calls.finish(used_ids);
    if !list.is_empty() {
        msg["tool_calls"] = Value::Array(list);
    }
    if !reasoning.is_empty() {
        msg["reasoning_content"] = json!(reasoning);
    }
    if !reasoning_details.is_empty() {
        msg["reasoning_details"] = Value::Array(reasoning_details);
    }
    Ok(normalized(
        msg,
        &usage_raw,
        model,
        finish.as_deref(),
        refused,
    ))
}

fn post_once(
    req: &Request,
    url: &str,
    headers: &[(String, String)],
    ex: &mut dyn Exchange,
) -> Result<(Value, bool), SendError> {
    let body = body(req);
    ex.sending(&body, "messages", None);
    let resp = http::post(
        url,
        headers,
        pyjson::default(&body).as_bytes(),
        response_timeout(req.cfg),
    )?;
    let streamed = truthy(&body["stream"]);
    let mut assembled = false;
    let used_ids = used_call_ids(req.items);
    let out = read_reply(resp, streamed, |r| {
        assembled = true;
        read_stream(&mut r.body, stall_timeout(req.cfg), ex, &used_ids)
    })?;
    Ok((out, assembled))
}

pub fn send(req: Request, ex: &mut dyn Exchange) -> Result<Value, SendError> {
    let Some(api_base) = req.cfg.text("api_base").map(str::to_string) else {
        return Err(SendError::Status {
            status: 400,
            body: pyjson::default(
                &json!({"error": {"message": "openai-chat needs api_base, e.g. https://openrouter.ai/api/v1"}}),
            ),
            retry_after: None,
        });
    };
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(token) = req.token {
        headers.push(("Authorization".into(), format!("Bearer {token}")));
    }
    if domain_matches(&http::host_of(&api_base), "openrouter.ai") {
        headers.push((
            "x-session-id".into(),
            crate::home::dashed_uuid(req.session_id),
        ));
    }
    super::push_opencode_session_header(&mut headers, &api_base, req.opencode_session);
    let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));
    let (out, assembled) = match post_once(&req, &url, &headers, ex) {
        Err(SendError::Status {
            status: 400, body, ..
        }) if body.contains("stream_options")
            && !*req.no_stream_options
            && req.cfg.flag("stream", true) =>
        {
            *req.no_stream_options = true;
            post_once(&req, &url, &headers, ex)?
        }
        other => other?,
    };
    if assembled {
        return Ok(out);
    }
    // A service that ignored "stream" answers with one JSON response, which must be a finished one.
    let data = check_json_reply(out, |d| {
        let choice = &d["choices"][0];
        truthy(&d["choices"]) && choice["message"].is_object() && !choice["finish_reason"].is_null()
    })?;
    Ok(from_json(&data, &used_call_ids(req.items)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_only_user_message_is_a_string() {
        assert_eq!(
            user(&[
                json!({"type": "input_text", "text": "a"}),
                json!({"type": "input_text", "text": "b"})
            ]),
            json!({"role": "user", "content": "ab"})
        );
        let with_image = user(&[json!({"type": "input_image", "image_url": "data:x"})]);
        assert_eq!(with_image["content"][0]["image_url"]["url"], "data:x");
    }

    #[test]
    fn effort_uses_each_services_field_names() {
        assert_eq!(
            effort_fields(&json!("high"), "api.deepseek.com", "deepseek-v4-pro"),
            json!({"thinking": {"type": "enabled"}, "reasoning_effort": "high"})
        );
        assert_eq!(
            effort_fields(&json!("high"), "openrouter.ai", "x"),
            json!({"reasoning": {"effort": "high"}})
        );
        assert_eq!(
            effort_fields(&json!("off"), "api.moonshot.ai", "kimi-k2.6"),
            json!({"thinking": {"type": "disabled"}})
        );
        assert_eq!(
            effort_fields(&json!("high"), "localhost", "llama"),
            json!({})
        );
    }

    #[test]
    fn reasoning_goes_back_to_models_that_expect_it() {
        assert_eq!(
            sends_reasoning(&json!("auto"), "api.deepseek.com", "deepseek-v4-pro", &[]),
            (true, true)
        );
        assert_eq!(
            sends_reasoning(&json!("auto"), "localhost", "llama", &[]),
            (false, false)
        );
        assert!(
            interleaved_model("glm-4.6")
                && !interleaved_model("glm-4.1")
                && interleaved_model("qwen3-coder")
        );
    }

    #[test]
    fn mistral_ids_are_nine_alphanumerics() {
        let mut map = HashMap::new();
        let id = mistral_id(&json!("call_0_0"), &mut map);
        assert_eq!(id.len(), 9);
        assert!(id.chars().all(|c| c.is_alphanumeric()));
        assert_eq!(mistral_id(&json!("call_0_0"), &mut map), id);
    }

    #[test]
    fn missing_tool_messages_follow_their_assistant_message() {
        let mut items = vec![
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "a"}, {"id": "b"}]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "x"}),
        ];
        assert_eq!(pair_calls(&mut items, "lost"), 1);
        assert_eq!(
            items[1],
            json!({"role": "tool", "tool_call_id": "b", "content": "lost"})
        );
    }

    #[test]
    fn other_apis_parts_become_chat_parts_on_send() {
        let items = vec![
            json!({"role": "user", "content": [
                {"type": "input_text", "text": "look", "cache_control": {"type": "ephemeral"}},
                {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "high"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "BB"}},
                {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
            ]}),
            json!({"role": "user", "content": "plain"}),
        ];
        let normalized = normalize_parts(&items);
        let content = normalized[0]["content"].as_array().unwrap();
        assert_eq!(
            content[0],
            json!({"type": "text", "text": "look", "cache_control": {"type": "ephemeral"}})
        );
        assert_eq!(
            content[1],
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AA", "detail": "high"}})
        );
        assert_eq!(
            content[2],
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,BB"}})
        );
        assert_eq!(content[3], items[0]["content"][3]);
        assert_eq!(normalized[1], items[1]);
    }
}
