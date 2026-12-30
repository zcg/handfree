//! Failed model calls: which failures retrying can fix, and how one reads to the person.

use crate::providers::http::host_of;
use regex_lite::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// Error codes that retrying cannot fix (ChatGPT sign-in errors, quota exhaustion, bad requests).
pub const NON_RETRYABLE_CODES: [&str; 21] = [
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "insufficient_quota",
    "credit_balance_exhausted",
    "quota_exceeded",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "context_length_exceeded",
    "model_not_found",
    "content_policy_violation",
    "invalid_prompt",
    "reasoning_deadline_exceeded",
];
pub const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";

pub fn non_retryable(code: Option<&str>) -> bool {
    code.is_some_and(|c| NON_RETRYABLE_CODES.contains(&c))
}

/// The `error.code` (or `error.type`) of a service's error body.
pub fn error_code(body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let obj = data.as_object()?;
    match obj.get("error") {
        Some(Value::Object(err)) => {
            let pick = |k: &str| {
                err.get(k)
                    .filter(|v| crate::config::truthy(v))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            pick("code").or_else(|| pick("type"))
        }
        Some(Value::String(s)) => Some(s.clone()),
        _ => obj.get("code").and_then(Value::as_str).map(str::to_string),
    }
}

/// An API call that failed for good. Status 0: no answer at all (the connection, not the service).
#[derive(Clone, Debug)]
pub struct ModelError {
    pub status: u16,
    pub body: String,
    pub code: Option<String>,
    pub retried_s: f64,
}

impl ModelError {
    pub fn new(status: u16, body: impl Into<String>) -> ModelError {
        let body = body.into();
        ModelError {
            status,
            code: error_code(&body),
            body,
            retried_s: 0.0,
        }
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let body: String = self.body.chars().take(2000).collect();
        if self.status != 0 {
            write!(f, "HTTP {}: {body}", self.status)
        } else {
            write!(f, "{body}")
        }
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid pattern"))
}

/// Some gateways report image validation as an HTTP 200 stream with an unknown error code.
pub fn image_input_error(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?is)input_image image_url normalization error|\binvalid_image(?:_[a-z]+)?\b|\binvalid image\b|\bimage data\b.*\b(?:invalid|valid image|decode)\b")
        .is_match(body)
}

/// The APIs' answers to a tool call without a result (Messages, Responses, Chat Completions).
pub fn unpaired(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)`tool_use` ids were found without `tool_result` blocks|No tool output found for function call|must be followed by tool messages responding to each|number of function response parts|not the same number of function calls and responses")
        .is_match(body)
}

pub fn effort_rejected(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)\beffort\b|\breasoning_effort\b").is_match(body)
}

pub fn mentions_images(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)\b(?:image|vision|multimodal)\b").is_match(body)
}

/// Whether a failure says the edited history was rejected, so restoring the last accepted transcript is the fix.
/// A 422 only counts when it names an edited message's content and a schema error: a diagnostic about a tool
/// definition or a model setting is not about the history. A gateway can also reject a tool history inside a 200
/// stream.
pub fn rejects_transcript_edit(err: &ModelError) -> bool {
    if err.status == 400 {
        return true;
    }
    if err.status == 422 {
        let message = error_detail(&err.body);
        static CONTENT: OnceLock<Regex> = OnceLock::new();
        static KIND: OnceLock<Regex> = OnceLock::new();
        let content = re(
            &CONTENT,
            r"(?i)\b(?:messages|input)(?:\[\d+\]|\.\d+)(?:\.content)?",
        )
        .find(&message);
        let at_boundary = content.is_some_and(|m| {
            message[m.end()..]
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || c == ':')
        });
        return at_boundary
            && re(
                &KIND,
                r"(?i)\b(?:missing field|invalid type|unknown variant|unknown field)\b",
            )
            .is_match(&message);
    }
    if err.status != 200
        || !matches!(
            err.code.as_deref(),
            Some("validation_error" | "invalid_request_error")
        )
    {
        return false;
    }
    let message = error_detail(&err.body).to_lowercase();
    message.contains("no tool call found for function call output") || unpaired(&message)
}

pub fn mentions_reasoning(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)reasoning|encrypted|thinking|signature|thought").is_match(body)
}

pub fn context_full(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?is)context (length|window)|maximum context|prompt is too long|input token count.*exceeds").is_match(body)
}

/// A connection refused by an address on this machine: nothing listens there, and waiting will not start it.
pub fn local_address(api_base: &str) -> bool {
    let host = host_of(api_base);
    matches!(host.as_str(), "localhost" | "::1" | "0.0.0.0") || host.starts_with("127.")
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The message inside a service's error body: {"error": {"message"}} (OpenAI, Anthropic, most gateways), a list of
/// those (Google), {"message"} or {"detail"}; an HTML page by its title; anything else as it came, cut short.
pub fn error_detail(body: &str) -> String {
    let text = body.trim();
    let mut data: Option<Value> = serde_json::from_str(text).ok();
    if let Some(Value::Array(list)) = &data {
        data = list.first().cloned();
    }
    if let Some(Value::Object(obj)) = &data {
        let inner = obj
            .get("error")
            .cloned()
            .unwrap_or_else(|| Value::Object(obj.clone()));
        match &inner {
            Value::String(s) => return innermost(s),
            Value::Object(inner) => {
                for key in ["message", "detail", "error_description"] {
                    if let Some(s) = inner
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        return innermost(s);
                    }
                }
            }
            _ => {}
        }
        if let Some(s) = obj.get("detail").and_then(Value::as_str) {
            return innermost(s);
        }
    }
    static TITLE: OnceLock<Regex> = OnceLock::new();
    if let Some(m) = re(&TITLE, r"(?is)<title>(.*?)</title>").captures(text) {
        return m[1].trim().chars().take(200).collect();
    }
    static TAG: OnceLock<Regex> = OnceLock::new();
    let stripped = collapse_ws(&re(&TAG, r"<[^>]+>").replace_all(text, " "));
    if stripped.is_empty() {
        "no details".into()
    } else {
        stripped.chars().take(400).collect()
    }
}

/// A gateway puts the service's whole error body inside its own message; the service's message says what is wrong.
fn innermost(message: &str) -> String {
    if let Some(start) = message.find('{') {
        let mut stream = serde_json::Deserializer::from_str(&message[start..]).into_iter::<Value>();
        if let Some(Ok(inner @ (Value::Object(_) | Value::Array(_)))) = stream.next() {
            let deeper = error_detail(&crate::pyjson::default(&inner));
            if deeper != "no details" && !deeper.starts_with('{') {
                return deeper;
            }
        }
    }
    collapse_ws(message).chars().take(400).collect()
}

/// Who answered, what it means, the service's own message, and what to do.
pub fn failure_text(
    err: &ModelError,
    api_base: &str,
    model: &str,
    chatgpt: bool,
    api_key_env: &str,
    login_hint: &str,
) -> String {
    let host = host_of(api_base);
    let host = if host.is_empty() {
        "the service".to_string()
    } else {
        host
    };
    let mut detail = if err.status != 0 {
        error_detail(&err.body)
    } else {
        err.body.clone()
    };
    static LINK: OnceLock<Regex> = OnceLock::new();
    if !(detail.ends_with(['.', '!', '?']) || re(&LINK, r"https?://\S+$").is_match(&detail)) {
        detail.push('.');
    }
    let retried = if err.retried_s != 0.0 {
        format!(", still after retrying for {:.0}s", err.retried_s)
    } else {
        String::new()
    };
    let status = err.status;
    match status {
        0 => format!("No answer from {host}{retried}: {detail}"),
        401 => {
            if !chatgpt && api_key_env.is_empty() {
                // Nothing was sent to refuse: the provider's own key stays with the provider's own address.
                return format!(
                    "{host} asked for an API key and none was sent (HTTP 401): {detail} Name the variable that holds the key for this address with --api-key-env (or \"api_key_env\" in config.json)."
                );
            }
            let fix = if chatgpt {
                format!("Run {login_hint} to sign in again.")
            } else {
                format!("Check the key in ${api_key_env}, or save a new one with {login_hint}.")
            };
            let what = if chatgpt {
                "ChatGPT sign-in"
            } else {
                "API key"
            };
            format!("{host} did not accept the {what} (HTTP 401): {detail} {fix}")
        }
        _ if status == 402
            || matches!(
                err.code.as_deref(),
                Some("insufficient_quota" | "credit_balance_exhausted")
            ) =>
        {
            format!("{host} says the account has no credit or quota left (HTTP {status}): {detail}")
        }
        403 => format!("{host} refused the request (HTTP 403): {detail}"),
        404 => format!(
            "{host} does not know the model {model} or the address (HTTP 404): {detail} Pick another model with /model, or check api_base."
        ),
        413 => format!(
            "The request is too large for {host} (HTTP 413): {detail} Earlier images count toward the size limit. Try fewer or smaller attachments, or start a new conversation."
        ),
        429 => {
            format!("{host} is limiting requests from this account (HTTP 429){retried}: {detail}")
        }
        s if s >= 500 => format!("{host} is failing (HTTP {status}){retried}: {detail}"),
        200 => format!("{host} sent a reply that could not be read{retried}: {detail}"),
        _ => format!("{host} answered HTTP {status}: {detail}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_digs_out_the_services_message() {
        assert_eq!(
            error_detail(r#"{"error": {"message": "bad key"}}"#),
            "bad key"
        );
        assert_eq!(error_detail(r#"[{"error": {"message": "g"}}]"#), "g");
        assert_eq!(
            error_detail("<html><title> Bad Gateway </title></html>"),
            "Bad Gateway"
        );
        assert_eq!(error_detail(""), "no details");
        let wrapped = r#"{"error": {"message": "litellm.APIError: {\"error\": {\"message\": \"You have exceeded your monthly quota\"}} model group failed"}}"#;
        assert_eq!(
            error_detail(wrapped),
            "You have exceeded your monthly quota"
        );
    }

    #[test]
    fn codes_come_from_code_or_type() {
        assert_eq!(
            error_code(r#"{"error": {"type": "rate_limit_error"}}"#).as_deref(),
            Some("rate_limit_error")
        );
        assert_eq!(error_code(r#"{"error": "x"}"#).as_deref(), Some("x"));
        assert_eq!(error_code("nope"), None);
    }

    #[test]
    fn failure_text_says_what_to_do() {
        let err = ModelError::new(401, r#"{"error": {"message": "Incorrect API key"}}"#);
        let text = failure_text(
            &err,
            "https://api.openai.com/v1",
            "m",
            false,
            "OPENAI_API_KEY",
            "`freehand login`",
        );
        assert_eq!(
            text,
            "api.openai.com did not accept the API key (HTTP 401): Incorrect API key. Check the key in $OPENAI_API_KEY, or save a new one with `freehand login`."
        );
    }

    #[test]
    fn recognizers() {
        assert!(unpaired("No tool output found for function call call_1."));
        assert!(image_input_error("invalid_image_format"));
        assert!(context_full("prompt is too long: 300000 tokens"));
        assert!(local_address("http://127.0.0.1:9/v1"));
        assert!(!local_address("https://api.openai.com/v1"));
    }

    #[test]
    fn an_empty_key_variable_says_how_to_name_one() {
        let err = ModelError::new(401, r#"{"error": {"message": "Missing bearer"}}"#);
        let text = failure_text(
            &err,
            "https://proxy.example/v1",
            "m",
            false,
            "",
            "`handfree login`",
        );
        assert_eq!(
            text,
            "proxy.example asked for an API key and none was sent (HTTP 401): Missing bearer. Name the variable that holds the key for this address with --api-key-env (or \"api_key_env\" in config.json)."
        );
    }

    #[test]
    fn a_422_counts_as_a_rejected_edit_only_for_content_schema_errors() {
        let content = ModelError::new(
            422,
            r#"{"error": {"message": "messages[3].content: invalid type: null, expected a string"}}"#,
        );
        assert!(rejects_transcript_edit(&content));
        let nested = ModelError::new(
            422,
            r#"{"error": {"message": "input[5].content: missing field `type`"}}"#,
        );
        assert!(rejects_transcript_edit(&nested));
        let tool = ModelError::new(
            422,
            r#"{"error": {"message": "tools[0].function: unknown field `strict`"}}"#,
        );
        assert!(!rejects_transcript_edit(&tool));
        let setting = ModelError::new(
            422,
            r#"{"error": {"message": "reasoning_effort: unknown variant"}}"#,
        );
        assert!(!rejects_transcript_edit(&setting));
        assert!(rejects_transcript_edit(&ModelError::new(400, "bad")));
        let streamed = ModelError::new(
            200,
            r#"{"error": {"code": "invalid_request_error", "message": "No tool call found for function call output with id call_1"}}"#,
        );
        assert!(rejects_transcript_edit(&streamed));
    }
}
