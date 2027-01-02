//! Helper routines for P14-35 (`POST /v1/chat/completions`): EditPlan patch,
//! error envelope, usage parsing, scoped reasoning cache, JSON-to-SSE conversion,
//! undeclared tool guard, JSON relay, and single-owner usage commit.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::attestation::hmac_sha256;
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::stream_util::{
    CollectFail, collect_bounded_bytes, elapsed_ms, fill_csprng_salt, safe_error_message,
};
use crate::endpoints::types::{
    Clock, EndpointProtocol, EndpointProvider, EndpointRequest, EndpointResponse, UpstreamBody,
    UsageCommitGuard, UsageRecord,
};
use crate::secret::SecretString;
use crate::state::UsageTotals;

pub(crate) const MAX_REASONING_CACHE_BYTES: usize = 256 * 1024;
pub(crate) const UNDECLARED_TOOL_MSG: &str =
    "Upstream emitted a client tool call outside this request's declared tool catalog.";

/// Bounded in-memory reasoning capture keyed by `(hmac_scope_id, tool_call_id)` so
/// key rotation, destination change, or cross-tenant callers can never collide.
#[derive(Debug)]
pub struct ReasoningReplayCache {
    salt: [u8; 16],
    inner: Mutex<HashMap<(String, String), String>>,
}

impl Default for ReasoningReplayCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ReasoningReplayCache {
    pub fn new() -> Self {
        Self {
            salt: fill_csprng_salt(),
            inner: Mutex::new(HashMap::new()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn derive_scope_id(
        &self,
        caller_key: Option<&SecretString>,
        is_loopback: bool,
        thread_id: &str,
        provider_id: &str,
        base_url: &str,
        target_model: &str,
        provider_api_key: Option<&SecretString>,
    ) -> Option<String> {
        let caller_part = if let Some(k) = caller_key.and_then(SecretString::trim_non_empty) {
            k
        } else if is_loopback {
            "loopback"
        } else {
            return None;
        };
        let upstream_part = provider_api_key
            .and_then(SecretString::trim_non_empty)
            .unwrap_or("");
        let mut material = Vec::new();
        for field in [
            caller_part,
            thread_id,
            provider_id,
            base_url,
            target_model,
            upstream_part,
        ] {
            material.extend_from_slice(&(field.len() as u64).to_le_bytes());
            material.extend_from_slice(field.as_bytes());
        }
        let mac = hmac_sha256(&self.salt, &material);
        let mut hex = String::with_capacity(64);
        for b in mac {
            hex.push_str(&format!("{b:02x}"));
        }
        Some(hex)
    }

    pub fn remember(&self, scope_id: &str, call_id: &str, reasoning: &str) {
        if reasoning.is_empty() || reasoning.len() > MAX_REASONING_CACHE_BYTES {
            return;
        }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 256 {
            map.clear();
        }
        map.insert(
            (scope_id.to_owned(), call_id.to_owned()),
            reasoning.to_owned(),
        );
    }

    pub fn recall(&self, scope_id: &str, call_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(scope_id.to_owned(), call_id.to_owned()))
            .cloned()
    }
}

pub fn apply_native_chat_edit_plan(payload: &Value, target_model: &str, stream: bool) -> Value {
    let mut edited = payload.clone();
    if let Some(obj) = edited.as_object_mut() {
        obj.insert("model".to_owned(), json!(target_model));
        if stream {
            let entry = obj
                .entry("stream_options".to_owned())
                .or_insert_with(|| json!({}));
            if let Some(so) = entry.as_object_mut() {
                so.entry("include_usage".to_owned()).or_insert(json!(true));
            }
        }
    }
    edited
}

pub fn chat_error(
    status: u16,
    err_type: &str,
    code: Option<&str>,
    message: &str,
) -> EndpointResponse {
    EndpointResponse::json(
        status,
        &json!({
            "error": {
                "message": safe_error_message(message),
                "type": err_type,
                "param": Value::Null,
                "code": code,
            }
        }),
    )
}

pub fn usage_from_chat_json(value: &Value) -> Option<UsageTotals> {
    let usage = value.get("usage").and_then(Value::as_object)?;
    let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
    let completion = usage.get("completion_tokens").and_then(Value::as_u64);
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    let total = usage.get("total_tokens").and_then(Value::as_u64);
    let mut totals = UsageTotals::from_counts(prompt.unwrap_or(0), completion.unwrap_or(0), total);
    if let Some(cached) = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
    {
        totals
            .extra
            .insert("cachedInputTokens".to_owned(), json!(cached));
    }
    if let Some(reasoning) = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
    {
        totals
            .extra
            .insert("reasoningOutputTokens".to_owned(), json!(reasoning));
    }
    Some(totals)
}

pub(crate) fn json_has_undeclared_tool(parsed: &Value, declared: &HashSet<String>) -> bool {
    let Some(choices) = parsed.get("choices").and_then(Value::as_array) else {
        return false;
    };
    for choice in choices {
        for key in ["delta", "message"] {
            let Some(obj) = choice.get(key).and_then(Value::as_object) else {
                continue;
            };
            if let Some(tools) = obj.get("tool_calls").and_then(Value::as_array) {
                for t in tools {
                    let name = t
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if (!name.is_empty() && !declared.contains(name))
                        || (declared.is_empty() && t.is_object())
                    {
                        return true;
                    }
                }
            }
            if let Some(fc) = obj.get("function_call").filter(|v| !v.is_null()) {
                let name = fc.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() || !declared.contains(name) {
                    return true;
                }
            }
        }
    }
    false
}

fn capture_reasoning_from_json(parsed: &Value, scope: &str, cache: &ReasoningReplayCache) {
    let Some(choices) = parsed.get("choices").and_then(Value::as_array) else {
        return;
    };
    for choice in choices {
        let Some(msg) = choice.get("message").and_then(Value::as_object) else {
            continue;
        };
        let Some(reasoning) = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(tools) = msg.get("tool_calls").and_then(Value::as_array) {
            for t in tools {
                if let Some(id) = t
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    cache.remember(scope, id, reasoning);
                }
            }
        }
    }
}

fn json_completion_to_sse(value: &Value, requested_model: &str) -> String {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-buffered");
    let created = value.get("created").and_then(Value::as_i64).unwrap_or(0);
    let service_tier = value.get("service_tier").and_then(Value::as_str);
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());
    let msg = choice.and_then(|c| c.get("message"));
    let make_frame = |delta: Value, finish: Value, usage: Option<&Value>| {
        let mut obj = serde_json::Map::new();
        obj.insert("id".to_owned(), json!(id));
        obj.insert("object".to_owned(), json!("chat.completion.chunk"));
        obj.insert("created".to_owned(), json!(created));
        obj.insert("model".to_owned(), json!(requested_model));
        if let Some(tier) = service_tier {
            obj.insert("service_tier".to_owned(), json!(tier));
        }
        obj.insert(
            "choices".to_owned(),
            json!([{ "index": 0, "delta": delta, "finish_reason": finish }]),
        );
        if let Some(u) = usage {
            obj.insert("usage".to_owned(), u.clone());
        }
        Value::Object(obj)
    };
    let mut frames = vec![make_frame(
        json!({ "role": "assistant", "content": "" }),
        Value::Null,
        None,
    )];
    let mut delta = serde_json::Map::new();
    if let Some(c) = msg.and_then(|m| m.get("content")).and_then(Value::as_str)
        && !c.is_empty()
    {
        delta.insert("content".to_owned(), json!(c));
    }
    if let Some(refusal) = msg.and_then(|m| m.get("refusal")).and_then(Value::as_str) {
        delta.insert("refusal".to_owned(), json!(refusal));
    }
    if let Some(r) = msg
        .and_then(|m| m.get("reasoning_content"))
        .and_then(Value::as_str)
        && !r.is_empty()
    {
        delta.insert("reasoning_content".to_owned(), json!(r));
    }
    if let Some(tools) = msg
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
        && !tools.is_empty()
    {
        let indexed: Vec<Value> = tools
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let mut m = t.as_object()?.clone();
                m.entry("index".to_owned()).or_insert_with(|| json!(i));
                Some(Value::Object(m))
            })
            .collect();
        if !indexed.is_empty() {
            delta.insert("tool_calls".to_owned(), Value::Array(indexed));
        }
    }
    if !delta.is_empty() {
        frames.push(make_frame(Value::Object(delta), Value::Null, None));
    }
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");
    frames.push(make_frame(json!({}), json!(finish), value.get("usage")));
    let mut out = String::new();
    for f in frames {
        out.push_str(&format!("data: {f}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn relay_chat_json(
    body: UpstreamBody,
    provider: &EndpointProvider,
    req: &EndpointRequest,
    target_model: &str,
    requested_model: &str,
    wrap_as_sse: bool,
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
    let raw = match collect_bounded_bytes(body, 64 * 1024 * 1024, &req.caller.cancel).await {
        Ok(b) => b,
        Err(CollectFail::Cancelled) => {
            commit_chat_usage(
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
        Err(CollectFail::Other(_)) => {
            commit_chat_usage(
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
                sends_used,
                None,
                Some("upstream_error"),
                Some("upstream-fault"),
            );
            return chat_error(
                502,
                "upstream_error",
                Some("upstream_error"),
                "Upstream response failed",
            );
        }
    };
    let Ok(mut parsed) = serde_json::from_slice::<Value>(&raw) else {
        commit_chat_usage(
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
            sends_used,
            None,
            Some("invalid_upstream_json"),
            Some("upstream-fault"),
        );
        return chat_error(
            502,
            "upstream_error",
            Some("invalid_upstream_json"),
            "Invalid upstream JSON response",
        );
    };
    if empty_tool_catalog && json_has_undeclared_tool(&parsed, declared_tools) {
        commit_chat_usage(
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
            sends_used,
            None,
            Some("undeclared_tool_call"),
            Some("policy-refusal"),
        );
        return chat_error(
            502,
            "upstream_error",
            Some("undeclared_tool_call"),
            UNDECLARED_TOOL_MSG,
        );
    }
    if let Some(scope) = scope_id {
        capture_reasoning_from_json(&parsed, scope, reasoning_cache);
    }
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("model".to_owned(), json!(requested_model));
    }
    let usage = usage_from_chat_json(&parsed);
    let dur = elapsed_ms(start_ms, clock);
    commit_chat_usage(
        usage_guard,
        diagnostics,
        req,
        provider,
        target_model,
        requested_model,
        200,
        dur,
        Some(dur),
        "non_stream",
        sends_used,
        usage,
        None,
        None,
    );
    if wrap_as_sse {
        let sse = json_completion_to_sse(&parsed, requested_model);
        EndpointResponse::text(200, "text/event-stream; charset=utf-8", sse)
            .with_header("cache-control", "no-cache")
            .with_header("connection", "keep-alive")
    } else {
        EndpointResponse::json(200, &parsed)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_chat_usage(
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
    physical_sends: u32,
    usage: Option<UsageTotals>,
    error_code: Option<&str>,
    failure_cause: Option<&str>,
) {
    let record = UsageRecord {
        request_id: req.caller.request_id.clone(),
        protocol: EndpointProtocol::Chat,
        provider: provider.id.clone(),
        model: target_model.to_owned(),
        requested_model: requested_model.to_owned(),
        status,
        duration_ms,
        first_output_ms,
        close_reason: close_reason.to_owned(),
        physical_sends,
        usage,
        error_code: error_code.map(str::to_owned),
        failure_cause: failure_cause.map(str::to_owned),
        recovery_kinds: Vec::new(),
    };
    if usage_guard.commit_once(record.clone()) {
        diagnostics.record_usage_metric(&record);
    }
}
