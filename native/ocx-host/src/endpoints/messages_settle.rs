//! Anthropic upstream settlement (JSON/error/SSE handoff) and usage commit for P14-36.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};

use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::messages_sse::{
    UNDECLARED_TOOL_MSG, buffered_message_has_undeclared_tool, extract_anthropic_usage,
    relay_messages_sse,
};
use crate::endpoints::stream_util::{
    CollectFail, collect_bounded_bytes, elapsed_ms, safe_error_message, sanitize_retry_after,
};
use crate::endpoints::types::{
    Clock, EndpointProtocol, EndpointRequest, EndpointResponse, UpstreamBody, UsageCommitGuard,
    UsageRecord,
};
use crate::state::UsageTotals;

pub fn anthropic_error(status: u16, err_type: &str, message: &str) -> EndpointResponse {
    EndpointResponse::json(
        status,
        &json!({
            "type": "error",
            "error": {
                "type": err_type,
                "message": safe_error_message(message),
            }
        }),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_messages_upstream(
    status: u16,
    upstream_headers: BTreeMap<String, String>,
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
    let is_sse = upstream_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .is_some_and(|(_, v)| v.to_ascii_lowercase().contains("text/event-stream"));
    if (200..300).contains(&status) && is_sse {
        return relay_messages_sse(
            body,
            provider_id,
            target_model,
            requested_model,
            req,
            start_ms,
            stall,
            explicit_empty_tools,
            declared_tools,
            usage_guard,
            diagnostics,
            clock,
        )
        .await;
    }

    let raw = match collect_bounded_bytes(body, 64 * 1024 * 1024, &req.caller.cancel).await {
        Ok(b) => b,
        Err(CollectFail::Cancelled) => {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                provider_id,
                target_model,
                requested_model,
                499,
                elapsed_ms(start_ms, clock),
                None,
                "client_cancel",
                None,
                Some("client-cancelled"),
            );
            return anthropic_error(499, "api_error", "client closed request");
        }
        Err(CollectFail::Other(_)) => {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                provider_id,
                target_model,
                requested_model,
                502,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("upstream-fault"),
            );
            return anthropic_error(502, "api_error", "upstream response stream failed");
        }
    };
    let parsed = serde_json::from_slice::<Value>(&raw).ok();
    if (200..300).contains(&status) {
        if explicit_empty_tools
            && let Some(val) = parsed.as_ref()
            && buffered_message_has_undeclared_tool(val, declared_tools)
        {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                provider_id,
                target_model,
                requested_model,
                502,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("policy-refusal"),
            );
            return anthropic_error(502, "api_error", UNDECLARED_TOOL_MSG);
        }
        let usage = parsed.as_ref().and_then(extract_anthropic_usage);
        let dur = elapsed_ms(start_ms, clock);
        commit_messages_usage(
            usage_guard,
            diagnostics,
            req,
            provider_id,
            target_model,
            requested_model,
            status,
            dur,
            Some(dur),
            "non_stream",
            usage,
            None,
        );
        return EndpointResponse::text(status, "application/json", raw);
    }

    let retry_after = sanitize_retry_after(
        upstream_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .map(|(_, v)| v.as_str()),
    );
    let err_type = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/type"))
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    let err_msg = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or("Upstream Anthropic request failed");
    commit_messages_usage(
        usage_guard,
        diagnostics,
        req,
        provider_id,
        target_model,
        requested_model,
        status,
        elapsed_ms(start_ms, clock),
        None,
        "non_stream",
        None,
        Some("upstream-declined"),
    );
    let mut resp = anthropic_error(status, err_type, err_msg);
    if let Some(ra) = retry_after {
        resp = resp.with_header("retry-after", ra);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_messages_usage(
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    req: &EndpointRequest,
    provider_id: &str,
    target_model: &str,
    requested_model: &str,
    status: u16,
    duration_ms: u64,
    first_output_ms: Option<u64>,
    close_reason: &str,
    usage: Option<UsageTotals>,
    failure_cause: Option<&str>,
) {
    let record = UsageRecord {
        request_id: req.caller.request_id.clone(),
        protocol: EndpointProtocol::Messages,
        provider: provider_id.to_owned(),
        model: target_model.to_owned(),
        requested_model: requested_model.to_owned(),
        status,
        duration_ms,
        first_output_ms,
        close_reason: close_reason.to_owned(),
        physical_sends: 1,
        usage,
        error_code: None,
        failure_cause: failure_cause.map(str::to_owned),
        recovery_kinds: Vec::new(),
    };
    if usage_guard.commit_once(record.clone()) {
        diagnostics.record_usage_metric(&record);
    }
}
