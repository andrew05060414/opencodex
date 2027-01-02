//! P14-38: Gemini Native inbound routes (`generateContent`, `streamGenerateContent`,
//! `countTokens`, `embedContent`/`batchEmbedContents` -> 501, and discovery).

use std::collections::BTreeSet;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::endpoints::chat::{ReasoningReplayCache, handle_chat_completions};
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::interactions::{
    InteractionsStore, handle_interaction_create, handle_interaction_resource,
};
use crate::endpoints::stream_util::{
    WorkflowSendTracker, estimate_tokens_local, safe_error_message, sanitize_retry_after,
};
use crate::endpoints::types::{
    Clock, EndpointCodec, EndpointConfig, EndpointRequest, EndpointResponse, ModelCatalogProvider,
    UpstreamTransport, UsageCommitGuard,
};
use crate::secret::SecretString;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiMethod {
    GenerateContent,
    StreamGenerateContent,
    CountTokens,
    EmbedContent,
    BatchEmbedContents,
}

impl GeminiMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GenerateContent => "generateContent",
            Self::StreamGenerateContent => "streamGenerateContent",
            Self::CountTokens => "countTokens",
            Self::EmbedContent => "embedContent",
            Self::BatchEmbedContents => "batchEmbedContents",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiNativeRoute {
    Models,
    Model { model: String },
    Method { model: String, method: GeminiMethod },
    Interactions,
    Interaction { id: String },
    InteractionCancel { id: String },
}

impl GeminiNativeRoute {
    pub fn allows_method(&self, method: &str) -> bool {
        match self {
            Self::Models | Self::Model { .. } => method.eq_ignore_ascii_case("GET"),
            Self::Method { .. } | Self::Interactions | Self::InteractionCancel { .. } => {
                method.eq_ignore_ascii_case("POST")
            }
            Self::Interaction { .. } => {
                method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("DELETE")
            }
        }
    }

    pub fn allow_header(&self) -> &'static str {
        match self {
            Self::Models | Self::Model { .. } => "GET",
            Self::Method { .. } | Self::Interactions | Self::InteractionCancel { .. } => "POST",
            Self::Interaction { .. } => "GET, DELETE",
        }
    }
}

/// Parse Gemini native path matching `src/server/gemini-native-paths.ts`.
pub fn parse_gemini_native_path(pathname: &str) -> Option<GeminiNativeRoute> {
    if let Some(rest) = pathname
        .strip_prefix("/v1beta/interactions")
        .or_else(|| pathname.strip_prefix("/v1/interactions"))
    {
        if rest.is_empty() {
            return Some(GeminiNativeRoute::Interactions);
        }
        let seg = rest.strip_prefix('/')?;
        if let Some(id) = seg.strip_suffix("/cancel") {
            return is_valid_interaction_id(id)
                .then(|| GeminiNativeRoute::InteractionCancel { id: id.to_owned() });
        }
        return is_valid_interaction_id(seg)
            .then(|| GeminiNativeRoute::Interaction { id: seg.to_owned() });
    }

    let (is_beta, rest) = if let Some(r) = pathname.strip_prefix("/v1beta/models") {
        (true, r)
    } else if let Some(r) = pathname.strip_prefix("/v1/models/") {
        (false, r)
    } else {
        return None;
    };

    if is_beta && (rest.is_empty() || rest == "/") {
        return Some(GeminiNativeRoute::Models);
    }
    let target = if is_beta {
        rest.strip_prefix('/')?
    } else {
        rest
    };
    if let Some((raw_model, raw_method)) = target.rsplit_once(':')
        && let Some(method) = parse_gemini_method(raw_method)
    {
        let model = decode_model_name(raw_model)?;
        return Some(GeminiNativeRoute::Method { model, method });
    }
    if !is_beta {
        return None;
    }
    let model = decode_model_name(target)?;
    Some(GeminiNativeRoute::Model { model })
}

fn parse_gemini_method(raw: &str) -> Option<GeminiMethod> {
    match raw {
        "generateContent" => Some(GeminiMethod::GenerateContent),
        "streamGenerateContent" => Some(GeminiMethod::StreamGenerateContent),
        "countTokens" => Some(GeminiMethod::CountTokens),
        "embedContent" => Some(GeminiMethod::EmbedContent),
        "batchEmbedContents" => Some(GeminiMethod::BatchEmbedContents),
        _ => None,
    }
}

fn is_valid_interaction_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn decode_model_name(raw: &str) -> Option<String> {
    let decoded = percent_decode(raw)?;
    let stripped = decoded.strip_prefix("models/").unwrap_or(&decoded);
    let trimmed = stripped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn gemini_status_name(status: u16) -> &'static str {
    match status {
        400 | 413 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        402 => "FAILED_PRECONDITION",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        405 | 501 => "UNIMPLEMENTED",
        408 | 504 => "DEADLINE_EXCEEDED",
        409 => "ABORTED",
        429 => "RESOURCE_EXHAUSTED",
        499 => "CANCELLED",
        502 | 503 => "UNAVAILABLE",
        _ => "INTERNAL",
    }
}

pub fn gemini_error(status: u16, message: &str) -> EndpointResponse {
    EndpointResponse::json(
        status,
        &json!({
            "error": {
                "code": status,
                "message": safe_error_message(message),
                "status": gemini_status_name(status),
            }
        }),
    )
}

/// Strip `x-goog-api-key` and `?key=` before forwarding/logging. Only promotes the key
/// into `caller.api_key_presented` when verified against `config.proxy_admission_secrets`
/// (or on keyless loopback with no configured admission secrets). NEVER clears `auth_via_x_api_key`.
pub fn normalize_gemini_request(req: &EndpointRequest, config: &EndpointConfig) -> EndpointRequest {
    let mut normalized = req.clone();
    let goog_key = normalized
        .header("x-goog-api-key")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            normalized
                .query_param("key")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    normalized
        .headers
        .retain(|k, _| !k.eq_ignore_ascii_case("x-goog-api-key"));
    normalized.query.remove("key");
    if let Some(key) = goog_key {
        let verified = config.is_proxy_admission_secret(&key)
            || (normalized.caller.is_loopback && config.proxy_admission_secrets.is_empty());
        if verified && !normalized.caller.auth_via_x_api_key {
            if normalized.caller.api_key_presented.is_none() {
                normalized.caller.api_key_presented = Some(SecretString::new(key.clone()));
            }
            if normalized.header("x-opencodex-api-key").is_none() {
                normalized
                    .headers
                    .insert("x-opencodex-api-key".to_owned(), key);
            }
        }
    }
    normalized
}

fn is_gemini_caller_authorized(req: &EndpointRequest, config: &EndpointConfig) -> bool {
    if req.caller.auth_via_x_api_key {
        return false;
    }
    if req.caller.is_loopback && config.proxy_admission_secrets.is_empty() {
        return true;
    }
    if config.proxy_admission_secrets.is_empty() {
        return req.caller.api_key_presented.is_some();
    }
    req.caller
        .api_key_presented
        .as_ref()
        .is_some_and(|k| config.is_proxy_admission_secret(k.expose_secret()))
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_gemini_route(
    route: GeminiNativeRoute,
    raw_req: &EndpointRequest,
    config: &EndpointConfig,
    catalog: &dyn ModelCatalogProvider,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    interactions: &InteractionsStore,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    let is_interaction_route = matches!(
        route,
        GeminiNativeRoute::Interactions
            | GeminiNativeRoute::Interaction { .. }
            | GeminiNativeRoute::InteractionCancel { .. }
    );
    let resp = dispatch_gemini_inner(
        route,
        raw_req,
        config,
        catalog,
        transport,
        codec,
        interactions,
        usage_guard,
        diagnostics,
        workflow,
        reasoning_cache,
        clock,
    )
    .await;
    if is_interaction_route {
        resp.with_header("cache-control", "no-store")
    } else {
        resp
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_gemini_inner(
    route: GeminiNativeRoute,
    raw_req: &EndpointRequest,
    config: &EndpointConfig,
    catalog: &dyn ModelCatalogProvider,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    interactions: &InteractionsStore,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    if !route.allows_method(&raw_req.method) {
        return gemini_error(405, &format!("method {} not allowed", raw_req.method))
            .with_header("allow", route.allow_header());
    }
    if !config.gemini_enabled {
        return gemini_error(403, "Gemini API is disabled");
    }
    let req = normalize_gemini_request(raw_req, config);
    if !is_gemini_caller_authorized(&req, config) {
        return gemini_error(401, "opencodex API key required");
    }

    match route {
        GeminiNativeRoute::Models => handle_gemini_models(&req, config, catalog),
        GeminiNativeRoute::Model { model } => handle_gemini_model(&req, config, catalog, &model),
        GeminiNativeRoute::Interactions => {
            handle_interaction_create(
                &req,
                config,
                transport,
                codec,
                interactions,
                usage_guard,
                diagnostics,
                workflow,
                reasoning_cache,
                clock,
            )
            .await
        }
        GeminiNativeRoute::Interaction { id } => {
            handle_interaction_resource(&req, &id, false, interactions, clock)
        }
        GeminiNativeRoute::InteractionCancel { id } => {
            handle_interaction_resource(&req, &id, true, interactions, clock)
        }
        GeminiNativeRoute::Method { model, method } => match method {
            GeminiMethod::EmbedContent | GeminiMethod::BatchEmbedContents => {
                gemini_error(501, &format!("{} is not supported", method.as_str()))
            }
            GeminiMethod::CountTokens => handle_gemini_count_tokens(&req, config, &model),
            GeminiMethod::GenerateContent | GeminiMethod::StreamGenerateContent => {
                handle_gemini_generation(
                    &req,
                    config,
                    transport,
                    codec,
                    &model,
                    method == GeminiMethod::StreamGenerateContent,
                    usage_guard,
                    diagnostics,
                    workflow,
                    reasoning_cache,
                    clock,
                )
                .await
            }
        },
    }
}

fn handle_gemini_models(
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
                models.push(gemini_model_resource(&selector));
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
            models.push(gemini_model_resource(&selector));
        }
    }
    EndpointResponse::json(200, &json!({ "models": models }))
}

fn handle_gemini_model(
    req: &EndpointRequest,
    config: &EndpointConfig,
    _catalog: &dyn ModelCatalogProvider,
    model: &str,
) -> EndpointResponse {
    if !req.caller.allows_model(model) || config.resolve_provider_model(model).is_none() {
        return gemini_error(404, "model not found");
    }
    EndpointResponse::json(200, &gemini_model_resource(model))
}

fn gemini_model_resource(selector: &str) -> Value {
    json!({
        "name": format!("models/{selector}"),
        "displayName": selector,
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
    })
}

fn handle_gemini_count_tokens(
    req: &EndpointRequest,
    config: &EndpointConfig,
    model: &str,
) -> EndpointResponse {
    if !req.caller.allows_model(model) || config.resolve_provider_model(model).is_none() {
        return gemini_error(404, "model not found");
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return gemini_error(413, "request body too large");
    }
    let body: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => return gemini_error(400, "invalid JSON body"),
    };
    let source = body.get("generateContentRequest").unwrap_or(&body);
    if !source.is_object() || source.get("contents").and_then(Value::as_array).is_none() {
        return gemini_error(400, "contents array is required");
    }
    let total_tokens = estimate_tokens_local(source);
    EndpointResponse::json(200, &json!({ "totalTokens": total_tokens }))
}

#[allow(clippy::too_many_arguments)]
async fn handle_gemini_generation(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    model: &str,
    stream: bool,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    if req.caller.auth_via_x_api_key {
        return gemini_error(401, "opencodex API key required");
    }
    if config.draining {
        return gemini_error(503, "Server is shutting down");
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return gemini_error(413, "request body too large");
    }
    let body: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => return gemini_error(400, "invalid JSON body"),
    };
    let Some(chat_messages) = gemini_contents_to_messages(&body) else {
        return gemini_error(400, "contents array is required");
    };
    let chat_payload = json!({
        "model": model,
        "stream": false,
        "messages": chat_messages,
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
        let mut resp = gemini_error(inner.status, "Gemini generation request failed");
        if let Some(ra) = sanitize_retry_after(inner.header("retry-after")) {
            resp = resp.with_header("retry-after", ra);
        }
        return resp;
    }
    let Ok(chat_json) = inner.json_body() else {
        return gemini_error(502, "invalid upstream response");
    };
    let text = chat_json
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prompt_toks = chat_json
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let comp_toks = chat_json
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let candidate = json!({
        "candidates": [{
            "content": { "role": "model", "parts": [{ "text": text }] },
            "finishReason": "STOP",
            "index": 0,
        }],
        "usageMetadata": {
            "promptTokenCount": prompt_toks,
            "candidatesTokenCount": comp_toks,
            "totalTokenCount": prompt_toks.saturating_add(comp_toks),
        },
        "modelVersion": model,
    });

    if !stream {
        return EndpointResponse::json(200, &candidate);
    }
    let sse = req.query_param("alt").or_else(|| req.query_param("$alt")) == Some("sse");
    if sse {
        let frame = format!("data: {candidate}\r\n\r\n");
        EndpointResponse::text(200, "text/event-stream", frame)
            .with_header("cache-control", "no-cache")
    } else {
        let array = format!("[\n{candidate}\n]");
        EndpointResponse::text(200, "application/json", array)
    }
}

fn gemini_contents_to_messages(body: &Value) -> Option<Vec<Value>> {
    let contents = body.get("contents")?.as_array()?;
    if contents.is_empty() {
        return None;
    }
    let mut messages = Vec::new();
    if let Some(sys) = body
        .get("systemInstruction")
        .or_else(|| body.get("system_instruction"))
        && let Some(text) = extract_parts_text(sys)
    {
        messages.push(json!({ "role": "system", "content": text }));
    }
    for item in contents {
        let role = match item.get("role").and_then(Value::as_str) {
            Some("model") => "assistant",
            _ => "user",
        };
        let text = extract_parts_text(item).unwrap_or_default();
        messages.push(json!({ "role": role, "content": text }));
    }
    Some(messages)
}

fn extract_parts_text(obj: &Value) -> Option<String> {
    let parts = obj.get("parts").and_then(Value::as_array)?;
    let texts: Vec<&str> = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}
