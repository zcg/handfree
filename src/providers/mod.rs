//! Model providers: how the transcript is sent to an API and how the reply is added back to it. Each keeps the
//! transcript in its own API's native format, so what the model edits in transcript.json is what is sent.
//!
//! A normalized response is a JSON object with "output" (provider-native), "usage" in the Responses shape
//! (input_tokens incl. cached, input_tokens_details.cached_tokens / cache_write_tokens, output_tokens), "status"
//! ("completed" or "incomplete"), "incomplete_details" and "model".

pub mod anthropic;
pub mod chat;
pub mod convert;
pub mod http;
pub mod responses;
pub mod sse;
pub mod ws;

use crate::config::Config;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;

pub const IMAGE_REMOVED: &str =
    "[harness] an attached image was removed because the API rejected it as invalid image data]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Responses,
    Anthropic,
    Chat,
}

pub const NAMES: [&str; 3] = ["openai-responses", "anthropic", "openai-chat"];

impl ProviderKind {
    pub fn parse(name: Option<&str>) -> Result<ProviderKind, String> {
        match name.unwrap_or("") {
            "" | "openai-responses" => Ok(ProviderKind::Responses),
            "anthropic" => Ok(ProviderKind::Anthropic),
            "openai-chat" => Ok(ProviderKind::Chat),
            other => Err(format!(
                "unknown provider '{other}'; choose one of {}",
                NAMES.join(", ")
            )),
        }
    }

    pub fn of(cfg: &Config) -> Result<ProviderKind, String> {
        match cfg.get("provider") {
            Value::Null => Ok(ProviderKind::Responses),
            Value::String(s) => ProviderKind::parse(Some(s)),
            other => ProviderKind::parse(Some(&crate::pyjson::default(other))),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ProviderKind::Responses => "openai-responses",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::Chat => "openai-chat",
        }
    }

    /// Its own address; Chat Completions has none (set api_base for the service you use).
    pub fn api_base(self) -> &'static str {
        match self {
            ProviderKind::Responses => "https://api.openai.com/v1",
            ProviderKind::Anthropic => "https://api.anthropic.com",
            ProviderKind::Chat => "",
        }
    }

    pub fn api_key_env(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "ANTHROPIC_API_KEY",
            _ => "OPENAI_API_KEY",
        }
    }

    /// What an image is called in this API's transcript format (fills {image_part} in the prompt).
    pub fn image_part(self) -> &'static str {
        match self {
            ProviderKind::Responses => "an input_image part",
            ProviderKind::Anthropic => "an image block",
            ProviderKind::Chat => "an image_url part",
        }
    }

    /// A user message from Responses-style parts (input_text / input_image).
    pub fn user(self, parts: Vec<Value>) -> Value {
        match self {
            ProviderKind::Responses => json!({"type": "message", "role": "user", "content": parts}),
            ProviderKind::Anthropic => anthropic::user(&parts),
            ProviderKind::Chat => chat::user(&parts),
        }
    }

    pub fn user_text(self, text: &str) -> Value {
        self.user(vec![json!({"type": "input_text", "text": text})])
    }

    pub fn note(self, text: &str) -> Value {
        match self {
            ProviderKind::Responses => {
                json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]})
            }
            ProviderKind::Anthropic => {
                json!({"role": "user", "content": [{"type": "text", "text": text}]})
            }
            ProviderKind::Chat => json!({"role": "user", "content": text}),
        }
    }

    /// A harness note appended where the API takes one.
    pub fn add_note(self, items: &mut Vec<Value>, model: &str, text: &str) {
        match self {
            ProviderKind::Anthropic => anthropic::add_note(items, model, text),
            _ => items.push(self.note(text)),
        }
    }

    pub fn tool_result(self, call_id: &Value, output: &str) -> Value {
        match self {
            ProviderKind::Responses => {
                json!({"type": "function_call_output", "call_id": call_id, "output": output})
            }
            ProviderKind::Anthropic => {
                json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": output}]})
            }
            ProviderKind::Chat => {
                json!({"role": "tool", "tool_call_id": call_id, "content": output})
            }
        }
    }

    pub fn digest(self, resp: &Value, keep_reasoning: bool) -> Digest {
        match self {
            ProviderKind::Responses => responses::digest(resp, keep_reasoning),
            ProviderKind::Anthropic => anthropic::digest(resp, keep_reasoning),
            ProviderKind::Chat => chat::digest(resp, keep_reasoning),
        }
    }

    /// Call IDs that have no result yet.
    pub fn prune_transformations(
        self,
        items: &mut Vec<Value>,
        entries: &[Value],
        keep_ids: Option<&HashSet<String>>,
    ) -> usize {
        match self {
            ProviderKind::Responses => responses::prune_transformations(items, entries, keep_ids),
            // Anthropic's digest handles its thinking blocks; the chat provider has no such removal notices.
            _ => 0,
        }
    }

    pub fn open_calls(self, items: &[Value]) -> Vec<Value> {
        match self {
            ProviderKind::Responses => responses::open_calls(items),
            ProviderKind::Anthropic => anthropic::open_calls(items),
            ProviderKind::Chat => chat::open_calls(items),
        }
    }

    /// Gives every call without a result an error result, in place; returns how many were added.
    pub fn pair_calls(self, items: &mut Vec<Value>, text: &str) -> usize {
        match self {
            ProviderKind::Responses => responses::pair_calls(items, text),
            ProviderKind::Anthropic => anthropic::pair_calls(items, text),
            ProviderKind::Chat => chat::pair_calls(items, text),
        }
    }

    pub fn strip_images(self, items: &mut [Value]) -> usize {
        match self {
            ProviderKind::Responses => strip_parts(items, "input_image", "input_text"),
            ProviderKind::Anthropic => anthropic::strip_images(items),
            ProviderKind::Chat => strip_parts(items, "image_url", "text"),
        }
    }

    pub fn strip_reasoning(self, items: &mut Vec<Value>) -> usize {
        match self {
            ProviderKind::Responses => {
                let before = items.len();
                items.retain(|it| it["type"] != "reasoning");
                before - items.len()
            }
            ProviderKind::Anthropic => anthropic::strip_reasoning(items),
            ProviderKind::Chat => chat::strip_reasoning(items),
        }
    }
}

/// Replaces every `image_type` part of a message's content list with a text stand-in.
fn strip_parts(items: &mut [Value], image_type: &str, text_type: &str) -> usize {
    let mut removed = 0;
    for it in items.iter_mut() {
        let Some(content) = it.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in content.iter_mut() {
            if part["type"] == image_type {
                removed += 1;
                *part = json!({"type": text_type, "text": IMAGE_REMOVED});
            }
        }
    }
    removed
}

/// A tool call from a response.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub call_id: Value,
    pub name: Value,
    pub arguments: String,
    /// Why it must not run (Anthropic: the response was cut off before the call was complete).
    pub invalid: Option<String>,
}

impl ToolCall {
    pub fn name(&self) -> String {
        match &self.name {
            Value::String(s) => s.clone(),
            Value::Null => "None".to_string(),
            other => crate::pyjson::default(other),
        }
    }
}

/// What a response adds to the transcript, the tool calls to run, and the reply text.
pub struct Digest {
    pub items: Vec<Value>,
    pub calls: Vec<ToolCall>,
    pub text: String,
}

/// Why a model call did not return a response. Mirrors the exceptions the Python runtime distinguishes.
#[derive(Debug)]
pub enum SendError {
    /// The API answered with an error status.
    Status {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    /// The stream (or a 200 body) reported a failure.
    StreamFailure {
        code: Option<String>,
        body: String,
        retry_after: Option<f64>,
    },
    /// The reply ended before it was complete.
    Interrupted(String),
    /// No answer: the connection, before a response started.
    Network(http::NetError),
    /// A 200 body that is not JSON.
    Unparseable(String),
    /// A failure retrying cannot fix (bad URL, certificate rejected).
    Fatal(String),
    /// The WebSocket mode could not be used (a firewall, a service that refused the upgrade): send over HTTP instead.
    WsFallback(String),
    Cancelled,
}

impl SendError {
    pub fn stream_failure(code: Option<String>, body: String) -> SendError {
        let retry_after = serde_json::from_str::<Value>(&body).ok().and_then(|data| {
            let err = if crate::config::truthy(&data["error"]) {
                data["error"].clone()
            } else {
                data
            };
            err["retry_after_ms"]
                .as_f64()
                .map(|ms| (ms / 1000.0).max(0.0))
        });
        SendError::StreamFailure {
            code,
            body,
            retry_after,
        }
    }
}

/// OpenCode's per-conversation header (`x-opencode-session`): OpenCode Go requires a stable ID on
/// every inference request, and Console uses it for prompt caching.
pub const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

const OPENCODE_BASE62: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Whether `api_base` points at OpenCode's inference gateway (`opencode.ai` or a subdomain).
pub fn is_opencode_endpoint(api_base: &str) -> bool {
    let host = http::host_of(api_base);
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

/// A stable OpenCode session ID for a handfree session, in the shape OpenCode itself emits:
/// `ses_` + 12 lowercase hex chars of the inverted 48-bit time/counter + 14 base62 chars.
/// Derived from the handfree session's ID and creation time, so every request and every
/// process for the same conversation sends the same ID.
pub fn opencode_session_id(session_id: &str, started: f64) -> String {
    let ms = (started.max(0.0) * 1000.0) as u64;
    let current = (ms << 12).wrapping_add(1) & 0xffff_ffff_ffff;
    let time = format!("{:012x}", !current & 0xffff_ffff_ffff);
    let digest = Sha256::digest(format!("opencode-session:{session_id}").as_bytes());
    let mut random = String::with_capacity(14);
    for byte in digest.iter().take(14) {
        random.push(OPENCODE_BASE62[(*byte % 62) as usize] as char);
    }
    format!("ses_{time}{random}")
}

/// Adds `x-opencode-session` when the request goes to OpenCode; other services never see it.
pub fn push_opencode_session_header(
    headers: &mut Vec<(String, String)>,
    api_base: &str,
    opencode_session: &str,
) {
    if is_opencode_endpoint(api_base) && !opencode_session.is_empty() {
        headers.push((
            OPENCODE_SESSION_HEADER.to_string(),
            opencode_session.to_string(),
        ));
    }
}

/// What a provider needs from the session to send one request, and where it reports back.
pub struct Request<'a> {
    pub cfg: &'a Config,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub tools: &'a Value,
    pub session_id: &'a str,
    /// Stable OpenCode session ID (`opencode_session_id`): sent to OpenCode endpoints as
    /// `x-opencode-session`.
    pub opencode_session: &'a str,
    /// Message counts of the last requests (Claude prompt-cache breakpoints).
    pub request_ends: &'a mut Vec<usize>,
    /// The service rejected `stream_options` (Chat Completions): leave it out for the rest of the session.
    pub no_stream_options: &'a mut bool,
    pub token: Option<&'a str>,
    /// Signed in with ChatGPT rather than an API key.
    pub chatgpt: bool,
    /// Anthropic: keep the request's prompt cache warm while a command runs (`cache_keepalive_s`, and not turned off
    /// by a service that refused the zero-output refresh).
    pub keepalive: bool,
}

/// Where a running call leaves its steer function, so the interface can push a message into the response it is
/// already streaming. Empty except while a steerable WebSocket call runs.
pub type SteerSlot = std::sync::Arc<std::sync::Mutex<Option<ws::SteerFn>>>;

/// The agent's side of a request in flight.
/// A full input window cannot be fixed by continuing an answer as for max_tokens.
pub fn context_exhausted(resp: &Value) -> bool {
    let reason = resp["incomplete_details"]["reason"]
        .as_str()
        .unwrap_or_default();
    resp["status"] == "incomplete"
        && matches!(
            reason,
            "model_context_window_exceeded" | "context_window_exceeded" | "context_length_exceeded"
        )
}

pub trait Exchange {
    /// The request exactly as it is about to go out; `key` names its item list.
    fn sending(&mut self, body: &Value, key: &str, cache_points: Option<&[usize]>);
    /// A streamed event, in the Responses API's event names.
    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), SendError>;
    fn cancelled(&self) -> bool;
    /// Anthropic: the exact request whose prompt cache was filled (and how many tokens it holds), and when the
    /// request began. `None` clears it. A long command may refresh this request with zero output.
    fn remember_cache(
        &mut self,
        _wire: Option<Value>,
        _tokens: i64,
        _started: Option<std::time::Instant>,
    ) {
    }
}

pub fn send(kind: ProviderKind, req: Request, ex: &mut dyn Exchange) -> Result<Value, SendError> {
    match kind {
        ProviderKind::Responses => responses::send(req, ex),
        ProviderKind::Anthropic => anthropic::send(req, ex),
        ProviderKind::Chat => chat::send(req, ex),
    }
}

pub fn text_of(parts: &Value) -> String {
    match parts {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| matches!(p["type"].as_str(), Some("text" | "output_text")))
            .filter_map(|p| p["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// (media type, base64 data) from a data: URL.
pub fn data_url(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix("data:")?.split_once(";base64,")
}

/// The name a request carries for `model`. `accounts` maps a gateway prefix to one account behind it; LiteLLM
/// names that deployment `<prefix without its dash>/<model>@<account>`.
pub fn deployment(model: &str, accounts: &Value) -> String {
    if let Value::Object(accounts) = accounts {
        for (prefix, account) in accounts {
            let account = match account {
                Value::String(s) => s.clone(),
                v if crate::config::truthy(v) => crate::pyjson::default(v),
                _ => continue,
            };
            if !prefix.is_empty()
                && model.starts_with(prefix.as_str())
                && model.len() > prefix.len()
            {
                return format!(
                    "{}/{}@{account}",
                    prefix.trim_end_matches('-'),
                    &model[prefix.len()..]
                );
            }
        }
    }
    model.to_string()
}

/// Seconds without response data before a call is given up on (`stream_idle_timeout_ms`).
pub fn response_timeout(cfg: &Config) -> f64 {
    let ms = match cfg.get("stream_idle_timeout_ms") {
        Value::Null => 300000.0,
        v => crate::config::number(v).unwrap_or(300000.0),
    };
    (ms / 1000.0).max(0.001)
}

/// A model can be quiet for minutes while the service shows it is alive: Claude thinking with the thinking text
/// omitted sends nothing but pings until the block is signed, and a long tool argument is held back until it is
/// whole. So a connection with keep-alives gets several times the silent one's limit, enough for any reply, but
/// not forever.
pub const KEEPALIVE_GRACE: f64 = 4.0;

/// Seconds a stream may carry keep-alives without any part of the reply.
pub fn stall_timeout(cfg: &Config) -> f64 {
    response_timeout(cfg) * KEEPALIVE_GRACE
}

/// The variable that holds the API key of a session with this config. One the config names is used as named. The
/// provider's own (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) stands in only at the provider's own address: that key
/// is that service's, and an address set for another service must name the key it is to be sent.
pub fn key_env(cfg: &Config, kind: ProviderKind) -> Option<String> {
    key_env_map(&cfg.0, kind)
}

/// `key_env` for a config kept as the JSON object it is (a saved connection, settings, a request).
pub fn key_env_map(cfg: &Map<String, Value>, kind: ProviderKind) -> Option<String> {
    if let Some(named) = cfg.get("api_key_env").filter(|v| crate::config::truthy(v)) {
        return Some(match named {
            Value::String(s) => s.clone(),
            other => crate::pyjson::default(other),
        });
    }
    let own = kind.api_base().trim_end_matches('/');
    let base = match cfg.get("api_base") {
        Some(v) if crate::config::truthy(v) => match v {
            Value::String(s) => s.clone(),
            other => crate::pyjson::default(other),
        },
        _ => own.to_string(),
    };
    if !own.is_empty() && base.trim_end_matches('/') == own {
        Some(kind.api_key_env().to_string())
    } else {
        None
    }
}

/// A non-streamed reply that came with HTTP 200: an error body is a stream failure, anything not `complete` an
/// interrupted reply, so the call is retried rather than a partial reply kept in the transcript.
pub fn check_json_reply(
    data: Value,
    complete: impl Fn(&Value) -> bool,
) -> Result<Value, SendError> {
    if !data.is_object() {
        let kind = match data {
            Value::Array(_) => "list",
            Value::String(_) => "str",
            Value::Number(ref n) if n.is_f64() => "float",
            Value::Number(_) => "int",
            Value::Bool(_) => "bool",
            _ => "NoneType",
        };
        return Err(SendError::Interrupted(format!(
            "the API returned {kind} instead of a response object"
        )));
    }
    if crate::config::truthy(&data["error"]) {
        let err = if data["error"].is_object() {
            data["error"].clone()
        } else {
            json!({"message": text_or_json(&data["error"])})
        };
        let code = err["code"]
            .as_str()
            .or_else(|| err["type"].as_str())
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        return Err(SendError::stream_failure(
            code,
            crate::pyjson::default(&json!({"error": err})),
        ));
    }
    if !complete(&data) {
        let shown: String = crate::pyjson::default(&data).chars().take(500).collect();
        return Err(SendError::Interrupted(format!(
            "the API returned an unfinished response: {shown}"
        )));
    }
    Ok(data)
}

fn text_or_json(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => crate::pyjson::default(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_names_the_account_behind_a_prefix() {
        let accounts = json!({"gw-": "team-a"});
        assert_eq!(
            deployment("gw-gpt-6-astra", &accounts),
            "gw/gpt-6-astra@team-a"
        );
        assert_eq!(deployment("gpt-6-astra", &accounts), "gpt-6-astra");
        assert_eq!(deployment("gw-", &accounts), "gw-");
    }

    #[test]
    fn stripping_images_leaves_a_marker() {
        let mut items =
            vec![json!({"role": "user", "content": [{"type": "input_image", "image_url": "x"}]})];
        assert_eq!(ProviderKind::Responses.strip_images(&mut items), 1);
        assert_eq!(items[0]["content"][0]["text"], IMAGE_REMOVED);
    }

    #[test]
    fn opencode_session_ids_have_opencodes_shape_and_are_stable() {
        let session = "0123456789abcdef0123456789abcdef";
        let started = 1_798_000_000.25;
        let id = opencode_session_id(session, started);
        assert_eq!(id, opencode_session_id(session, started));
        assert_ne!(id, opencode_session_id("different", started));
        assert_ne!(id, opencode_session_id(session, started + 1.0));
        assert_eq!(id.len(), 30);
        assert!(id.starts_with("ses_"));
        let body = &id[4..];
        assert!(
            body[..12]
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        );
        assert!(body[12..].chars().all(|c| c.is_ascii_alphanumeric()));
        let ms = (started * 1000.0) as u64;
        let current = ((ms << 12) | 1) & 0xffff_ffff_ffff;
        assert_eq!(&body[..12], format!("{:012x}", !current & 0xffff_ffff_ffff));
    }

    #[test]
    fn opencode_session_header_goes_only_to_opencode() {
        for base in [
            "https://opencode.ai/inference/go/openai/v1",
            "https://opencode.ai/zen/go/v1",
            "https://api.opencode.ai/v1",
        ] {
            assert!(is_opencode_endpoint(base), "{base}");
            let mut headers = Vec::new();
            push_opencode_session_header(&mut headers, base, "ses_test");
            assert_eq!(
                headers,
                vec![("x-opencode-session".to_string(), "ses_test".to_string())]
            );
        }
        for base in [
            "https://notopencode.ai/v1",
            "https://api.openai.com/v1",
            "http://127.0.0.1:11434/v1",
        ] {
            assert!(!is_opencode_endpoint(base), "{base}");
            let mut headers = Vec::new();
            push_opencode_session_header(&mut headers, base, "ses_test");
            assert!(headers.is_empty());
        }
    }

    #[test]
    fn json_reply_with_error_is_a_stream_failure() {
        let err = check_json_reply(
            json!({"error": {"code": "x", "retry_after_ms": 1500}}),
            |_| true,
        )
        .unwrap_err();
        match err {
            SendError::StreamFailure {
                code, retry_after, ..
            } => {
                assert_eq!(code.as_deref(), Some("x"));
                assert_eq!(retry_after, Some(1.5));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_providers_own_key_stays_at_its_own_address() {
        use crate::config::Config;
        let own = Config::defaults();
        assert_eq!(
            key_env(&own, ProviderKind::Responses).as_deref(),
            Some("OPENAI_API_KEY")
        );
        let mut anthropic = Config::defaults();
        anthropic.set("provider", json!("anthropic"));
        anthropic.set("api_base", json!("https://api.anthropic.com"));
        anthropic.set("api_key_env", Value::Null);
        assert_eq!(
            key_env(&anthropic, ProviderKind::Anthropic).as_deref(),
            Some("ANTHROPIC_API_KEY")
        );
        let mut gateway = Config::defaults();
        gateway.set("api_base", json!("https://proxy.example/v1"));
        gateway.set("api_key_env", Value::Null);
        assert_eq!(key_env(&gateway, ProviderKind::Responses), None);
        gateway.set("api_key_env", json!("PROXY_KEY"));
        assert_eq!(
            key_env(&gateway, ProviderKind::Responses).as_deref(),
            Some("PROXY_KEY")
        );
        let mut chat = Config::defaults();
        chat.set("provider", json!("openai-chat"));
        chat.set("api_base", json!("http://127.0.0.1:11434/v1"));
        chat.set("api_key_env", Value::Null);
        assert_eq!(key_env(&chat, ProviderKind::Chat), None);
    }
}
