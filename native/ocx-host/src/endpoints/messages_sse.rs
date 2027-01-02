//! Anthropic SSE relay, ping keepalive preservation, tool guards, and usage extraction for P14-36.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{Value, json};

use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::messages::{anthropic_error, commit_messages_usage};
use crate::endpoints::stream_util::{
    BoundedSseByteBuffer, MAX_SSE_FRAME_BYTES, MAX_SSE_OUTPUT_BYTES, StreamPoll, elapsed_ms,
    into_stream, read_next_with_cancel_and_stall,
};
use crate::endpoints::types::{
    Clock, EndpointRequest, EndpointResponse, UpstreamBody, UsageCommitGuard,
};
use crate::state::UsageTotals;

pub(crate) const UNDECLARED_TOOL_MSG: &str =
    "Upstream emitted a client tool call outside this request's declared tool catalog.";

/// Extract declared client tools including inline system `tool_addition` definitions.
pub fn declared_messages_tools(body: &Value) -> (bool, HashSet<String>) {
    let mut active = HashSet::new();
    let mut definitions = HashSet::new();
    let explicit_empty = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| t.is_empty());
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for t in tools {
            if let Some(name) = t
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                active.insert(name.to_owned());
            }
        }
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) != Some("system") {
                continue;
            }
            let clear_at = msg.get("clear_at").and_then(Value::as_str);
            let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
                continue;
            };
            for block in blocks {
                let btype = block.get("type").and_then(Value::as_str);
                let Some(tool) = block.get("tool").and_then(Value::as_object) else {
                    continue;
                };
                let ttype = tool.get("type").and_then(Value::as_str);
                if btype == Some("tool_addition")
                    && ttype == Some("tool_definition")
                    && let Some(name) = tool
                        .get("definition")
                        .and_then(|d| d.get("name"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                {
                    definitions.insert(name.to_owned());
                    active.insert(name.to_owned());
                } else if ttype == Some("tool_reference")
                    && let Some(name) = tool.get("name").and_then(Value::as_str)
                {
                    if btype == Some("tool_addition") && definitions.contains(name) {
                        active.insert(name.to_owned());
                    } else if btype == Some("tool_removal")
                        && (clear_at.is_none() || clear_at == Some("never"))
                    {
                        active.remove(name);
                    }
                }
            }
        }
    }
    (explicit_empty, active)
}

pub fn extract_anthropic_usage(value: &Value) -> Option<UsageTotals> {
    let usage = value
        .pointer("/message/usage")
        .or_else(|| value.get("usage"))
        .and_then(Value::as_object)?;
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_create = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if input == 0 && output == 0 && cache_read == 0 && cache_create == 0 {
        return None;
    }
    let total_in = input
        .saturating_add(cache_read)
        .saturating_add(cache_create);
    let mut totals = UsageTotals::from_counts(total_in, output, None);
    if cache_read > 0 {
        totals
            .extra
            .insert("cachedInputTokens".to_owned(), json!(cache_read));
    }
    Some(totals)
}

pub(crate) fn buffered_message_has_undeclared_tool(
    value: &Value,
    declared: &HashSet<String>,
) -> bool {
    value
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|b| {
                b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && b.get("name")
                        .and_then(Value::as_str)
                        .is_none_or(|n| !declared.contains(n))
            })
        })
}

struct MessagesSseState {
    out: String,
    permitted_blocks: HashSet<i64>,
    input_tokens: u64,
    output_tokens: u64,
    saw_usage: bool,
    saw_terminal: bool,
    saw_output: bool,
    first_output_ms: Option<u64>,
    final_status: u16,
    close_reason: &'static str,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn relay_messages_sse(
    body: UpstreamBody,
    provider_id: &str,
    target_model: &str,
    requested_model: &str,
    req: &EndpointRequest,
    start_ms: i64,
    stall: Option<Duration>,
    explicit_empty_tools: bool,
    declared_tools: &HashSet<String>,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let mut rx = into_stream(body);
    let mut frame_buf = BoundedSseByteBuffer::new(MAX_SSE_FRAME_BYTES);
    let mut st = MessagesSseState {
        out: String::new(),
        permitted_blocks: HashSet::new(),
        input_tokens: 0,
        output_tokens: 0,
        saw_usage: false,
        saw_terminal: false,
        saw_output: false,
        first_output_ms: None,
        final_status: 200,
        close_reason: "terminal",
    };

    'outer: loop {
        match read_next_with_cancel_and_stall(&mut rx, &req.caller.cancel, stall).await {
            StreamPoll::Cancelled => {
                let usage = st
                    .saw_usage
                    .then(|| UsageTotals::from_counts(st.input_tokens, st.output_tokens, None));
                commit_messages_usage(
                    usage_guard,
                    diagnostics,
                    req,
                    provider_id,
                    target_model,
                    requested_model,
                    499,
                    elapsed_ms(start_ms, clock),
                    st.first_output_ms,
                    "client_cancel",
                    usage,
                    Some("client-cancelled"),
                );
                return anthropic_error(499, "api_error", "client closed request");
            }
            StreamPoll::Stalled => {
                if !st.saw_terminal {
                    st.out.push_str("\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"timeout_error\",\"message\":\"anthropic stream stalled\"}}\n\n");
                    st.final_status = 502;
                    st.close_reason = "body_stall";
                }
                break;
            }
            StreamPoll::Error(_) => {
                if !st.saw_terminal {
                    st.out.push_str("\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"upstream stream terminated unexpectedly\"}}\n\n");
                    st.final_status = 502;
                }
                break;
            }
            StreamPoll::Eof => {
                if let Some(tail) = frame_buf.take_tail()
                    && !tail.trim().is_empty()
                {
                    let _ = process_messages_block(
                        &tail,
                        &mut st,
                        explicit_empty_tools,
                        declared_tools,
                        start_ms,
                        clock,
                    );
                }
                if !st.saw_terminal {
                    st.out.push_str("\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"anthropic upstream stream ended before message_stop\"}}\n\n");
                    st.final_status = 502;
                }
                break;
            }
            StreamPoll::Chunk(chunk) => {
                if frame_buf.push(&chunk).is_err() {
                    st.out.push_str("\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"upstream SSE event exceeded the safe limit\"}}\n\n");
                    st.final_status = 502;
                    st.close_reason = "body_overflow";
                    break;
                }
                while let Some(block) = frame_buf.next_frame() {
                    if process_messages_block(
                        &block,
                        &mut st,
                        explicit_empty_tools,
                        declared_tools,
                        start_ms,
                        clock,
                    ) {
                        break 'outer;
                    }
                }
            }
        }
    }

    let usage = st
        .saw_usage
        .then(|| UsageTotals::from_counts(st.input_tokens, st.output_tokens, None));
    let failure_cause = (!(200..300).contains(&st.final_status)).then_some("upstream-fault");
    commit_messages_usage(
        usage_guard,
        diagnostics,
        req,
        provider_id,
        target_model,
        requested_model,
        st.final_status,
        elapsed_ms(start_ms, clock),
        st.first_output_ms,
        st.close_reason,
        usage,
        failure_cause,
    );
    EndpointResponse::text(st.final_status, "text/event-stream", st.out)
        .with_header("cache-control", "no-cache")
        .with_header("connection", "keep-alive")
}

/// Process one complete SSE block; returns `true` when the relay should stop immediately.
fn process_messages_block(
    block: &str,
    st: &mut MessagesSseState,
    explicit_empty_tools: bool,
    declared_tools: &HashSet<String>,
    start_ms: i64,
    clock: &dyn Clock,
) -> bool {
    let event_header = block
        .lines()
        .filter_map(|l| ocx_protocol::sse_field_value(l, "event"))
        .next_back()
        .map(str::trim);
    let data_str = block
        .lines()
        .filter_map(|l| ocx_protocol::sse_field_value(l, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = serde_json::from_str::<Value>(&data_str)
        .or_else(|_| serde_json::from_str::<Value>(&data_str.replace('\n', "")))
        .ok();
    let json_type = parsed
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str);
    let is_ev = |name: &str| json_type == Some(name) || event_header == Some(name);

    if is_ev("ping") {
        return append_capped(
            &mut st.out,
            block,
            &mut st.final_status,
            &mut st.close_reason,
        );
    }
    if let Some(ref val) = parsed {
        if let Some(u) = extract_anthropic_usage(val) {
            st.input_tokens = st.input_tokens.max(u.input_tokens);
            st.output_tokens = st.output_tokens.max(u.output_tokens);
            st.saw_usage = true;
        }
        if explicit_empty_tools
            && let Some(refusal) = check_sse_tool_guard(
                val,
                json_type,
                event_header,
                declared_tools,
                &mut st.permitted_blocks,
            )
        {
            st.out.push_str(&format!(
                "event: error\ndata: {}\n\n",
                json!({ "type": "error", "error": { "type": "api_error", "code": "undeclared_tool_call", "message": refusal } })
            ));
            st.final_status = 502;
            st.saw_terminal = true;
            return true;
        }
    }
    if is_ev("message_stop") {
        st.saw_terminal = true;
    } else if is_ev("error") {
        st.saw_terminal = true;
        if !st.saw_output {
            st.final_status = 502;
        }
    } else if is_ev("content_block_delta") || is_ev("content_block_start") {
        st.saw_output = true;
        if st.first_output_ms.is_none() {
            st.first_output_ms = Some(elapsed_ms(start_ms, clock));
        }
    }
    if append_capped(
        &mut st.out,
        block,
        &mut st.final_status,
        &mut st.close_reason,
    ) {
        return true;
    }
    st.saw_terminal
}

fn append_capped(
    out: &mut String,
    block: &str,
    final_status: &mut u16,
    close_reason: &mut &'static str,
) -> bool {
    if out.len().saturating_add(block.len()).saturating_add(2) > MAX_SSE_OUTPUT_BYTES {
        out.push_str("\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"anthropic passthrough body exceeded the safe limit\"}}\n\n");
        *final_status = 502;
        *close_reason = "body_overflow";
        return true;
    }
    out.push_str(block);
    out.push_str("\n\n");
    false
}

fn check_sse_tool_guard(
    parsed: &Value,
    json_type: Option<&str>,
    event_header: Option<&str>,
    declared: &HashSet<String>,
    permitted_blocks: &mut HashSet<i64>,
) -> Option<&'static str> {
    let is_ev = |name: &str| json_type == Some(name) || event_header == Some(name);
    if is_ev("message_start")
        && let Some(msg) = parsed.get("message")
        && buffered_message_has_undeclared_tool(msg, declared)
    {
        return Some(UNDECLARED_TOOL_MSG);
    }
    let idx = parsed.get("index").and_then(Value::as_i64);
    if is_ev("content_block_start")
        && let Some(cb) = parsed.get("content_block").and_then(Value::as_object)
    {
        // Always revoke prior permission for a reused block index before evaluating the new block.
        if let Some(i) = idx {
            permitted_blocks.remove(&i);
        }
        let ctype = cb.get("type").and_then(Value::as_str).unwrap_or("");
        if ctype == "tool_use" {
            let name = cb.get("name").and_then(Value::as_str).unwrap_or("");
            if !declared.contains(name) {
                return Some(UNDECLARED_TOOL_MSG);
            }
            if let Some(i) = idx {
                permitted_blocks.insert(i);
            }
        } else if matches!(ctype, "server_tool_use" | "mcp_tool_use")
            && let Some(i) = idx
        {
            permitted_blocks.insert(i);
        }
    } else if is_ev("content_block_delta")
        && parsed.pointer("/delta/type").and_then(Value::as_str) == Some("input_json_delta")
        && idx.is_none_or(|i| !permitted_blocks.contains(&i))
    {
        return Some(UNDECLARED_TOOL_MSG);
    } else if is_ev("content_block_stop")
        && let Some(i) = idx
    {
        permitted_blocks.remove(&i);
    }
    None
}
