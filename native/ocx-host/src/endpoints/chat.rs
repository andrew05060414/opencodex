//! P14-35: `POST /v1/chat/completions` endpoint handler.
//!
//! Native EditPlan lane + translated IR lane, chat-native spend & workflow ceiling
//! accounting (exactly 1 usage record per turn), SSE stall & lenient finish, and
//! scoped reasoning extraction.

use std::collections::{BTreeMap, HashSet};

use bytes::Bytes;
use serde_json::Value;

use crate::endpoints::chat_sse::relay_chat_sse;
pub use crate::endpoints::chat_support::{
    ReasoningReplayCache, apply_native_chat_edit_plan, chat_error, usage_from_chat_json,
};
pub(crate) use crate::endpoints::chat_support::{commit_chat_usage, relay_chat_json};
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::stream_util::{
    WorkflowSendTracker, elapsed_ms, estimate_tokens_local, sanitize_retry_after,
};
use crate::endpoints::types::{
    Clock, EndpointCodec, EndpointConfig, EndpointProvider, EndpointRequest, EndpointResponse,
    ProviderAdapterKind, ProviderAuthKind, TransportError, UpstreamRequest, UpstreamTransport,
    UsageCommitGuard,
};
use crate::secret::SecretString;

fn extract_declared_tools(payload: &Value) -> (bool, HashSet<String>) {
    let Some(tools) = payload.get("tools").and_then(Value::as_array) else {
        return (false, HashSet::new());
    };
    let mut names = HashSet::new();
    for tool in tools {
        if let Some(name) = tool
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    (tools.is_empty(), names)
}

fn reasoning_scope_id(
    req: &EndpointRequest,
    provider: &EndpointProvider,
    target_model: &str,
    cache: &ReasoningReplayCache,
) -> Option<String> {
    let thread = req
        .header("thread-id")
        .or_else(|| req.header("session-id"))
        .or(req.caller.thread_id.as_deref())?;
    cache.derive_scope_id(
        req.caller.api_key_presented.as_ref(),
        req.caller.is_loopback,
        thread,
        &provider.id,
        &provider.base_url,
        target_model,
        provider.api_key.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_chat_completions(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    let start_ms = clock.now_ms();
    if config.draining {
        return chat_error(
            503,
            "server_error",
            Some("server_draining"),
            "Server is shutting down",
        );
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return chat_error(
            413,
            "request_too_large",
            Some("inbound_body_too_large"),
            "The request body exceeds the configured limit",
        );
    }
    let payload: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return chat_error(
                400,
                "invalid_request_error",
                Some("invalid_json"),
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
            return chat_error(
                400,
                "invalid_request_error",
                Some("missing_required_parameter"),
                "Missing required 'model' field",
            );
        }
    };
    if !req.caller.allows_model(&requested_model) {
        return chat_error(
            403,
            "permission_error",
            Some("model_not_allowed"),
            "Requested model is not permitted for this API key",
        );
    }
    let Some((provider, target_model)) = config.resolve_provider_model(&requested_model) else {
        return chat_error(
            404,
            "invalid_request_error",
            Some("model_not_found"),
            "No configured route matches the requested model",
        );
    };
    if provider.auth_kind == ProviderAuthKind::OAuth {
        return chat_error(
            501,
            "invalid_request_error",
            Some("oauth_deferred_phase_15"),
            "OAuth provider accounts are deferred to Phase 15",
        );
    }

    if let Some(max_pool) = config.max_pool_tokens
        && estimate_tokens_local(&payload) > max_pool
    {
        commit_chat_usage(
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
            0,
            None,
            Some("rate_limit_exceeded"),
            Some("quota-exhausted"),
        );
        return chat_error(
            429,
            "rate_limit_error",
            Some("rate_limit_exceeded"),
            "Configured spend pool ceiling reached; no provider was contacted",
        )
        .with_header("x-opencodex-local-refusal", "workflow_spend_exhausted");
    }

    let workflow_key = req
        .header("x-codex-parent-thread-id")
        .or(req.caller.thread_id.as_deref())
        .unwrap_or(&req.caller.request_id);
    let stream_requested = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let native_edit_plan = provider.adapter == ProviderAdapterKind::OpenAiChat;
    let outbound_value = if native_edit_plan {
        apply_native_chat_edit_plan(&payload, &target_model, stream_requested)
    } else {
        let canonical = match codec.decode_inbound(&payload) {
            Ok(c) => c,
            Err(msg) => {
                return chat_error(400, "invalid_request_error", Some("invalid_request"), &msg);
            }
        };
        codec.encode_outbound(&canonical, &target_model)
    };
    let (empty_tool_catalog, declared_tools) = extract_declared_tools(&payload);
    let scope_id = provider
        .preserve_reasoning
        .then(|| reasoning_scope_id(req, provider, &target_model, reasoning_cache))
        .flatten();

    let max_attempts = provider.max_retries.saturating_add(1).max(1);
    let mut sends_used = 0u32;
    let mut last_status = 502u16;
    let mut last_retry_after: Option<String> = None;

    for attempt in 0..max_attempts {
        if workflow
            .try_consume(workflow_key, config.max_workflow_sends)
            .is_err()
        {
            let msg = if sends_used == 0 {
                "Workflow physical send ceiling reached; no provider was contacted"
            } else {
                "Workflow physical send ceiling reached; no additional provider request was sent"
            };
            commit_chat_usage(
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
                sends_used,
                None,
                Some("rate_limit_exceeded"),
                Some("local-refusal"),
            );
            return chat_error(429, "rate_limit_error", Some("rate_limit_exceeded"), msg)
                .with_header("x-opencodex-local-refusal", "workflow_sends_exhausted");
        }
        sends_used = sends_used.saturating_add(1);

        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), "application/json".to_owned());
        if let Some(key) = provider
            .api_key
            .as_ref()
            .and_then(SecretString::trim_non_empty)
        {
            headers.insert("authorization".to_owned(), format!("Bearer {key}"));
        }
        let base = provider.base_url.trim_end_matches('/');
        let upstream_req = UpstreamRequest {
            provider_id: provider.id.clone(),
            url: format!("{base}/chat/completions"),
            method: "POST".to_owned(),
            headers,
            body: Bytes::from(outbound_value.to_string()),
            stream: stream_requested,
            follow_redirects: false,
        };

        let upstream = match transport
            .send(upstream_req, req.caller.cancel.clone())
            .await
        {
            Ok(resp) => resp,
            Err(TransportError::Cancelled) => {
                commit_chat_usage(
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
                    sends_used,
                    None,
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
            Err(TransportError::HeaderTimeout(_) | TransportError::Connect(_)) => {
                last_status = 502;
                if attempt + 1 < max_attempts {
                    continue;
                }
                break;
            }
        };

        if upstream.status == 429 && upstream.header("x-should-retry") == Some("false") {
            commit_chat_usage(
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
                sends_used,
                None,
                Some("upstream_reset_replay_refused"),
                Some("rate-limit"),
            );
            return chat_error(
                429,
                "upstream_error",
                Some("upstream_reset_replay_refused"),
                "Upstream refused replay for this turn",
            )
            .with_header("x-should-retry", "false");
        }

        if upstream.status >= 500 && attempt + 1 < max_attempts {
            last_status = upstream.status;
            last_retry_after = sanitize_retry_after(upstream.header("retry-after"));
            continue;
        }

        if !(200..300).contains(&upstream.status) {
            let retry_after = sanitize_retry_after(upstream.header("retry-after"));
            commit_chat_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &requested_model,
                upstream.status,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                sends_used,
                None,
                Some("upstream_error"),
                Some("upstream-declined"),
            );
            let mut resp = chat_error(
                upstream.status,
                "upstream_error",
                Some("upstream_error"),
                "Upstream provider returned an error",
            );
            if let Some(ra) = retry_after {
                resp = resp.with_header("retry-after", ra);
            }
            return resp;
        }

        let resp = if upstream.is_event_stream() {
            relay_chat_sse(
                upstream.body,
                provider,
                req,
                &target_model,
                &requested_model,
                sends_used,
                start_ms,
                empty_tool_catalog,
                &declared_tools,
                scope_id.as_deref(),
                reasoning_cache,
                usage_guard,
                diagnostics,
                clock,
            )
            .await
        } else {
            relay_chat_json(
                upstream.body,
                provider,
                req,
                &target_model,
                &requested_model,
                stream_requested,
                sends_used,
                start_ms,
                empty_tool_catalog,
                &declared_tools,
                scope_id.as_deref(),
                reasoning_cache,
                usage_guard,
                diagnostics,
                clock,
            )
            .await
        };
        return resp.with_header(
            "x-opencodex-lane",
            if native_edit_plan {
                "native-edit-plan"
            } else {
                "translated"
            },
        );
    }

    commit_chat_usage(
        usage_guard,
        diagnostics,
        req,
        provider,
        &target_model,
        &requested_model,
        last_status,
        elapsed_ms(start_ms, clock),
        None,
        "non_stream",
        sends_used,
        None,
        Some("upstream_error"),
        Some("upstream-fault"),
    );
    let mut resp = chat_error(
        last_status,
        "server_error",
        Some("transport_failed"),
        "Upstream chat provider request failed",
    );
    if let Some(ra) = last_retry_after {
        resp = resp.with_header("retry-after", ra);
    }
    resp
}
