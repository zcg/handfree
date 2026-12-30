//! A session's config.json: the runtime's defaults with the file's keys over them. Kept as the JSON object it is,
//! because FreeHand and its interfaces put keys in it the runtime never reads, and they must survive a rewrite.

use crate::compaction;
use serde_json::{Map, Value, json};

pub fn default_config() -> Map<String, Value> {
    let value = json!({
        "model": "gpt-6-astra",
        "api_base": "https://api.openai.com/v1",
        "provider": "openai-responses",
        "api_key_env": "OPENAI_API_KEY",
        "auth": "auto",
        "stream": true,
        "prompt_cache_key": true,
        "reasoning_effort": "high",
        "reasoning_summary": null,
        "progress_updates": false,
        "request_user_input": true,
        "max_output_tokens": null,
        "parallel_tool_calls": true,
        "keep_reasoning_items": true,
        "compaction": compaction::defaults(),
        "workdir": "/app",
        "bash_timeout_s": 120,
        "tool_concurrency": 1,
        "cache_keepalive_s": 240,
        "cache_keepalive_max": null,
        "tool_output_max_chars": 40000,
        "image_max_bytes": 4000000,
        "image_max_count": 8,
        "model_capabilities": null,
        "status_line": true,
        "max_turns": 1000,
        "max_cost_usd": null,
        "pricing_per_token": null,
        "context_window": null,
        "shell_environment_policy": null,
        "send_reasoning": "auto",
        "extra_skill_roots": null,
        "request_extra": null,
        "accounts": null,
        "retry_budget_s": null,
        "request_max_retries": 4,
        "stream_max_retries": 5,
        "unbounded_connection_retries": true,
        "stream_idle_timeout_ms": 300000,
        "_doc": {
            "model": "logical model name sent to the API (the proxy at api_base maps it to deployments)",
            "api_base": "OpenAI-compatible Responses API base URL including the version; POST {api_base}/responses",
            "provider": "openai-responses | anthropic | openai-chat: the API, and the native format of transcript.json",
            "api_key_env": "environment variable holding the API key; unset = no key (e.g. behind a proxy)",
            "auth": "auto | chatgpt | api_key | none: auto uses the ChatGPT sign-in (`handfree login`) when there is one, otherwise the API key from api_key_env, otherwise no Authorization header",
            "stream": "stream responses as server-sent events; always on with a ChatGPT sign-in, which requires it",
            "prompt_cache_key": "send the session ID as prompt_cache_key and as the session_id header, so the provider routes every turn of the session to the same prompt cache",
            "reasoning_effort": "low | medium | high: reasoning effort of every model call",
            "reasoning_summary": "auto | concise | detailed: ask for reasoning summaries to show the person; null = none",
            "progress_updates": "progress instructions and bounded silence reminders; interactive sessions default to true",
            "request_user_input": "interactive sessions may ask the person questions with request_user_input; false disables it",
            "max_output_tokens": "cap on output tokens per model call; null = no cap",
            "parallel_tool_calls": "whether the model may emit several tool calls in one turn (they run in order unless tool_concurrency is above 1)",
            "keep_reasoning_items": "keep encrypted reasoning items in the transcript (continuity of reasoning across turns)",
            "workdir": "cwd of bash and the base for relative paths",
            "bash_timeout_s": "default seconds before a bash command is killed (bash may pass timeout_s per call)",
            "tool_concurrency": "most bash calls from one model response that run at the same time; 1 (default) runs them one at a time; set 2-4 to run independent calls concurrently (capped at 16). Calls in one response are taken as independent: steps that need an earlier result belong in separate turns or one command",
            "cache_keepalive_s": "anthropic: while a command runs, refresh the prompt cache this many seconds after the last request began, so that a wait longer than the cache's five-minute lifetime does not make the next call write the whole context again; null or 0 = never",
            "cache_keepalive_max": "most refreshes during one command; null = as many as cost less than writing the context again at the model's prices",
            "tool_output_max_chars": "a tool result longer than this is truncated in the middle in the transcript; the full text is saved under log/outputs/",
            "image_max_bytes": "largest image file attached from the person's message (pasted, dropped or named)",
            "image_max_count": "most images one message may carry (default 8)",
            "model_capabilities": "optional override for the current model: images/video/audio yes|no|unknown, max_images, max_image_bytes; model_options[model] is per model",
            "status_line": "append a one-line status (turn, context size, tokens, cost, elapsed) after every turn",
            "max_turns": "the loop stops after this many turns",
            "max_cost_usd": "the loop stops when the accumulated cost exceeds this; null = unlimited",
            "pricing_per_token": "USD per token used for the cost shown to you: input, cached_input, output and optionally cache_write (default: the input rate); null = the built-in price of the model (a gateway prefix such as gw- is ignored), or no cost shown when the model is unknown",
            "context_window": "the model's context window in tokens, shown to you in the status line; null = not shown",
            "shell_environment_policy": "Subprocess env filter: inherit (all|core|none), ignore_default_excludes, exclude, include_only, set",
            "send_reasoning": "openai-chat: auto | true | false: send earlier reasoning back where the model expects it",
            "extra_skill_roots": "additional skill roots (strings, ~/ and relative paths allowed), lowest priority, after project and global roots",
            "request_extra": "openai-chat: extra request fields for the service, e.g. {\"reasoning\": {\"effort\": \"high\"}}",
            "retry_budget_s": "optional cap on accumulated retry waits per model call, excluding request time; null = use retry counts and keep waiting for a lost network",
            "request_max_retries": "HTTP request retries (0-100, default 4)",
            "stream_max_retries": "stream reconnection retries per transport (0-100, default 5)",
            "unbounded_connection_retries": "keep waiting for failed remote connections until cancelled",
            "stream_idle_timeout_ms": "milliseconds without response data before reconnecting (default 300000); a connection that sends only keep-alives gets four times as long",
            "accounts": "gateway prefix -> one account behind it, e.g. {\"gw-\": \"team-a\"}: gw-gpt-6-astra is requested as gw/gpt-6-astra@team-a (LiteLLM deployment names); null = the gateway picks"
        }
    });
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Python's truth value of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python's `int(x or 0)` over a count FreeHand wrote (a number, or a numeric string).
pub fn int_of(value: &Value) -> i64 {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        Value::Bool(b) => i64::from(*b),
        _ => 0,
    }
}

/// A number the way Python's `int(...)`/`float(...)` would take it from config.json (numbers and numeric strings).
pub fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct Config(pub Map<String, Value>);

static NULL: Value = Value::Null;

/// Whether a model slug names the GPT-6 family or later (`gpt-6`, `gpt-6.1`, `gpt-6-mini`, `gpt-10`): the models
/// whose Responses endpoint takes a `response.steer` frame.
fn is_gpt6_family(slug: &str) -> bool {
    let Some(rest) = slug.strip_prefix("gpt-") else {
        return false;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let Ok(major) = digits.parse::<u32>() else {
        return false;
    };
    let tail = &rest[digits.len()..];
    major >= 6 && (tail.is_empty() || tail.starts_with('.') || tail.starts_with('-'))
}

impl Config {
    pub fn defaults() -> Config {
        Config(default_config())
    }

    pub fn get(&self, key: &str) -> &Value {
        self.0.get(key).unwrap_or(&NULL)
    }

    pub fn set(&mut self, key: &str, value: Value) {
        self.0.insert(key.to_string(), value);
    }

    pub fn is_set(&self, key: &str) -> bool {
        truthy(self.get(key))
    }

    /// A string setting, `None` when it is missing, null or empty.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.get(key).as_str().filter(|s| !s.is_empty())
    }

    /// `str(cfg.get(key) or default)`.
    pub fn text_or(&self, key: &str, default: &str) -> String {
        let v = self.get(key);
        if !truthy(v) {
            return default.to_string();
        }
        match v {
            Value::String(s) => s.clone(),
            other => crate::pyjson::default(other),
        }
    }

    pub fn number(&self, key: &str) -> Option<f64> {
        let v = self.get(key);
        if truthy(v) { number(v) } else { None }
    }

    /// `bool(cfg.get(key, default))`: a missing key takes the default, a present null is false.
    /// Whether a model call can be steered while it streams: the Responses API's WebSocket mode, where a message typed
    /// while the model works goes into the running response instead of waiting for the next call.
    ///
    /// Only for an interface someone types into, and by default only where it exists: the GPT-6 family at OpenAI
    /// itself. `mid_turn_steering`: "auto", "on" or "off".
    pub fn steer_available(&self, typed_into: bool, ws_off: bool) -> bool {
        if !typed_into || ws_off {
            return false;
        }
        if crate::providers::ProviderKind::of(self) != Ok(crate::providers::ProviderKind::Responses)
        {
            return false;
        }
        let setting = self.get("mid_turn_steering");
        if setting == &Value::Bool(false) || setting.as_str() == Some("off") {
            return false;
        }
        if setting == &Value::Bool(true) || setting.as_str() == Some("on") {
            return true;
        }
        let base = self.text_or("api_base", "");
        let host = base
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let slug = self
            .model()
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        host == "api.openai.com" && is_gpt6_family(&slug)
    }

    pub fn flag(&self, key: &str, default: bool) -> bool {
        match self.0.get(key) {
            None => default,
            Some(v) => truthy(v),
        }
    }

    pub fn model(&self) -> String {
        match self.get("model") {
            Value::String(s) => s.clone(),
            Value::Null => "None".to_string(),
            other => crate::pyjson::default(other),
        }
    }

    pub fn update(&mut self, other: &Map<String, Value>) {
        for (k, v) in other {
            self.0.insert(k.clone(), v.clone());
        }
    }
}
