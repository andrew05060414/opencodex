//! P14-37: `GET /v1/models` & `POST /v1/embeddings` endpoint handlers.
//!
//! - `GET /v1/models` reads strictly from `EndpointConfig` + cached `ModelCatalogSnapshot`
//!   (ZERO outbound upstream catalog fetches — P16-27b owns refresh). When live providers
//!   lack a cached snapshot, explicitly signals partial (`pending: ["models"]`) rather than
//!   returning an empty 200 success.
//! - `POST /v1/embeddings` enforces strict field/input whitelists, concurrency buffer caps,
//!   URL sanitization, manual redirects, fatal UTF-8 checks, and single-owner usage logging.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use serde_json::{Value, json};

use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::embeddings_parse::{
    EMBEDDING_RESPONSE_MAX_BYTES, extract_embeddings_usage, parse_embeddings_body,
    resolve_embedding_target,
};
pub use crate::endpoints::embeddings_parse::{EmbeddingBufferGate, openai_embeddings_url};
use crate::endpoints::stream_util::{
    CollectFail, collect_bounded_bytes, elapsed_ms, safe_error_message,
};
use crate::endpoints::types::{
    CachedModelRow, Clock, EndpointConfig, EndpointProtocol, EndpointProvider, EndpointRequest,
    EndpointResponse, ModelCatalogProvider, TransportError, UpstreamRequest, UpstreamTransport,
    UsageCommitGuard, UsageRecord,
};
use crate::secret::SecretString;
use crate::state::UsageTotals;

const OPENCODEX_API_TYPES: [&str; 3] = ["chat_completions", "responses", "anthropic_messages"];

/// `GET /v1/models` strictly from config + cached catalog snapshot (ZERO outbound fetches).
pub fn handle_get_models(
    req: &EndpointRequest,
    config: &EndpointConfig,
    catalog: &dyn ModelCatalogProvider,
) -> EndpointResponse {
    if !req.method.eq_ignore_ascii_case("GET") {
        return models_error(
            405,
            "invalid_request_error",
            "method_not_allowed",
            "method not allowed",
        )
        .with_header("allow", "GET");
    }
    let snapshot = catalog.snapshot();
    let cached_set: BTreeSet<&str> = snapshot
        .cached_providers
        .iter()
        .map(String::as_str)
        .collect();
    let cached_by_id: BTreeMap<String, &CachedModelRow> = snapshot
        .rows
        .iter()
        .map(|row| (format!("{}/{}", row.provider, row.id), row))
        .collect();
    let mut pending_providers = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut data: Vec<Value> = Vec::new();

    for (provider_id, provider) in &config.providers {
        if provider.disabled {
            continue;
        }
        if provider.live_models && !cached_set.contains(provider_id.as_str()) {
            pending_providers.push(provider_id.clone());
        }
        let embed_set: BTreeSet<&str> = provider
            .embedding_models
            .iter()
            .map(String::as_str)
            .collect();
        for model_id in &provider.models {
            if embed_set.contains(model_id.as_str()) {
                continue;
            }
            let public_id = format!("{provider_id}/{model_id}");
            if !req.caller.allows_model(&public_id)
                || config.resolve_provider_model(&public_id).is_none()
            {
                continue;
            }
            if seen_ids.insert(public_id.clone()) {
                let meta = cached_by_id.get(&public_id).copied();
                data.push(build_model_row(&public_id, provider_id, meta));
            }
        }
    }

    for row in &snapshot.rows {
        let Some(provider) = config.providers.get(&row.provider) else {
            continue;
        };
        if provider.disabled || provider.embedding_models.iter().any(|e| e == &row.id) {
            continue;
        }
        let public_id = format!("{}/{}", row.provider, row.id);
        if !req.caller.allows_model(&public_id)
            || config.resolve_provider_model(&public_id).is_none()
        {
            continue;
        }
        if seen_ids.insert(public_id.clone()) {
            data.push(build_model_row(&public_id, &row.provider, Some(row)));
        }
    }

    let is_partial = !pending_providers.is_empty();
    if is_partial && data.is_empty() {
        return EndpointResponse::json(
            503,
            &json!({
                "object": "list",
                "data": [],
                "partial": true,
                "pending": ["models"],
                "pendingProviders": pending_providers,
            }),
        )
        .with_header("retry-after", "1")
        .with_header("x-opencodex-catalog-pending", "models");
    }

    let mut body = json!({ "object": "list", "data": data });
    if is_partial && let Some(obj) = body.as_object_mut() {
        obj.insert("partial".to_owned(), json!(true));
        obj.insert("pending".to_owned(), json!(["models"]));
        obj.insert("pendingProviders".to_owned(), json!(pending_providers));
    }
    let mut resp = EndpointResponse::json(200, &body);
    if is_partial {
        resp = resp.with_header("x-opencodex-catalog-pending", "models");
    }
    resp
}

fn build_model_row(public_id: &str, provider_id: &str, cached: Option<&CachedModelRow>) -> Value {
    let owned_by = cached
        .and_then(|r| r.owned_by.as_deref())
        .unwrap_or(provider_id);
    let mut caps = serde_json::Map::new();
    caps.insert("output_modalities".to_owned(), json!(["text"]));
    caps.insert("supports_tool_use".to_owned(), json!(true));
    caps.insert("supports_streaming".to_owned(), json!(true));

    let mut row = serde_json::Map::new();
    row.insert("id".to_owned(), json!(public_id));
    row.insert("object".to_owned(), json!("model"));
    row.insert("created".to_owned(), json!(0));
    row.insert("owned_by".to_owned(), json!(owned_by));
    row.insert("api_types".to_owned(), json!(OPENCODEX_API_TYPES));

    if let Some(meta) = cached {
        if let Some(cw) = meta.context_window.filter(|n| *n > 0) {
            caps.insert("context_length".to_owned(), json!(cw));
            row.insert("context_window".to_owned(), json!(cw));
            row.insert("context_length".to_owned(), json!(cw));
        }
        if let Some(mi) = meta.max_input_tokens.filter(|n| *n > 0) {
            caps.insert("max_input_tokens".to_owned(), json!(mi));
            row.insert("max_input_tokens".to_owned(), json!(mi));
        }
        if let Some(mo) = meta.max_output_tokens.filter(|n| *n > 0) {
            caps.insert("max_output_tokens".to_owned(), json!(mo));
            row.insert("max_output_tokens".to_owned(), json!(mo));
        }
        if !meta.input_modalities.is_empty() {
            let vision = meta.input_modalities.iter().any(|m| m == "image");
            caps.insert("input_modalities".to_owned(), json!(meta.input_modalities));
            caps.insert("supports_vision".to_owned(), json!(vision));
        }
        if !meta.reasoning_efforts.is_empty() {
            let default_effort = meta
                .default_reasoning_effort
                .as_deref()
                .filter(|d| meta.reasoning_efforts.iter().any(|e| e == d))
                .unwrap_or(&meta.reasoning_efforts[0]);
            caps.insert("supports_reasoning".to_owned(), json!(true));
            caps.insert("reasoning_effort".to_owned(), json!(meta.reasoning_efforts));
            row.insert("supports_reasoning_effort".to_owned(), json!(true));
            row.insert("reasoning_effort".to_owned(), json!(default_effort));
            let options: Vec<Value> = meta
                .reasoning_efforts
                .iter()
                .map(|effort| {
                    let label = capitalize_effort(effort);
                    if effort == default_effort {
                        json!({ "value": effort, "label": label, "default": true })
                    } else {
                        json!({ "value": effort, "label": label })
                    }
                })
                .collect();
            row.insert("reasoning_efforts".to_owned(), Value::Array(options));
        }
    }
    row.insert("capabilities".to_owned(), Value::Object(caps));
    Value::Object(row)
}

fn capitalize_effort(effort: &str) -> String {
    let mut chars = effort.chars();
    match chars.next() {
        Some(first) => format!("{}{} Effort", first.to_ascii_uppercase(), chars.as_str()),
        None => "Effort".to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_post_embeddings(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    buffer_gate: &EmbeddingBufferGate,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    clock: &dyn Clock,
) -> EndpointResponse {
    let start_ms = clock.now_ms();
    if req.caller.auth_via_x_api_key {
        return models_error(
            401,
            "authentication_error",
            "authentication_error",
            "opencodex API key required",
        );
    }
    if config.draining {
        return models_error(
            503,
            "server_draining",
            "server_draining",
            "Server is shutting down",
        );
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return models_error(
            413,
            "invalid_request_error",
            "inbound_body_too_large",
            "The request body exceeds the configured limit.",
        );
    }
    let body_val: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => {
            return models_error(
                400,
                "invalid_request_error",
                "invalid_request_error",
                "The embeddings request body is invalid.",
            );
        }
    };
    let Some(parsed) = parse_embeddings_body(&body_val) else {
        return models_error(
            400,
            "invalid_request_error",
            "invalid_request_error",
            "The embeddings request body is invalid.",
        );
    };
    if !req.caller.allows_model(&parsed.model) {
        return models_error(
            403,
            "permission_error",
            "model_not_allowed",
            "Requested model is not permitted for this API key",
        );
    }

    let (provider, target_model) = match resolve_embedding_target(config, &parsed.model) {
        Ok(pair) => pair,
        Err(404) => {
            return models_error(
                404,
                "model_not_found",
                "model_not_found",
                "No embedding model matches this request.",
            );
        }
        Err(_) => {
            return models_error(
                400,
                "invalid_request_error",
                "invalid_request_error",
                "This provider cannot serve embeddings.",
            );
        }
    };

    let Some(_permit) = buffer_gate.try_acquire() else {
        return models_error(
            503,
            "server_busy",
            "server_busy",
            "Embedding response capacity reached.",
        )
        .with_header("retry-after", "1");
    };

    let Some(api_key) = provider
        .api_key
        .as_ref()
        .and_then(SecretString::trim_non_empty)
    else {
        return models_error(
            400,
            "invalid_request_error",
            "invalid_request_error",
            "The embedding provider has no API key.",
        );
    };
    let Ok(url) = openai_embeddings_url(&provider.base_url) else {
        return models_error(
            400,
            "invalid_request_error",
            "invalid_request_error",
            "The embedding provider destination is not allowed.",
        );
    };

    let mut wire = serde_json::Map::new();
    wire.insert("model".to_owned(), json!(target_model));
    wire.insert("input".to_owned(), parsed.input);
    if let Some(dim) = parsed.dimensions {
        wire.insert("dimensions".to_owned(), json!(dim));
    }
    if let Some(fmt) = parsed.encoding_format {
        wire.insert("encoding_format".to_owned(), json!(fmt));
    }
    if let Some(user) = parsed.user {
        wire.insert("user".to_owned(), json!(user));
    }

    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers.insert("authorization".to_owned(), format!("Bearer {api_key}"));

    let upstream_req = UpstreamRequest {
        provider_id: provider.id.clone(),
        url,
        method: "POST".to_owned(),
        headers,
        body: Bytes::from(Value::Object(wire).to_string()),
        stream: false,
        follow_redirects: false,
    };

    let upstream = match transport
        .send(upstream_req, req.caller.cancel.clone())
        .await
    {
        Ok(resp) => resp,
        Err(TransportError::Cancelled) => {
            commit_embed_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &parsed.model,
                499,
                elapsed_ms(start_ms, clock),
                "client_cancel",
                None,
                Some("client-cancelled"),
            );
            return models_error(
                499,
                "client_cancelled",
                "client_cancelled",
                "Client cancelled request",
            );
        }
        Err(_) => {
            commit_embed_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &parsed.model,
                502,
                elapsed_ms(start_ms, clock),
                "non_stream",
                None,
                Some("transport-unsent"),
            );
            return models_error(
                502,
                "upstream_error",
                "upstream_error",
                "The embedding provider returned an error.",
            );
        }
    };

    if !(200..300).contains(&upstream.status) {
        commit_embed_usage(
            usage_guard,
            diagnostics,
            req,
            provider,
            &target_model,
            &parsed.model,
            502,
            elapsed_ms(start_ms, clock),
            "non_stream",
            None,
            Some("upstream-declined"),
        );
        return models_error(
            502,
            "upstream_error",
            "upstream_error",
            "The embedding provider returned an error.",
        );
    }

    let bytes = match collect_bounded_bytes(
        upstream.body,
        EMBEDDING_RESPONSE_MAX_BYTES,
        &req.caller.cancel,
    )
    .await
    {
        Ok(b) => b,
        Err(CollectFail::Cancelled) => {
            commit_embed_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &parsed.model,
                499,
                elapsed_ms(start_ms, clock),
                "client_cancel",
                None,
                Some("client-cancelled"),
            );
            return models_error(
                499,
                "client_cancelled",
                "client_cancelled",
                "Client cancelled request",
            );
        }
        Err(CollectFail::Other(_)) => {
            commit_embed_usage(
                usage_guard,
                diagnostics,
                req,
                provider,
                &target_model,
                &parsed.model,
                502,
                elapsed_ms(start_ms, clock),
                "non_stream",
                None,
                Some("upstream-fault"),
            );
            return models_error(
                502,
                "upstream_error",
                "upstream_error",
                "The embedding provider returned an error.",
            );
        }
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        commit_embed_usage(
            usage_guard,
            diagnostics,
            req,
            provider,
            &target_model,
            &parsed.model,
            502,
            elapsed_ms(start_ms, clock),
            "non_stream",
            None,
            Some("upstream-fault"),
        );
        return models_error(
            502,
            "upstream_error",
            "upstream_error",
            "The embedding provider returned an error.",
        );
    };
    let Ok(payload) = serde_json::from_str::<Value>(text) else {
        commit_embed_usage(
            usage_guard,
            diagnostics,
            req,
            provider,
            &target_model,
            &parsed.model,
            502,
            elapsed_ms(start_ms, clock),
            "non_stream",
            None,
            Some("upstream-fault"),
        );
        return models_error(
            502,
            "upstream_error",
            "upstream_error",
            "The embedding provider returned an error.",
        );
    };
    let usage = extract_embeddings_usage(&payload);
    commit_embed_usage(
        usage_guard,
        diagnostics,
        req,
        provider,
        &target_model,
        &parsed.model,
        upstream.status,
        elapsed_ms(start_ms, clock),
        "non_stream",
        usage,
        None,
    );
    EndpointResponse::text(upstream.status, "application/json", bytes)
}

fn models_error(status: u16, err_type: &str, code: &str, message: &str) -> EndpointResponse {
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

#[allow(clippy::too_many_arguments)]
fn commit_embed_usage(
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    req: &EndpointRequest,
    provider: &EndpointProvider,
    target_model: &str,
    requested_model: &str,
    status: u16,
    duration_ms: u64,
    close_reason: &str,
    usage: Option<UsageTotals>,
    failure_cause: Option<&str>,
) {
    let record = UsageRecord {
        request_id: req.caller.request_id.clone(),
        protocol: EndpointProtocol::Unknown,
        provider: provider.id.clone(),
        model: target_model.to_owned(),
        requested_model: requested_model.to_owned(),
        status,
        duration_ms,
        first_output_ms: (200..300).contains(&status).then_some(duration_ms),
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
