//! Kiro HTTP/stream/event error classifier matching `src/adapters/kiro-errors.ts`
//! and `src/adapters/kiro/stream.ts`.

use std::collections::BTreeMap;

use crate::json_doc::{JsonDoc, JsonObject, JsonValue};
use crate::vendor_streams::kiro_retry::{KiroRefusalKind, classify_kiro_refusal};
use crate::vendor_streams::redact::sanitize_upstream_error_text;

const DETAIL_KEYS: [&str; 8] = [
    "__type",
    "code",
    "error",
    "name",
    "reason",
    "message",
    "Message",
    "errorMessage",
];

/// Normalized Kiro HTTP or stream error verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroErrorClassification {
    pub message: String,
    pub status: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub retryable: bool,
    pub note_transient_throttle: bool,
}

pub fn classify_kiro_http_error(
    status: u16,
    headers: &BTreeMap<String, String>,
    payload_text: &str,
) -> KiroErrorClassification {
    classify_kiro_failure(headers, payload_text, Some(status), false)
}

/// Classify an HTTP 200 mid-stream Smithy exception/error frame.
/// Enforces zero retry after any emitted output (`emitted_output == true => retryable = false`).
pub fn classify_kiro_stream_error(
    headers: &BTreeMap<String, String>,
    payload_text: &str,
    emitted_output: bool,
) -> KiroErrorClassification {
    classify_kiro_failure(headers, payload_text, None, emitted_output)
}

/// Classify an HTTP 200 mid-stream Kiro `error` or `invalidStateEvent` payload.
pub fn classify_kiro_event_error(
    reason: Option<&str>,
    message: Option<&str>,
    emitted_output: bool,
) -> KiroErrorClassification {
    let safe_reason = reason
        .map(sanitize_upstream_error_text)
        .map(|s| truncate_chars(s.trim(), 160))
        .unwrap_or_default();
    let safe_message = message
        .map(sanitize_upstream_error_text)
        .map(|s| truncate_chars(s.trim(), 500))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Kiro request failed".to_owned());
    let mut obj = JsonObject::new();
    obj.set("reason", JsonValue::from(safe_reason));
    obj.set("message", JsonValue::from(safe_message));
    let payload = JsonValue::Object(obj).to_json_string();
    classify_kiro_failure(&BTreeMap::new(), &payload, None, emitted_output)
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .or_else(|| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v)
        })
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn payload_details(payload_text: &str) -> Vec<String> {
    let trimmed = payload_text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return vec![trimmed.to_owned()];
    }
    let Ok(doc) = JsonDoc::parse_str(trimmed) else {
        return Vec::new();
    };
    match doc.root() {
        JsonValue::Object(obj) => DETAIL_KEYS
            .iter()
            .filter_map(|&k| obj.get(k).and_then(JsonValue::as_str))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect(),
        JsonValue::String(s) => s
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| vec![v.to_owned()])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn classify_kiro_prefix(status: Option<u16>, text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    let rate_quota = [
        "rpm",
        "tpm",
        "requests per min",
        "request per min",
        "requests per second",
        "request per second",
    ]
    .iter()
    .any(|m| lower.contains(m));
    let quota_exhausted = [
        "insufficient_quota",
        "quota exhausted",
        "account quota exceeded",
        "monthly quota exceeded",
        "daily quota exceeded",
        "exceeded your current quota",
    ]
    .iter()
    .any(|m| lower.contains(m));
    if quota_exhausted && !rate_quota {
        return "Kiro quota exhausted";
    }
    if status == Some(429)
        || [
            "throttlingexception",
            "too many requests",
            "rate limited",
            "rate limit",
        ]
        .iter()
        .any(|m| lower.contains(m))
    {
        return "Kiro rate limit exceeded";
    }
    if matches!(status, Some(401 | 403))
        || [
            "accessdenied",
            "access denied",
            "unauthorized",
            "unrecognizedclient",
            "expiredtoken",
            "expired token",
            "invalid token",
            "authentication",
        ]
        .iter()
        .any(|m| lower.contains(m))
    {
        return "Kiro authentication failed";
    }
    if status == Some(503)
        || ["overloaded", "server is busy", "temporarily unavailable"]
            .iter()
            .any(|m| lower.contains(m))
    {
        return "Kiro server overloaded";
    }
    if status == Some(400)
        || [
            "validationexception",
            "invalid request",
            "profile arn",
            "model unavailable",
            "model not found",
            "unsupported model",
            "region",
            "schema",
            "malformed",
        ]
        .iter()
        .any(|m| lower.contains(m))
    {
        return "Kiro invalid request";
    }
    "Kiro upstream error"
}

fn classify_kiro_failure(
    headers: &BTreeMap<String, String>,
    payload_text: &str,
    status: Option<u16>,
    emitted_output: bool,
) -> KiroErrorClassification {
    let header_type =
        header_value(headers, ":exception-type").or_else(|| header_value(headers, ":error-type"));
    let details = payload_details(payload_text);
    let mut parts = Vec::new();
    if let Some(ht) = header_type {
        parts.push(ht.to_owned());
    }
    parts.extend(details.iter().cloned());
    let detail = if !parts.is_empty() {
        truncate_chars(&sanitize_upstream_error_text(&parts.join(": ")), 500)
    } else {
        status.map(|st| format!("HTTP {st}")).unwrap_or_default()
    };
    let prefix_input = match header_type {
        Some(ht) if !detail.is_empty() => format!("{detail} {ht}"),
        Some(ht) => ht.to_owned(),
        None => detail.clone(),
    };
    let prefix = classify_kiro_prefix(status, &prefix_input);
    let message = if detail.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}: {detail}")
    };

    let mut evidence_parts = Vec::new();
    if let Some(ht) = header_type {
        evidence_parts.push(ht.to_owned());
    }
    evidence_parts.extend(details);
    evidence_parts.push(message.clone());
    let evidence = evidence_parts.join(" ").to_ascii_lowercase();

    let (resolved_msg, resolved_status, error_type, code, base_retryable) =
        classify_evidence(status, payload_text, &evidence, message);

    let retryable = if emitted_output {
        false
    } else {
        base_retryable
    };
    let note_transient_throttle = resolved_status == 429 && base_retryable;
    KiroErrorClassification {
        message: resolved_msg,
        status: resolved_status,
        error_type,
        code,
        retryable,
        note_transient_throttle,
    }
}

fn classify_evidence(
    status: Option<u16>,
    payload_text: &str,
    evidence: &str,
    message: String,
) -> (String, u16, &'static str, &'static str, bool) {
    if evidence.contains("content_length_exceeds_threshold")
        || evidence.contains("content length exceeds")
    {
        return (
            "Kiro rejected the request because the conversation exceeds the model's context window. Compact or reduce the history, or start a new session.".to_owned(),
            400,
            "invalid_request_error",
            "context_length_exceeded",
            false,
        );
    }
    if evidence.contains("profilearn") && evidence.contains("required") {
        return (
            "kiro_profile_required: Kiro requires a CodeWhisperer profileArn for this account and model. Re-login or re-import the matching Kiro account (ocx account login kiro --reauth) so the profile is captured, then retry.".to_owned(),
            400,
            "invalid_request_error",
            "kiro_profile_required",
            false,
        );
    }
    if evidence.contains("insufficient_quota")
        || evidence.contains("quota exhausted")
        || evidence.contains("quota exceeded")
        || (status != Some(400)
            && matches!(
                classify_kiro_refusal(status.unwrap_or(429), payload_text),
                KiroRefusalKind::MonthlyQuota
            ))
    {
        return (
            message,
            429,
            "insufficient_quota",
            "insufficient_quota",
            false,
        );
    }
    if status == Some(429)
        || evidence.contains("throttlingexception")
        || evidence.contains("too many requests")
        || evidence.contains("rate limit")
    {
        return (
            message,
            429,
            "rate_limit_error",
            "rate_limit_exceeded",
            true,
        );
    }
    if matches!(status, Some(401 | 403))
        || [
            "accessdenied",
            "unauthorized",
            "unrecognizedclient",
            "expiredtoken",
            "expired token",
            "invalid token",
            "authentication",
        ]
        .iter()
        .any(|m| evidence.contains(m))
    {
        let st = if status == Some(403) { 403 } else { 401 };
        let et = if st == 403 {
            "permission_error"
        } else {
            "authentication_error"
        };
        let cd = if st == 403 {
            "permission_denied"
        } else {
            "invalid_api_key"
        };
        return (message, st, et, cd, false);
    }
    if status == Some(400)
        || [
            "validationexception",
            "invalid request",
            "model unavailable",
            "model not found",
            "unsupported model",
            "profile arn",
            "malformed",
        ]
        .iter()
        .any(|m| evidence.contains(m))
    {
        return (
            message,
            400,
            "invalid_request_error",
            "invalid_request_error",
            false,
        );
    }
    if status == Some(503)
        || ["overloaded", "server is busy", "temporarily unavailable"]
            .iter()
            .any(|m| evidence.contains(m))
    {
        return (message, 503, "server_error", "server_is_overloaded", true);
    }
    let st = status.filter(|&s| s >= 500).unwrap_or(502);
    (message, st, "server_error", "upstream_server_error", true)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}
