//! SSE relay, terminal boundary, and header sanitization helpers for P14-34 (`POST /v1/responses`).

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use ocx_protocol::{TerminalBoundary, TerminalKind};
use serde_json::{Value, json};

use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::responses::{commit_responses_usage, responses_error};
use crate::endpoints::stream_util::{
    MAX_SSE_OUTPUT_BYTES, StreamPoll, elapsed_ms, into_stream, read_next_with_cancel_and_stall,
    safe_error_message,
};
use crate::endpoints::types::{
    Clock, EndpointProvider, EndpointRequest, EndpointResponse, UpstreamBody, UsageCommitGuard,
};
use crate::sse_helpers::{
    extract_error_code_from_json, extract_usage_from_json, status_for_terminal,
    synthetic_adapter_eof_sse, synthetic_stall_timeout_sse, synthetic_upstream_reset_sse,
};
use crate::state::UsageTotals;

const STRIP_RESPONSE_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "proxy-authenticate",
    "proxy-authorization",
    "content-encoding",
    "content-length",
    "set-cookie",
    "set-cookie2",
    "x-opencodex-estimated-usage",
];

pub(crate) fn copy_passthrough_headers(
    out: &mut EndpointResponse,
    upstream: &BTreeMap<String, String>,
) {
    for (k, v) in upstream {
        let lower = k.to_ascii_lowercase();
        if STRIP_RESPONSE_HEADERS.contains(&lower.as_str())
            || lower == "content-type"
            || lower.starts_with("x-codex-safety-buffering-")
        {
            continue;
        }
        out.headers.insert(lower, v.clone());
    }
}

fn explicit_stall_timeout(provider: &EndpointProvider) -> Option<Duration> {
    provider
        .stall_timeout_sec
        .filter(|sec| *sec > 0)
        .map(Duration::from_secs)
}

/// Match ONLY structured policy/error terminal payloads, never ordinary text deltas.
fn is_structured_cyber_policy(parsed: &Value, event_header: Option<&str>) -> bool {
    let ev_type = parsed
        .get("type")
        .and_then(Value::as_str)
        .or(event_header)
        .unwrap_or("");
    if !matches!(ev_type, "error" | "response.failed" | "response.incomplete") {
        return false;
    }
    let code_hit = extract_error_code_from_json(parsed)
        .is_some_and(|c| c.eq_ignore_ascii_case("cyber_policy"));
    let reason_hit = parsed
        .pointer("/response/incomplete_details/reason")
        .and_then(Value::as_str)
        .is_some_and(|r| r.contains("cyber_policy"));
    code_hit || reason_hit
}

fn rewrite_cyber_policy_sse(parsed: &Value) -> Bytes {
    let seq = parsed.get("sequence_number").cloned();
    let resp_obj = parsed.get("response").and_then(Value::as_object);
    let model = resp_obj
        .and_then(|r| r.get("model"))
        .cloned()
        .or_else(|| parsed.get("model").cloned());
    let resp_id = resp_obj.and_then(|r| r.get("id")).cloned();
    let output = resp_obj
        .and_then(|r| r.get("output"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let raw_msg = parsed
        .pointer("/error/message")
        .or_else(|| parsed.pointer("/response/error/message"))
        .or_else(|| parsed.pointer("/response/incomplete_details/reason"))
        .and_then(Value::as_str)
        .unwrap_or("Request rejected by cyber_policy");
    let mut response = serde_json::Map::new();
    response.insert("status".to_owned(), json!("failed"));
    if let Some(id) = resp_id {
        response.insert("id".to_owned(), id);
    }
    if let Some(m) = model {
        response.insert("model".to_owned(), m);
    }
    response.insert("output".to_owned(), output);
    response.insert(
        "error".to_owned(),
        json!({
            "type": "invalid_request_error",
            "code": "cyber_policy",
            "message": safe_error_message(raw_msg),
        }),
    );
    let mut envelope = serde_json::Map::new();
    envelope.insert("type".to_owned(), json!("response.failed"));
    if let Some(s) = seq {
        envelope.insert("sequence_number".to_owned(), s);
    }
    envelope.insert("response".to_owned(), Value::Object(response));
    Bytes::from(format!(
        "event: response.failed\ndata: {}\n\ndata: [DONE]\n\n",
        Value::Object(envelope)
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn relay_responses_sse(
    body: UpstreamBody,
    upstream_headers: BTreeMap<String, String>,
    provider: &EndpointProvider,
    req: &EndpointRequest,
    target_model: &str,
    requested_model: &str,
    start_ms: i64,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let mut boundary = TerminalBoundary::new();
    let mut out_bytes = Vec::new();
    let mut terminal_kind: Option<TerminalKind> = None;
    let mut final_status = 200u16;
    let mut usage: Option<UsageTotals> = None;
    let mut first_output_ms: Option<u64> = None;
    let mut error_code: Option<String> = None;
    let mut close_reason = "terminal";
    let stall_limit = explicit_stall_timeout(provider);

    let mut rx = into_stream(body);
    'outer: loop {
        match read_next_with_cancel_and_stall(&mut rx, &req.caller.cancel, stall_limit).await {
            StreamPoll::Cancelled => {
                commit_responses_usage(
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
                    usage,
                    Some("client_cancelled"),
                    Some("client-cancelled"),
                );
                return responses_error(
                    499,
                    "client_cancelled",
                    "client_cancelled",
                    "Client cancelled request",
                );
            }
            StreamPoll::Stalled => {
                if terminal_kind.is_none() {
                    out_bytes.extend_from_slice(&synthetic_stall_timeout_sse(true));
                    final_status = 504;
                    error_code = Some("upstream_stall_timeout".to_owned());
                    close_reason = "body_stall";
                }
                break;
            }
            StreamPoll::Error(err) => {
                if terminal_kind.is_none() {
                    out_bytes.extend_from_slice(&synthetic_upstream_reset_sse(Some(&err), true));
                    final_status = 502;
                    error_code = Some("upstream_reset".to_owned());
                }
                break;
            }
            StreamPoll::Eof => {
                if let Ok((tail_frames, _)) = boundary.finish_observed() {
                    for tail in tail_frames {
                        if process_observed_frame(
                            tail,
                            &mut out_bytes,
                            &mut terminal_kind,
                            &mut final_status,
                            &mut usage,
                            &mut error_code,
                            &mut first_output_ms,
                            start_ms,
                            clock,
                        ) {
                            break;
                        }
                    }
                }
                if terminal_kind.is_none() {
                    out_bytes.extend_from_slice(&synthetic_adapter_eof_sse(true));
                    final_status = 502;
                    error_code = Some("adapter_eof".to_owned());
                } else if !String::from_utf8_lossy(&out_bytes).contains("data: [DONE]") {
                    out_bytes.extend_from_slice(b"data: [DONE]\n\n");
                }
                break;
            }
            StreamPoll::Chunk(chunk) => {
                if out_bytes.len().saturating_add(chunk.len()) > MAX_SSE_OUTPUT_BYTES {
                    if terminal_kind.is_none() {
                        out_bytes.extend_from_slice(&synthetic_upstream_reset_sse(
                            Some("SSE output exceeded safety limit"),
                            true,
                        ));
                        final_status = 502;
                        error_code = Some("upstream_reset".to_owned());
                        close_reason = "body_overflow";
                    }
                    break;
                }
                match boundary.feed_observed(&chunk) {
                    Ok(frames) => {
                        for frame in frames {
                            if process_observed_frame(
                                frame,
                                &mut out_bytes,
                                &mut terminal_kind,
                                &mut final_status,
                                &mut usage,
                                &mut error_code,
                                &mut first_output_ms,
                                start_ms,
                                clock,
                            ) {
                                break 'outer;
                            }
                        }
                    }
                    Err(_) => {
                        if terminal_kind.is_none() {
                            out_bytes.extend_from_slice(&synthetic_upstream_reset_sse(
                                Some("SSE frame exceeded safety limit"),
                                true,
                            ));
                            final_status = 502;
                            error_code = Some("upstream_reset".to_owned());
                            close_reason = "body_overflow";
                        }
                        break;
                    }
                }
            }
        }
    }

    let failure_cause = if final_status == 400 && error_code.as_deref() == Some("cyber_policy") {
        Some("policy-refusal")
    } else if !(200..300).contains(&final_status) {
        Some("upstream-fault")
    } else {
        None
    };
    commit_responses_usage(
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
        usage,
        error_code.as_deref(),
        failure_cause,
    );
    let mut out = EndpointResponse::text(final_status, "text/event-stream", out_bytes);
    copy_passthrough_headers(&mut out, &upstream_headers);
    out.with_header("cache-control", "no-cache")
        .with_header("connection", "keep-alive")
}

/// Process one observed SSE frame. Returns `true` when a terminal rewrite already closed the stream.
#[allow(clippy::too_many_arguments)]
fn process_observed_frame(
    frame: ocx_protocol::ObservedFrame,
    out_bytes: &mut Vec<u8>,
    terminal_kind: &mut Option<TerminalKind>,
    final_status: &mut u16,
    usage: &mut Option<UsageTotals>,
    error_code: &mut Option<String>,
    first_output_ms: &mut Option<u64>,
    start_ms: i64,
    clock: &dyn Clock,
) -> bool {
    let raw_block = String::from_utf8_lossy(&frame.frame.block);
    if raw_block.trim() == "data: [DONE]" && terminal_kind.is_none() {
        return false;
    }
    let event_header = raw_block
        .lines()
        .filter_map(|line| ocx_protocol::sse_field_value(line, "event"))
        .next_back()
        .map(str::trim);
    let data_payload = raw_block
        .lines()
        .filter_map(|line| ocx_protocol::sse_field_value(line, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = serde_json::from_str::<Value>(&data_payload).ok();

    if let Some(ref val) = parsed {
        if is_structured_cyber_policy(val, event_header) {
            *terminal_kind = Some(TerminalKind::Failed);
            *final_status = 400;
            *error_code = Some("cyber_policy".to_owned());
            out_bytes.extend_from_slice(&rewrite_cyber_policy_sse(val));
            return true;
        }
        if let Some(u) = extract_usage_from_json(val) {
            *usage = Some(u);
        }
    }
    if first_output_ms.is_none() && !data_payload.is_empty() {
        *first_output_ms = Some(elapsed_ms(start_ms, clock));
    }
    if let Some(term) = frame.terminal {
        *terminal_kind = Some(term);
        let explicit_status = parsed
            .as_ref()
            .and_then(|v| v.get("status").and_then(Value::as_u64))
            .and_then(|s| u16::try_from(s).ok());
        let err_type = parsed.as_ref().and_then(|v| {
            v.pointer("/response/error/type")
                .or_else(|| v.pointer("/error/type"))
                .and_then(Value::as_str)
        });
        let extracted_code = parsed.as_ref().and_then(extract_error_code_from_json);
        if let Some(code) = extracted_code.as_ref() {
            *error_code = Some(code.clone());
        }
        let incomplete_reason = parsed
            .as_ref()
            .and_then(|v| v.pointer("/response/incomplete_details/reason"))
            .and_then(Value::as_str);
        *final_status = status_for_terminal(
            term,
            explicit_status,
            err_type,
            error_code.as_deref(),
            incomplete_reason,
        );
    }
    out_bytes.extend_from_slice(&frame.frame.block);
    out_bytes.extend_from_slice(frame.frame.delimiter);
    false
}
