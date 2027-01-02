//! P14-39: Exact 5 Ollama data-plane routes under `/api/*`:
//! - `GET /api/version`
//! - `GET /api/tags`
//! - `POST /api/show`
//! - `POST /api/chat`
//! - `POST /api/generate`
//!
//! ALL other `/api/*` paths return `None` from `match_ollama_path` so they route cleanly
//! to the management router without interference.

use std::collections::BTreeSet;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::endpoints::chat::{ReasoningReplayCache, handle_chat_completions};
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::stream_util::{
    WorkflowSendTracker, safe_error_message, sanitize_retry_after,
};
use crate::endpoints::types::{
    Clock, EndpointCodec, EndpointConfig, EndpointRequest, EndpointResponse, ModelCatalogProvider,
    UpstreamTransport, UsageCommitGuard,
};

const OLLAMA_SHOW_MAX_BYTES: usize = 64 * 1024;
const ALLOWED_CHAT_FIELDS: &[&str] = &[
    "model", "messages", "stream", "tools", "format", "options", "think",
];
const ALLOWED_GENERATE_FIELDS: &[&str] = &[
    "model", "prompt", "system", "stream", "format", "options", "think", "images",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OllamaRouteKind {
    Version,
    Tags,
    Show,
    Chat,
    Generate,
}

impl OllamaRouteKind {
    pub fn expected_method(self) -> &'static str {
        match self {
            Self::Version | Self::Tags => "GET",
            Self::Show | Self::Chat | Self::Generate => "POST",
        }
    }
}

/// Match ONLY the 5 exact Ollama data-plane `/api/*` paths.
pub fn match_ollama_path(pathname: &str) -> Option<OllamaRouteKind> {
    match pathname {
        "/api/version" => Some(OllamaRouteKind::Version),
        "/api/tags" => Some(OllamaRouteKind::Tags),
        "/api/show" => Some(OllamaRouteKind::Show),
        "/api/chat" => Some(OllamaRouteKind::Chat),
        "/api/generate" => Some(OllamaRouteKind::Generate),
        _ => None,
    }
}

pub fn ollama_error(status: u16, message: &str, retry_after: Option<&str>) -> EndpointResponse {
    let mut resp = EndpointResponse::json(status, &json!({ "error": safe_error_message(message) }));
    if let Some(ra) = sanitize_retry_after(retry_after) {
        resp = resp.with_header("retry-after", ra);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_ollama_route(
    kind: OllamaRouteKind,
    req: &EndpointRequest,
    config: &EndpointConfig,
    catalog: &dyn ModelCatalogProvider,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    let expected = kind.expected_method();
    if !req.method.eq_ignore_ascii_case(expected) {
        return ollama_error(405, &format!("method {} not allowed", req.method), None)
            .with_header("allow", expected);
    }
    match kind {
        OllamaRouteKind::Version => {
            EndpointResponse::json(200, &json!({ "version": config.version }))
        }
        OllamaRouteKind::Tags => handle_ollama_tags(req, config, catalog),
        OllamaRouteKind::Show => handle_ollama_show(req, config),
        OllamaRouteKind::Chat | OllamaRouteKind::Generate => {
            handle_ollama_generation(
                kind,
                req,
                config,
                transport,
                codec,
                usage_guard,
                diagnostics,
                workflow,
                reasoning_cache,
                clock,
            )
            .await
        }
    }
}

fn handle_ollama_tags(
    req: &EndpointRequest,
    config: &EndpointConfig,
    catalog: &dyn ModelCatalogProvider,
) -> EndpointResponse {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for (pid, provider) in &config.providers {
        if provider.disabled {
            continue;
        }
        for mid in &provider.models {
            if provider.embedding_models.iter().any(|e| e == mid) {
                continue;
            }
            let selector = format!("{pid}/{mid}");
            if req.caller.allows_model(&selector) && seen.insert(selector.clone()) {
                models.push(json!({ "name": selector, "model": selector }));
            }
        }
    }
    for row in catalog.snapshot().rows {
        let Some(provider) = config.providers.get(&row.provider) else {
            continue;
        };
        if provider.disabled || provider.embedding_models.iter().any(|e| e == &row.id) {
            continue;
        }
        let selector = format!("{}/{}", row.provider, row.id);
        if req.caller.allows_model(&selector) && seen.insert(selector.clone()) {
            models.push(json!({ "name": selector, "model": selector }));
        }
    }
    EndpointResponse::json(200, &json!({ "models": models }))
}

fn handle_ollama_show(req: &EndpointRequest, config: &EndpointConfig) -> EndpointResponse {
    if req.body.len() > OLLAMA_SHOW_MAX_BYTES {
        return ollama_error(413, "invalid request body", None);
    }
    let body: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) => v,
        Err(_) => return ollama_error(400, "invalid request body", None),
    };
    let Some(obj) = body.as_object() else {
        return ollama_error(400, "model is required", None);
    };
    if obj.keys().any(|k| k != "model" && k != "verbose") {
        return ollama_error(400, "model is required", None);
    }
    let Some(model) = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ollama_error(400, "model is required", None);
    };
    if !req.caller.allows_model(model) || config.resolve_provider_model(model).is_none() {
        return ollama_error(404, "model not found", None);
    }
    EndpointResponse::json(
        200,
        &json!({
            "details": {},
            "model_info": {},
            "capabilities": ["completion"],
        }),
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_ollama_generation(
    kind: OllamaRouteKind,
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
    if req.caller.auth_via_x_api_key {
        return ollama_error(401, "opencodex API key required", None);
    }
    if config.draining {
        return ollama_error(503, "Server is shutting down", None);
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return ollama_error(413, "request body too large", None);
    }
    let body: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => return ollama_error(400, "invalid JSON body", None),
    };
    let obj = body.as_object().expect("checked object");
    let whitelist = if kind == OllamaRouteKind::Chat {
        ALLOWED_CHAT_FIELDS
    } else {
        ALLOWED_GENERATE_FIELDS
    };
    if obj.keys().any(|k| !whitelist.contains(&k.as_str())) {
        return ollama_error(400, "unsupported Ollama request field", None);
    }
    let Some(model) = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ollama_error(400, "model is required", None);
    };
    // Ollama defaults to stream: true when omitted.
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let messages = match kind {
        OllamaRouteKind::Chat => match obj.get("messages").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr.clone(),
            _ => return ollama_error(400, "messages array is required", None),
        },
        OllamaRouteKind::Generate => {
            let Some(prompt) = obj.get("prompt").and_then(Value::as_str) else {
                return ollama_error(400, "prompt is required", None);
            };
            let mut msgs = Vec::new();
            if let Some(sys) = obj.get("system").and_then(Value::as_str) {
                msgs.push(json!({ "role": "system", "content": sys }));
            }
            msgs.push(json!({ "role": "user", "content": prompt }));
            msgs
        }
        _ => return ollama_error(400, "invalid ollama generation route", None),
    };

    let chat_payload = json!({
        "model": model,
        "stream": false,
        "messages": messages,
    });
    let mut inner_req = req.clone();
    inner_req.path = "/v1/chat/completions".to_owned();
    inner_req.body = Bytes::from(chat_payload.to_string());

    let inner = handle_chat_completions(
        &inner_req,
        config,
        transport,
        codec,
        usage_guard,
        diagnostics,
        workflow,
        reasoning_cache,
        clock,
    )
    .await;
    if inner.status < 200 || inner.status >= 300 {
        return ollama_error(inner.status, "request failed", inner.header("retry-after"));
    }
    let Ok(chat_json) = inner.json_body() else {
        return ollama_error(502, "invalid upstream response", None);
    };
    let content = chat_json
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created_at = crate::usage_store::now_iso8601_utc();
    let prompt_eval = chat_json
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let eval_count = chat_json
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    if stream {
        let delta_record = if kind == OllamaRouteKind::Chat {
            json!({
                "model": model,
                "created_at": created_at,
                "message": { "role": "assistant", "content": content },
                "done": false,
            })
        } else {
            json!({
                "model": model,
                "created_at": created_at,
                "response": content,
                "done": false,
            })
        };
        let done_record = if kind == OllamaRouteKind::Chat {
            json!({
                "model": model,
                "created_at": created_at,
                "message": { "role": "assistant", "content": "" },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": prompt_eval,
                "eval_count": eval_count,
            })
        } else {
            json!({
                "model": model,
                "created_at": created_at,
                "response": "",
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": prompt_eval,
                "eval_count": eval_count,
            })
        };
        let ndjson = format!("{delta_record}\n{done_record}\n");
        EndpointResponse::text(200, "application/x-ndjson", ndjson)
    } else {
        let record = if kind == OllamaRouteKind::Chat {
            json!({
                "model": model,
                "created_at": created_at,
                "message": { "role": "assistant", "content": content },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": prompt_eval,
                "eval_count": eval_count,
            })
        } else {
            json!({
                "model": model,
                "created_at": created_at,
                "response": content,
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": prompt_eval,
                "eval_count": eval_count,
            })
        };
        EndpointResponse::json(200, &record)
    }
}
