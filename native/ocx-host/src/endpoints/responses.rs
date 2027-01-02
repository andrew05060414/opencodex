//! P14-34: `POST /v1/responses` endpoint handler.
//!
//! Enforces fresh per-turn replay state (tool-result turns NEVER inherit a prior seal),
//! native passthrough vs translated IR lanes, SSE/JSON delivery, abort cleanup,
//! session-affinity propagation, and single-owner usage settlement.

use std::collections::BTreeMap;

use bytes::Bytes;
use ocx_protocol::{
    DispatchIntent, ExecutionBudgetPolicy, OutputCommitGateOptions, SendClass, TurnCoordinatorState,
};
use serde_json::{Value, json};

use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::responses_sse::{copy_passthrough_headers, relay_responses_sse};
use crate::endpoints::stream_util::{
    CollectFail, collect_bounded_bytes, elapsed_ms, safe_error_message,
};
use crate::endpoints::types::{
    Clock, EndpointCodec, EndpointConfig, EndpointProtocol, EndpointProvider, EndpointRequest,
    EndpointResponse, ProviderAdapterKind, ProviderAuthKind, TransportError, UpstreamBody,
    UpstreamRequest, UpstreamTransport, UsageCommitGuard, UsageRecord,
};
use crate::secret::SecretString;
use crate::sse_helpers::extract_usage_from_json;
use crate::state::UsageTotals;

const SESSION_AFFINITY_HEADERS: &[&str] = &[
    "session-id",
    "session_id",
    "x-session-id",
    "x-session-affinity",
    "x-opencode-session",
    "x-conversation-id",
];

/// Returns true when the inbound Responses payload carries tool-result items.
/// Tool-result turns are fresh logical turns and NEVER inherit a prior turn's replay seal.
pub fn is_tool_result_turn(payload: &Value) -> bool {
    payload
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("function_call_output" | "custom_tool_call_output" | "tool_search_output")
                )
            })
        })
}

/// Extract a bounded, control-char-free session affinity token.
/// Explicitly ignores `x-claude-code-session-id` (shared across subagents).
pub fn extract_session_affinity(req: &EndpointRequest, payload: &Value) -> Option<String> {
    if let Some(explicit) = req.caller.session_affinity.as_deref()
        && is_valid_affinity(explicit)
    {
        return Some(explicit.trim().to_owned());
    }
    for name in SESSION_AFFINITY_HEADERS {
        if let Some(val) = req.header(name)
            && is_valid_affinity(val)
        {
            return Some(val.trim().to_owned());
        }
    }
    payload
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .filter(|s| is_valid_affinity(s))
        .map(|s| s.trim().to_owned())
}

fn is_valid_affinity(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

pub(crate) fn responses_error(
    status: u16,
    err_type: &str,
    code: &str,
    message: &str,
) -> EndpointResponse {
    EndpointResponse::json(
        status,
        &json!({
            "error": {
                "type": err_type,
                "code": code,
                "message": safe_error_message(message),
            }
        }),
    )
}

fn build_fresh_turn_coordinator(provider: &EndpointProvider) -> TurnCoordinatorState {
    let sends = provider.max_retries.saturating_add(1).max(1);
    let policy = ExecutionBudgetPolicy {
        max_total_model_sends: sends,
        base_send_allowance: sends,
        ..ExecutionBudgetPolicy::default()
    };
    TurnCoordinatorState::with_config(policy, OutputCommitGateOptions::default())
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_responses(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let start_ms = clock.now_ms();
    if config.draining {
        return responses_error(
            503,
            "server_draining",
            "server_draining",
            "Server is shutting down",
        );
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return responses_error(
            413,
            "invalid_request_error",
            "inbound_body_too_large",
            "Request body exceeds the configured limit",
        );
    }
    let payload: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return responses_error(
                400,
                "invalid_request_error",
                "invalid_request_error",
                "Request body must be a valid JSON object",
            );
        }
    };
    let requested_model = match payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(m) => m.to_owned(),
        None => {
            return responses_error(
                400,
                "invalid_request_error",
                "missing_required_parameter",
                "Missing required 'model' field",
            );
        }
    };
    if !req.caller.allows_model(&requested_model) {
        return responses_error(
            403,
            "permission_error",
            "model_not_allowed",
            "Requested model is not permitted for this API key",
        );
    }
    let Some((provider, target_model)) = config.resolve_provider_model(&requested_model) else {
        return responses_error(
            404,
            "invalid_request_error",
            "model_not_found",
            "No configured route matches the requested model",
        );
    };
    if provider.auth_kind == ProviderAuthKind::OAuth {
        return responses_error(
            501,
            "invalid_request_error",
            "oauth_deferred_phase_15",
            "OAuth provider accounts are deferred to Phase 15",
        );
    }

    // Every Responses turn (including tool-result turns) starts with a brand-new unsealed
    // TurnCoordinatorState so a prior turn's seal can NEVER leak across turns.
    let tool_result = is_tool_result_turn(&payload);
    let mut coord = build_fresh_turn_coordinator(provider);
    debug_assert!(coord.can_replay());
    let affinity = extract_session_affinity(req, &payload);
    let native_passthrough = provider.adapter == ProviderAdapterKind::OpenAiResponses;
    let stream_requested = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (upstream_url, upstream_body) = if native_passthrough {
        let mut rewritten = payload.clone();
        if let Some(obj) = rewritten.as_object_mut() {
            obj.insert("model".to_owned(), json!(target_model));
        }
        let base = provider.base_url.trim_end_matches('/');
        (
            format!("{base}/responses"),
            Bytes::from(rewritten.to_string()),
        )
    } else {
        let canonical = match codec.decode_inbound(&payload) {
            Ok(c) => c,
            Err(msg) => {
                return responses_error(
                    400,
                    "invalid_request_error",
                    "invalid_request_error",
                    &msg,
                );
            }
        };
        let encoded = codec.encode_outbound(&canonical, &target_model);
        let base = provider.base_url.trim_end_matches('/');
        (
            format!("{base}/chat/completions"),
            Bytes::from(encoded.to_string()),
        )
    };

    let target_key = format!("{}/{}", provider.id, target_model);
    let permit = match coord.reserve_dispatch(&DispatchIntent::new(SendClass::Initial, &target_key))
    {
        Ok(p) => p,
        Err(_) => {
            return responses_error(
                429,
                "rate_limit_error",
                "upstream_reset_replay_refused",
                "Turn dispatch budget refused send",
            );
        }
    };
    let _ = coord.confirm_dispatch(&permit);

    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    if let Some(key) = provider
        .api_key
        .as_ref()
        .and_then(SecretString::trim_non_empty)
    {
        headers.insert("authorization".to_owned(), format!("Bearer {key}"));
    }
    if let Some(aff) = affinity.as_deref() {
        headers.insert("x-session-affinity".to_owned(), aff.to_owned());
    }
    if let Some(thread) = req.caller.thread_id.as_deref() {
        headers.insert("thread-id".to_owned(), thread.to_owned());
    }

    let upstream_req = UpstreamRequest {
        provider_id: provider.id.clone(),
        url: upstream_url,
        method: "POST".to_owned(),
        headers,
        body: upstream_body,
        stream: stream_requested,
        follow_redirects: false,
    };

    let upstream = match transport
        .send(upstream_req, req.caller.cancel.clone())
        .await
    {
        Ok(resp) => resp,
        Err(TransportError::Cancelled) => {
            commit_responses_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &requested_model,
                499,
                elapsed_ms(start_ms, clock),
                None,
                "client_cancel",
                None,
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
        Err(TransportError::HeaderTimeout(ms)) => {
            commit_responses_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &requested_model,
                504,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("header_timeout"),
                Some("transport-ambiguous"),
            );
            return responses_error(
                504,
                "upstream_error",
                "header_timeout",
                &format!("Upstream header timed out after {ms}ms"),
            );
        }
        Err(TransportError::Connect(err)) => {
            commit_responses_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &requested_model,
                502,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("connect_failed"),
                Some("transport-unsent"),
            );
            return responses_error(502, "upstream_error", "connect_failed", &err);
        }
    };

    coord.observe_response_headers(upstream.header("x-should-retry"));
    let mut response = if upstream.status == 413 {
        commit_responses_usage(
            usage_guard,
            diagnostics,
            req,
            provider,
            &target_model,
            &requested_model,
            413,
            elapsed_ms(start_ms, clock),
            None,
            "non_stream",
            None,
            Some("context_length_exceeded"),
            Some("payload-too-large"),
        );
        responses_error(
            413,
            "invalid_request_error",
            "context_length_exceeded",
            "Request payload exceeds upstream context limit",
        )
    } else if upstream.status == 429 && upstream.header("x-should-retry") == Some("false") {
        commit_responses_usage(
            usage_guard,
            diagnostics,
            req,
            provider,
            &target_model,
            &requested_model,
            429,
            elapsed_ms(start_ms, clock),
            None,
            "non_stream",
            None,
            Some("upstream_reset_replay_refused"),
            Some("rate-limit"),
        );
        responses_error(
            429,
            "upstream_error",
            "upstream_reset_replay_refused",
            "Upstream refused replay for this turn",
        )
        .with_header("x-should-retry", "false")
    } else if (200..300).contains(&upstream.status) && upstream.is_event_stream() {
        relay_responses_sse(
            upstream.body,
            upstream.headers,
            provider,
            req,
            &target_model,
            &requested_model,
            start_ms,
            usage_guard,
            diagnostics,
            clock,
        )
        .await
    } else {
        relay_responses_json(
            upstream.status,
            upstream.body,
            upstream.headers,
            provider,
            req,
            &target_model,
            &requested_model,
            start_ms,
            usage_guard,
            diagnostics,
            clock,
        )
        .await
    };

    response = response
        .with_header(
            "x-opencodex-lane",
            if native_passthrough {
                "native-passthrough"
            } else {
                "translated"
            },
        )
        .with_header("x-opencodex-turn-seal-fresh", "true");
    if tool_result {
        response = response.with_header("x-opencodex-tool-result-turn", "true");
    }
    if let Some(aff) = affinity {
        response = response.with_header("x-session-affinity", aff);
    }
    response
}

#[allow(clippy::too_many_arguments)]
async fn relay_responses_json(
    status: u16,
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
    let bytes = match collect_bounded_bytes(body, 64 * 1024 * 1024, &req.caller.cancel).await {
        Ok(b) => b,
        Err(CollectFail::Cancelled) => {
            commit_responses_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                target_model,
                requested_model,
                499,
                elapsed_ms(start_ms, clock),
                None,
                "client_cancel",
                None,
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
        Err(CollectFail::Other(msg)) => {
            commit_responses_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                target_model,
                requested_model,
                502,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("upstream_reset"),
                Some("upstream-fault"),
            );
            return responses_error(502, "upstream_error", "upstream_reset", &msg);
        }
    };
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    let usage = parsed.as_ref().and_then(extract_usage_from_json);
    let failure_cause = (!(200..300).contains(&status)).then_some("upstream-declined");
    let dur = elapsed_ms(start_ms, clock);
    commit_responses_usage(
        usage_guard,
        diagnostics,
        req,
        provider,
        target_model,
        requested_model,
        status,
        dur,
        Some(dur),
        "non_stream",
        usage,
        None,
        failure_cause,
    );
    let mut out = EndpointResponse::text(status, "application/json", bytes);
    copy_passthrough_headers(&mut out, &upstream_headers);
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_responses_usage(
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    req: &EndpointRequest,
    provider: &EndpointProvider,
    target_model: &str,
    requested_model: &str,
    status: u16,
    duration_ms: u64,
    first_output_ms: Option<u64>,
    close_reason: &str,
    usage: Option<UsageTotals>,
    error_code: Option<&str>,
    failure_cause: Option<&str>,
) {
    let record = UsageRecord {
        request_id: req.caller.request_id.clone(),
        protocol: EndpointProtocol::Responses,
        provider: provider.id.clone(),
        model: target_model.to_owned(),
        requested_model: requested_model.to_owned(),
        status,
        duration_ms,
        first_output_ms,
        close_reason: close_reason.to_owned(),
        physical_sends: 1,
        usage,
        error_code: error_code.map(str::to_owned),
        failure_cause: failure_cause.map(str::to_owned),
        recovery_kinds: Vec::new(),
    };
    if usage_guard.commit_once(record.clone()) {
        diagnostics.record_usage_metric(&record);
    }
}
