//! P14-36: `POST /v1/messages` & `POST /v1/messages/count_tokens` endpoint handler.
//!
//! Enforces Anthropic error envelopes, SSE ping keepalives, managed-key vs caller-credential
//! native passthrough (with OAuth explicitly deferred to Phase 15), tool guards, and
//! single-owner usage emission via `UsageCommitGuard`.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::endpoints::diagnostics::DataPlaneDiagnostics;
pub use crate::endpoints::messages_settle::anthropic_error;
pub(crate) use crate::endpoints::messages_settle::{
    commit_messages_usage, settle_messages_upstream,
};
pub use crate::endpoints::messages_sse::{declared_messages_tools, extract_anthropic_usage};
use crate::endpoints::stream_util::{elapsed_ms, estimate_tokens_local};
use crate::endpoints::types::{
    Clock, EndpointCodec, EndpointConfig, EndpointRequest, EndpointResponse, ProviderAdapterKind,
    ProviderAuthKind, TransportError, UpstreamRequest, UpstreamTransport, UsageCommitGuard,
};
use crate::secret::SecretString;

const PASSTHROUGH_STRIP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "host",
    "content-length",
    "content-encoding",
    "accept-encoding",
    "x-opencodex-api-key",
    "origin",
];

fn single_credential_token<'a>(header_name: &str, value: Option<&'a str>) -> Option<&'a str> {
    let raw = value?.trim();
    if raw.is_empty() || raw.contains(',') {
        return None;
    }
    if header_name.eq_ignore_ascii_case("authorization") {
        let rest = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))?;
        let tok = rest.trim();
        (!tok.is_empty()).then_some(tok)
    } else {
        Some(raw)
    }
}

/// True when caller supplied a genuine `sk-ant-*` credential that is NOT a proxy admission secret.
pub fn wants_caller_native_passthrough(
    req: &EndpointRequest,
    config: &EndpointConfig,
    model: &str,
) -> bool {
    if !config.anthropic_native_passthrough {
        return false;
    }
    let lower = model.to_ascii_lowercase();
    if !lower.starts_with("claude") && !lower.starts_with("anthropic") {
        return false;
    }
    let bearer = single_credential_token("authorization", req.header("authorization"));
    let api_key = single_credential_token("x-api-key", req.header("x-api-key"));
    let valid_cred =
        |tok: &str| tok.starts_with("sk-ant-") && !config.is_proxy_admission_secret(tok);
    bearer.is_some_and(valid_cred) || api_key.is_some_and(valid_cred)
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_messages(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let is_count_tokens = req.path == "/v1/messages/count_tokens";
    let start_ms = clock.now_ms();
    if !is_count_tokens && config.draining {
        return anthropic_error(503, "overloaded_error", "Server is shutting down");
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return anthropic_error(
            413,
            "request_too_large",
            "Request body exceeds the configured limit",
        );
    }
    let payload: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return anthropic_error(
                400,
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
        None => return anthropic_error(400, "invalid_request_error", "model is required"),
    };
    if !req.caller.allows_model(&requested_model) {
        return anthropic_error(
            403,
            "permission_error",
            "Requested model is not permitted for this API key",
        );
    }

    let endpoint_label = if is_count_tokens {
        "count_tokens"
    } else {
        "messages"
    };
    diagnostics.capture_claude_inbound(
        endpoint_label,
        &payload,
        Some(&requested_model),
        req.header("anthropic-beta"),
        start_ms,
    );

    if wants_caller_native_passthrough(req, config, &requested_model) {
        return run_caller_passthrough(
            req,
            config,
            transport,
            &payload,
            &requested_model,
            is_count_tokens,
            start_ms,
            usage_guard,
            diagnostics,
            clock,
        )
        .await;
    }

    let Some((provider, target_model)) = config.resolve_provider_model(&requested_model) else {
        return anthropic_error(
            404,
            "not_found_error",
            "No configured route matches the requested model",
        );
    };
    if provider.auth_kind == ProviderAuthKind::OAuth {
        return anthropic_error(
            501,
            "invalid_request_error",
            "OAuth accounts for /v1/messages are explicitly deferred to Phase 15",
        );
    }
    if is_count_tokens {
        let tokens = estimate_tokens_local(&payload);
        return EndpointResponse::json(200, &json!({ "input_tokens": tokens }));
    }

    let stream_requested = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (explicit_empty_tools, declared_tools) = declared_messages_tools(&payload);

    let (upstream_url, upstream_body, lane) =
        if provider.adapter == ProviderAdapterKind::AnthropicMessages {
            let mut rewritten = payload.clone();
            if let Some(obj) = rewritten.as_object_mut() {
                obj.insert("model".to_owned(), json!(target_model));
            }
            let base = provider.base_url.trim_end_matches('/');
            (
                format!("{base}/v1/messages"),
                Bytes::from(rewritten.to_string()),
                "managed-native",
            )
        } else {
            let canonical = match codec.decode_inbound(&payload) {
                Ok(c) => c,
                Err(msg) => return anthropic_error(400, "invalid_request_error", &msg),
            };
            let encoded = codec.encode_outbound(&canonical, &target_model);
            let base = provider.base_url.trim_end_matches('/');
            (
                format!("{base}/chat/completions"),
                Bytes::from(encoded.to_string()),
                "managed-translated",
            )
        };

    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers.insert(
        "anthropic-version".to_owned(),
        req.header("anthropic-version")
            .unwrap_or("2023-06-01")
            .to_owned(),
    );
    if let Some(key) = provider
        .api_key
        .as_ref()
        .and_then(SecretString::trim_non_empty)
    {
        if provider.adapter == ProviderAdapterKind::AnthropicMessages {
            headers.insert("x-api-key".to_owned(), key.to_owned());
        } else {
            headers.insert("authorization".to_owned(), format!("Bearer {key}"));
        }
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
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                &provider.id,
                &target_model,
                &requested_model,
                499,
                elapsed_ms(start_ms, clock),
                None,
                "client_cancel",
                None,
                Some("client-cancelled"),
            );
            return anthropic_error(499, "api_error", "client closed request");
        }
        Err(TransportError::HeaderTimeout(_)) => {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                &provider.id,
                &target_model,
                &requested_model,
                504,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("transport-ambiguous"),
            );
            return anthropic_error(
                504,
                "timeout_error",
                "upstream timed out waiting for response headers",
            );
        }
        Err(TransportError::Connect(err)) => {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                &provider.id,
                &target_model,
                &requested_model,
                502,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("transport-unsent"),
            );
            return anthropic_error(502, "api_error", &err);
        }
    };

    let stall = provider
        .stall_timeout_sec
        .filter(|s| *s > 0)
        .map(Duration::from_secs);
    settle_messages_upstream(
        upstream.status,
        upstream.headers,
        upstream.body,
        &provider.id,
        &target_model,
        &requested_model,
        req,
        start_ms,
        stall,
        explicit_empty_tools,
        &declared_tools,
        usage_guard,
        diagnostics,
        clock,
    )
    .await
    .with_header("x-opencodex-lane", lane)
}

#[allow(clippy::too_many_arguments)]
async fn run_caller_passthrough(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    payload: &Value,
    requested_model: &str,
    is_count_tokens: bool,
    start_ms: i64,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let mut headers = BTreeMap::new();
    for (k, v) in &req.headers {
        let lower = k.to_ascii_lowercase();
        if PASSTHROUGH_STRIP_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if lower == "authorization" || lower == "x-api-key" {
            // Fail closed: strip any malformed, comma-joined, non-Bearer, or proxy-secret credential.
            let Some(tok) = single_credential_token(&lower, Some(v.as_str())) else {
                continue;
            };
            if config.is_proxy_admission_secret(tok) {
                continue;
            }
        }
        headers.insert(lower, v.clone());
    }
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let base = config.anthropic_base_url.trim_end_matches('/');
    let upstream_req = UpstreamRequest {
        provider_id: "anthropic-native".to_owned(),
        url: format!("{base}{}", req.path),
        method: "POST".to_owned(),
        headers,
        body: Bytes::from(payload.to_string()),
        stream: !is_count_tokens
            && payload
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        follow_redirects: false,
    };
    let upstream = match transport
        .send(upstream_req, req.caller.cancel.clone())
        .await
    {
        Ok(resp) => resp,
        Err(TransportError::Cancelled) => {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                "anthropic-native",
                requested_model,
                requested_model,
                499,
                elapsed_ms(start_ms, clock),
                None,
                "client_cancel",
                None,
                Some("client-cancelled"),
            );
            return anthropic_error(
                499,
                "api_error",
                "client closed request during anthropic passthrough",
            );
        }
        Err(TransportError::HeaderTimeout(_)) => {
            let status = if is_count_tokens { 504 } else { 429 };
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                "anthropic-native",
                requested_model,
                requested_model,
                status,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("transport-ambiguous"),
            );
            return anthropic_error(
                status,
                if is_count_tokens {
                    "timeout_error"
                } else {
                    "rate_limit_error"
                },
                "anthropic passthrough timed out waiting for response headers",
            );
        }
        Err(TransportError::Connect(_)) => {
            commit_messages_usage(
                usage_guard,
                diagnostics,
                req,
                "anthropic-native",
                requested_model,
                requested_model,
                502,
                elapsed_ms(start_ms, clock),
                None,
                "non_stream",
                None,
                Some("transport-unsent"),
            );
            return anthropic_error(
                502,
                "api_error",
                "anthropic passthrough failed: upstream connection error",
            );
        }
    };
    let (explicit_empty_tools, declared_tools) = declared_messages_tools(payload);
    settle_messages_upstream(
        upstream.status,
        upstream.headers,
        upstream.body,
        "anthropic-native",
        requested_model,
        requested_model,
        req,
        start_ms,
        None,
        !is_count_tokens && explicit_empty_tools,
        &declared_tools,
        usage_guard,
        diagnostics,
        clock,
    )
    .await
    .with_header("x-opencodex-lane", "caller-native-passthrough")
}
