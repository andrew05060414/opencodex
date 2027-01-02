//! Pure SSE frame classification, replay-safety checks, and terminal error extraction
//! for [`super::preflight::ComboStreamPreflight`].

use serde_json::Value;

use super::required_tool::{RequiredToolContract, item_satisfies_contract};

pub(crate) const CONTROL_EVENTS: &[&str] = &[
    "response.created",
    "response.in_progress",
    "response.queued",
    "response.heartbeat",
    "codex.rate_limits",
    "codex.response.metadata",
];

pub(crate) const REASONING_EVENTS: &[&str] = &[
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
];

pub(crate) const MESSAGE_TEXT_EVENTS: &[&str] = &[
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.output_text.annotation.added",
];

const NON_REPLAYABLE_UPSTREAM_CODES: &[&str] = &[
    "upstream_no_response",
    "upstream_closed_before_response",
    "upstream_reset_replay_refused",
    "upstream_response_refused",
];

const RETRYABLE_ZERO_OUTPUT_INCOMPLETE_REASONS: &[&str] = &[
    "adapter_eof",
    "missing_terminal_event",
    "upstream_stall_timeout",
    "max_output_tokens",
];

pub(crate) fn is_minimal_keepalive(payload: &Value) -> bool {
    payload
        .as_object()
        .is_some_and(|o| o.len() == 1 && o.get("type").and_then(Value::as_str) == Some("keepalive"))
}

pub(crate) fn is_control_event(ty: &str) -> bool {
    CONTROL_EVENTS.contains(&ty)
}

pub(crate) fn is_reasoning_event(payload: &Value, ty: &str) -> bool {
    if REASONING_EVENTS.contains(&ty) {
        return true;
    }
    matches!(
        ty,
        "response.output_item.added" | "response.output_item.done"
    ) && payload
        .get("item")
        .and_then(|i| i.get("type"))
        .and_then(Value::as_str)
        == Some("reasoning")
}

pub(crate) fn is_text_or_commentary_event(payload: &Value, ty: &str) -> bool {
    if MESSAGE_TEXT_EVENTS.contains(&ty) {
        return true;
    }
    matches!(
        ty,
        "response.output_item.added" | "response.output_item.done"
    ) && payload
        .get("item")
        .and_then(|i| i.get("type"))
        .and_then(Value::as_str)
        == Some("message")
}

pub(crate) fn is_commentary_message_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("phase").and_then(Value::as_str) == Some("commentary")
}

pub(crate) fn has_refusal_in_output(output: &[Value]) -> bool {
    output.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("message")
            && item
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|p| p.get("type").and_then(Value::as_str) == Some("refusal"))
                })
    })
}

pub(crate) fn is_replay_unsafe(payload: &Value) -> bool {
    payload.get("replayUnsafe") == Some(&Value::Bool(true))
        || payload.get("response").and_then(|r| r.get("replayUnsafe")) == Some(&Value::Bool(true))
}

pub(crate) fn item_done_satisfies_contract(item: &Value, contract: &RequiredToolContract) -> bool {
    if !item_satisfies_contract(item, contract) {
        return false;
    }
    !matches!(
        item.get("status").and_then(Value::as_str),
        Some("in_progress" | "incomplete" | "failed")
    )
}

pub(crate) fn incomplete_is_retryable(payload: &Value) -> Option<String> {
    let resp = payload.get("response");
    if resp
        .and_then(|r| r.get("output"))
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        return None;
    }
    if payload.get("end_turn") == Some(&Value::Bool(false))
        || resp.and_then(|r| r.get("end_turn")) == Some(&Value::Bool(false))
    {
        return None;
    }
    if resp.and_then(|r| r.get("status")).and_then(Value::as_str) == Some("paused") {
        return None;
    }
    let reason = resp
        .and_then(|r| r.get("incomplete_details"))
        .or_else(|| payload.get("incomplete_details"))
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)?;
    RETRYABLE_ZERO_OUTPUT_INCOMPLETE_REASONS
        .contains(&reason)
        .then(|| reason.to_owned())
}

pub(crate) fn classify_incomplete_terminal(payload: &Value) -> (u16, Option<String>) {
    let resp = payload.get("response");
    let reason = resp
        .and_then(|r| r.get("incomplete_details"))
        .or_else(|| payload.get("incomplete_details"))
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    let explicit_status = payload
        .get("status")
        .and_then(Value::as_u64)
        .or_else(|| {
            resp.and_then(|r| r.get("error"))
                .or_else(|| payload.get("error"))
                .and_then(|e| e.get("status"))
                .and_then(Value::as_u64)
        })
        .and_then(|v| u16::try_from(v).ok())
        .filter(|s| (400..=599).contains(s));
    let status = crate::sse_helpers::status_for_terminal(
        ocx_protocol::TerminalKind::Incomplete,
        explicit_status,
        None,
        None,
        reason,
    );
    if status == 200 {
        (200, None)
    } else {
        (status, Some(reason.unwrap_or("incomplete").to_owned()))
    }
}

pub(crate) fn extract_error_fields(payload: &Value) -> (u16, String, bool) {
    let err = payload
        .get("response")
        .and_then(|r| r.get("error"))
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| err.get("type").and_then(Value::as_str))
        .unwrap_or("unknown_error")
        .to_owned();
    let explicit_status = payload
        .get("status")
        .and_then(Value::as_u64)
        .or_else(|| err.get("status").and_then(Value::as_u64))
        .and_then(|v| u16::try_from(v).ok())
        .filter(|s| (400..=599).contains(s));
    let status = explicit_status.unwrap_or(match code.as_str() {
        "rate_limit_exceeded" | "insufficient_quota" => 429,
        "server_is_overloaded" | "overloaded" | "service_unavailable" => 503,
        "upstream_stall_timeout" | "gateway_timeout" => 504,
        "authentication_error" | "invalid_api_key" => 401,
        "permission_error" | "forbidden" => 403,
        "internal_error" | "server_error" | "upstream_error" | "upstream_reset" | "bad_gateway" => {
            502
        }
        c if crate::sse_helpers::is_retryable_error_code(c) => 502,
        _ => 400,
    });
    let explicit_no_retry = err.get("retryable") == Some(&Value::Bool(false))
        || payload.get("retryable") == Some(&Value::Bool(false))
        || payload.get("response").and_then(|r| r.get("retryable")) == Some(&Value::Bool(false))
        || NON_REPLAYABLE_UPSTREAM_CODES.contains(&code.as_str())
        || code == "required_tool_not_called";
    let retryable = !explicit_no_retry
        && (status == 429
            || status == 529
            || (500..=599).contains(&status)
            || crate::sse_helpers::is_retryable_error_code(&code));
    (status, code, retryable)
}
