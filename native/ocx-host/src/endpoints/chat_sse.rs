//! Chat SSE stall detection, lenient text finish vs fail-closed tool truncation,
//! bounded byte-safe framing, and streaming reasoning extraction for P14-35.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{Value, json};

use crate::endpoints::chat::{chat_error, commit_chat_usage, usage_from_chat_json};
use crate::endpoints::chat_support::{
    MAX_REASONING_CACHE_BYTES, ReasoningReplayCache, UNDECLARED_TOOL_MSG, json_has_undeclared_tool,
};
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::stream_util::{
    BoundedSseByteBuffer, MAX_SSE_FRAME_BYTES, MAX_SSE_OUTPUT_BYTES, StreamPoll, elapsed_ms,
    into_stream, read_next_with_cancel_and_stall, safe_error_message,
};
use crate::endpoints::types::{
    Clock, EndpointProvider, EndpointRequest, EndpointResponse, UpstreamBody, UsageCommitGuard,
};
use crate::state::UsageTotals;

const DEFAULT_PUBLIC_STALL_SEC: u64 = 300;

fn resolve_chat_stall_timeout(provider: &EndpointProvider) -> Option<Duration> {
    match provider.stall_timeout_sec {
        Some(0) => None,
        Some(sec) => Some(Duration::from_secs(sec)),
        None if provider.local_upstream => None,
        None => Some(Duration::from_secs(DEFAULT_PUBLIC_STALL_SEC)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn relay_chat_sse(
    body: UpstreamBody,
    provider: &EndpointProvider,
    req: &EndpointRequest,
    target_model: &str,
    requested_model: &str,
    sends_used: u32,
    start_ms: i64,
    empty_tool_catalog: bool,
    declared_tools: &HashSet<String>,
    scope_id: Option<&str>,
    reasoning_cache: &ReasoningReplayCache,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let stall_limit = resolve_chat_stall_timeout(provider);
    let mut rx = into_stream(body);
    let mut frame_buf = BoundedSseByteBuffer::new(MAX_SSE_FRAME_BYTES);
    let mut out = String::new();
    let mut saw_finish = false;
    let mut saw_text = false;
    let mut saw_tools = false;
    let mut usage: Option<UsageTotals> = None;
    let mut first_output_ms: Option<u64> = None;
    let mut reasoning_acc = String::new();
    let mut tool_ids: Vec<String> = Vec::new();
    let mut final_status = 200u16;
    let mut error_code: Option<&'static str> = None;
    let mut close_reason = "terminal";
    let mut idle_elapsed = Duration::ZERO;

    'outer: loop {
        let remaining = stall_limit.map(|lim| lim.saturating_sub(idle_elapsed));
        if matches!(remaining, Some(Duration::ZERO)) {
            append_sse_chat_error(
                &mut out,
                502,
                "upstream_stall_timeout",
                "upstream stream stalled without meaningful progress",
            );
            final_status = 502;
            error_code = Some("upstream_stall_timeout");
            close_reason = "body_stall";
            break;
        }
        let read_start = clock.now_ms();
        match read_next_with_cancel_and_stall(&mut rx, &req.caller.cancel, remaining).await {
            StreamPoll::Cancelled => {
                commit_chat_usage(
                    usage_guard,
                    diagnostics,
                    req,
                    provider,
                    target_model,
                    requested_model,
                    499,
                    elapsed_ms(start_ms, clock),
                    first_output_ms,
                    "client_cancel",
                    sends_used,
                    usage,
                    Some("client_cancelled"),
                    Some("client-cancelled"),
                );
                return chat_error(
                    499,
                    "client_cancelled",
                    Some("client_cancelled"),
                    "Client cancelled request",
                );
            }
            StreamPoll::Stalled => {
                append_sse_chat_error(
                    &mut out,
                    502,
                    "upstream_stall_timeout",
                    "upstream stream stalled without meaningful progress",
                );
                final_status = 502;
                error_code = Some("upstream_stall_timeout");
                close_reason = "body_stall";
                break;
            }
            StreamPoll::Error(err) => {
                append_sse_chat_error(&mut out, 502, "upstream_sse_error", &err);
                final_status = 502;
                error_code = Some("upstream_sse_error");
                break;
            }
            StreamPoll::Eof => {
                let mut eof_done = false;
                if let Some(tail) = frame_buf.take_tail() {
                    let trimmed = tail.trim();
                    if !trimmed.is_empty() {
                        if trimmed == "data: [DONE]" || trimmed == "data:[DONE]" {
                            eof_done = true;
                            out.push_str("data: [DONE]\n\n");
                        } else {
                            append_sse_chat_error(
                                &mut out,
                                502,
                                "upstream_sse_unterminated",
                                "upstream SSE ended with an unterminated event",
                            );
                            final_status = 502;
                            error_code = Some("upstream_sse_unterminated");
                            break;
                        }
                    }
                }
                if eof_done || saw_finish {
                    if !eof_done {
                        out.push_str("data: [DONE]\n\n");
                    }
                } else if saw_tools {
                    append_sse_chat_error(
                        &mut out,
                        502,
                        "upstream_sse_truncated",
                        "upstream SSE ended mid tool call without a terminal signal — possible truncation",
                    );
                    final_status = 502;
                    error_code = Some("upstream_sse_truncated");
                } else if saw_text {
                    out.push_str("data: [DONE]\n\n");
                } else {
                    append_sse_chat_error(
                        &mut out,
                        502,
                        "upstream_sse_truncated",
                        "upstream SSE ended before a terminal event",
                    );
                    final_status = 502;
                    error_code = Some("upstream_sse_truncated");
                }
                break;
            }
            StreamPoll::Chunk(chunk) => {
                let waited_ms = clock.now_ms().saturating_sub(read_start).max(0) as u64;
                idle_elapsed = idle_elapsed.saturating_add(Duration::from_millis(waited_ms));
                if frame_buf.push(&chunk).is_err() {
                    append_sse_chat_error(
                        &mut out,
                        502,
                        "translation_buffer_limit",
                        "upstream SSE event exceeded the safe limit",
                    );
                    final_status = 502;
                    error_code = Some("translation_buffer_limit");
                    close_reason = "body_overflow";
                    break;
                }
                while let Some(block) = frame_buf.next_frame() {
                    if out.len().saturating_add(block.len()) > MAX_SSE_OUTPUT_BYTES {
                        append_sse_chat_error(
                            &mut out,
                            502,
                            "translation_buffer_limit",
                            "upstream SSE output exceeded the safe limit",
                        );
                        final_status = 502;
                        error_code = Some("translation_buffer_limit");
                        close_reason = "body_overflow";
                        break 'outer;
                    }
                    let Some(payload_str) = extract_data_payload(&block) else {
                        out.push_str(&block);
                        out.push_str("\n\n");
                        continue;
                    };
                    let trimmed = payload_str.trim();
                    if trimmed.is_empty() {
                        out.push_str(&block);
                        out.push_str("\n\n");
                        continue;
                    }
                    if trimmed == "[DONE]" {
                        out.push_str("data: [DONE]\n\n");
                        break 'outer;
                    }
                    let Ok(mut parsed) = serde_json::from_str::<Value>(trimmed) else {
                        append_sse_chat_error(
                            &mut out,
                            502,
                            "upstream_sse_invalid",
                            "upstream returned malformed SSE JSON",
                        );
                        final_status = 502;
                        error_code = Some("upstream_sse_invalid");
                        break 'outer;
                    };
                    if let Some(u) = usage_from_chat_json(&parsed) {
                        usage = Some(u);
                    }
                    if let Some(err_val) = parsed.get("error").filter(|v| !v.is_null()) {
                        let msg = err_val
                            .get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err_val.as_str())
                            .unwrap_or("upstream error");
                        let st = err_val
                            .get("status")
                            .and_then(Value::as_u64)
                            .and_then(|s| u16::try_from(s).ok())
                            .filter(|&s| (400..=599).contains(&s))
                            .unwrap_or(502);
                        append_sse_chat_error(&mut out, st, "upstream_error", msg);
                        final_status = st;
                        error_code = Some("upstream_error");
                        break 'outer;
                    }
                    if empty_tool_catalog && json_has_undeclared_tool(&parsed, declared_tools) {
                        append_sse_chat_error(
                            &mut out,
                            502,
                            "undeclared_tool_call",
                            UNDECLARED_TOOL_MSG,
                        );
                        final_status = 502;
                        error_code = Some("undeclared_tool_call");
                        break 'outer;
                    }
                    let progress = inspect_chat_chunk(
                        &parsed,
                        &mut saw_text,
                        &mut saw_tools,
                        &mut saw_finish,
                        &mut reasoning_acc,
                        &mut tool_ids,
                    );
                    if progress {
                        idle_elapsed = Duration::ZERO;
                        if first_output_ms.is_none() {
                            first_output_ms = Some(elapsed_ms(start_ms, clock));
                        }
                    }
                    normalize_chunk_envelope(&mut parsed, requested_model, clock.now_ms() / 1000);
                    out.push_str(&format!("data: {parsed}\n\n"));
                }
            }
        }
    }

    if final_status == 200
        && let Some(scope) = scope_id
        && !reasoning_acc.is_empty()
    {
        for call_id in &tool_ids {
            reasoning_cache.remember(scope, call_id, &reasoning_acc);
        }
    }

    let failure_cause = (!(200..300).contains(&final_status)).then_some("upstream-fault");
    commit_chat_usage(
        usage_guard,
        diagnostics,
        req,
        provider,
        target_model,
        requested_model,
        final_status,
        elapsed_ms(start_ms, clock),
        first_output_ms,
        close_reason,
        sends_used,
        usage,
        error_code,
        failure_cause,
    );
    EndpointResponse::text(final_status, "text/event-stream; charset=utf-8", out)
        .with_header("cache-control", "no-cache")
        .with_header("connection", "keep-alive")
}

fn inspect_chat_chunk(
    parsed: &Value,
    saw_text: &mut bool,
    saw_tools: &mut bool,
    saw_finish: &mut bool,
    reasoning_acc: &mut String,
    tool_ids: &mut Vec<String>,
) -> bool {
    let mut progress = false;
    let Some(choices) = parsed.get("choices").and_then(Value::as_array) else {
        return false;
    };
    for choice in choices {
        if choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            *saw_finish = true;
            progress = true;
        }
        let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
            continue;
        };
        if delta
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || delta
                .get("refusal")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            *saw_text = true;
            progress = true;
        }
        if let Some(r) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            *saw_text = true;
            progress = true;
            if reasoning_acc.len() + r.len() <= MAX_REASONING_CACHE_BYTES {
                reasoning_acc.push_str(r);
            }
        }
        if let Some(tools) = delta.get("tool_calls").and_then(Value::as_array) {
            for t in tools {
                if let Some(id) = t
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    *saw_tools = true;
                    progress = true;
                    if !tool_ids.iter().any(|x| x == id) {
                        tool_ids.push(id.to_owned());
                    }
                }
                if t.pointer("/function/name")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    || t.pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                {
                    *saw_tools = true;
                    progress = true;
                }
            }
        }
        if delta.get("function_call").is_some_and(|v| !v.is_null()) {
            *saw_tools = true;
            progress = true;
        }
    }
    progress
}

fn normalize_chunk_envelope(value: &mut Value, requested_model: &str, now_sec: i64) {
    if let Some(obj) = value.as_object_mut() {
        obj.entry("id".to_owned())
            .or_insert_with(|| json!(format!("chatcmpl-{now_sec:x}")));
        obj.insert("object".to_owned(), json!("chat.completion.chunk"));
        obj.entry("created".to_owned())
            .or_insert_with(|| json!(now_sec));
        obj.insert("model".to_owned(), json!(requested_model));
    }
}

fn append_sse_chat_error(out: &mut String, status: u16, code: &str, message: &str) {
    let payload = json!({
        "error": {
            "message": safe_error_message(message),
            "type": if status == 400 { "invalid_request_error" } else { "upstream_error" },
            "param": Value::Null,
            "code": code,
        }
    });
    out.push_str(&format!("data: {payload}\n\n"));
}

fn extract_data_payload(block: &str) -> Option<String> {
    let lines: Vec<&str> = block
        .lines()
        .filter_map(|line| ocx_protocol::sse_field_value(line, "data"))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}
