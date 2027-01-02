use std::collections::HashMap;

use hyper::{Method, Response, StatusCode};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{
    has_control_chars, is_valid_provider_name, parse_json_object, query_param,
};
use crate::accounts_and_keys::key_store::{
    JEV_CANONICAL_API_URL, JEV_PROVIDER_ID, ManagedProvidersConfig, resolve_jev_api_key,
};
use crate::accounts_and_keys::keychain::KeychainBackend;
use crate::accounts_and_keys::probes_state::{
    ProbeBackend, ProbesState, handle_github_star_post, handle_update_check, handle_update_status,
    handle_workflow_budget_clear, handle_workflow_budget_get,
};
pub use crate::accounts_and_keys::probes_state::{match_reasoned_501, reasoned_501_response};
use crate::auth::principal::ManagementPrincipal;
use crate::management::{RespBody, json_response};

pub const JEV_DECISION_TIMEOUT_MIN_MS: i64 = 250;
pub const JEV_DECISION_TIMEOUT_MAX_MS: i64 = 30_000;

/// Complete P15-52 dispatcher: 12 live routes + 7 reasoned 501 routes (0 config mutations).
#[allow(clippy::too_many_arguments)]
pub fn handle_probes_route(
    method: &Method,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    principal: ManagementPrincipal,
    config: &ManagedProvidersConfig,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
    backend: &dyn ProbeBackend,
    state: &mut ProbesState,
) -> Option<Response<RespBody>> {
    if let Some((pending, reason)) = match_reasoned_501(method, path) {
        return Some(reasoned_501_response(method, path, pending, reason));
    }

    match (method, path) {
        (&Method::POST, "/api/providers/test") => handle_provider_test(query, config, backend),
        (&Method::POST, "/api/providers/test-completion") => {
            handle_provider_test_completion(query, body, config, backend, state)
        }
        (&Method::POST, "/api/providers/probe-capabilities") => {
            handle_probe_capabilities(body, config, backend, state)
        }
        (&Method::GET, "/api/providers/openrouter-endpoints") => {
            handle_openrouter_endpoints(query, config, backend)
        }
        (&Method::POST, "/api/combos/decision-test") => {
            handle_decision_test(body, config, env_snapshot, keychain)
        }
        (&Method::POST, "/api/pricing/refresh") => {
            let sources = backend.refresh_pricing();
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "sources": sources }),
            ))
        }
        (&Method::GET, "/api/github/star") => {
            Some(json_response(StatusCode::OK, &backend.github_star_status()))
        }
        (&Method::POST, "/api/github/star") => handle_github_star_post(principal, backend, state),
        (&Method::GET, "/api/update/check") => handle_update_check(query, backend),
        (&Method::GET, "/api/update/status") => handle_update_status(query, state),
        (&Method::GET, "/api/workflow-budget") => handle_workflow_budget_get(query, state),
        (&Method::POST, "/api/workflow-budget/clear") => handle_workflow_budget_clear(body, state),
        _ => None,
    }
}

fn handle_provider_test(
    query: Option<&str>,
    config: &ManagedProvidersConfig,
    backend: &dyn ProbeBackend,
) -> Option<Response<RespBody>> {
    let name = query_param(query, "name")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !is_valid_provider_name(&name) {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown provider" }),
        ));
    }
    let Some(provider) = config.providers.get(&name) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown provider" }),
        ));
    };
    if provider.disabled {
        return Some(json_response(
            StatusCode::OK,
            &json!({ "ok": false, "error": "Provider is disabled", "latencyMs": 0 }),
        ));
    }
    if provider.auth_mode == "forward" {
        return Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "latencyMs": 0,
                "message": "Passthrough provider is configured (forwards your Codex login; no upstream /models).",
            }),
        ));
    }
    if name == JEV_PROVIDER_ID
        && !provider.base_url.trim().is_empty()
        && provider.base_url.trim().trim_end_matches('/') != JEV_CANONICAL_API_URL
    {
        return Some(json_response(
            StatusCode::OK,
            &json!({ "applicable": false, "reason": "retargeted_decision_service", "latencyMs": 0 }),
        ));
    }
    if provider.live_models == Some(false) {
        return Some(json_response(
            StatusCode::OK,
            &json!({ "applicable": false, "reason": "static_catalog", "latencyMs": 0 }),
        ));
    }
    match backend.probe_provider_models(&name, &provider.adapter) {
        Some(res) => Some(json_response(StatusCode::OK, &res)),
        None => Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": false,
                "applicable": false,
                "reason": "unported_provider",
                "adapter": provider.adapter,
                "error": format!("provider adapter '{}' is not yet ported for live probes", provider.adapter),
                "latencyMs": 0,
            }),
        )),
    }
}

fn handle_provider_test_completion(
    query: Option<&str>,
    body: &[u8],
    config: &ManagedProvidersConfig,
    backend: &dyn ProbeBackend,
    state: &mut ProbesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid completion test request" }),
        ));
    };
    if obj.keys().any(|k| k != "model" && k != "confirm") {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid completion test request" }),
        ));
    }
    let confirm = obj.get("confirm").and_then(|v| v.as_bool()) == Some(true);
    let raw_model = obj.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let model = raw_model.trim();
    if !confirm || model.is_empty() || model.len() > 256 || has_control_chars(raw_model) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid completion test request" }),
        ));
    }

    let name = query_param(query, "name")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let Some(provider) = is_valid_provider_name(&name)
        .then(|| config.providers.get(&name))
        .flatten()
    else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown provider" }),
        ));
    };
    if !state.completion_in_flight.insert(name.clone()) {
        return Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": "completion test already running for this provider" }),
        ));
    }

    let resp = completion_probe_inner(&name, provider, model, backend);
    state.completion_in_flight.remove(&name);
    Some(resp)
}

fn completion_probe_inner(
    name: &str,
    provider: &crate::accounts_and_keys::key_store::ManagedProviderRow,
    model: &str,
    backend: &dyn ProbeBackend,
) -> Response<RespBody> {
    if provider.disabled {
        return json_response(
            StatusCode::OK,
            &json!({ "applicable": false, "reason": "disabled" }),
        );
    }
    if provider.auth_mode == "forward" {
        return json_response(
            StatusCode::OK,
            &json!({ "applicable": false, "reason": "forward_auth" }),
        );
    }
    if provider.auth_mode == "oauth" {
        return json_response(
            StatusCode::OK,
            &json!({ "applicable": false, "reason": "oauth_auth" }),
        );
    }
    let wire = match provider.adapter.as_str() {
        "openai-compatible" | "openai-chat" => "openai-chat",
        "openai-responses" => "openai-responses",
        "anthropic" => "anthropic",
        other => {
            return json_response(
                StatusCode::OK,
                &json!({
                    "applicable": false,
                    "reason": "unsupported_adapter",
                    "adapter": other,
                }),
            );
        }
    };
    match backend.probe_completion(name, wire, model) {
        Some((ok, upstream_model, latency_ms)) => {
            let comparison = match upstream_model.as_deref() {
                Some(u) if u == model => "match",
                Some(_) => "mismatch",
                None => "unknown",
            };
            json_response(
                StatusCode::OK,
                &json!({
                    "applicable": true,
                    "ok": ok,
                    "provider": name,
                    "requestedModel": model,
                    "wireModel": model,
                    "wire": wire,
                    "upstreamModel": upstream_model,
                    "modelComparison": comparison,
                    "identityVerified": false,
                    "ttftMs": latency_ms,
                    "totalLatencyMs": latency_ms,
                    "outputTokenCap": 32,
                    "termination": if ok { "completed" } else { "failed" },
                    "error": if ok { serde_json::Value::Null } else { json!({ "code": "network", "message": "probe failed" }) },
                }),
            )
        }
        None => json_response(
            StatusCode::OK,
            &json!({
                "applicable": false,
                "reason": "unsupported_adapter",
                "adapter": provider.adapter,
            }),
        ),
    }
}

fn handle_probe_capabilities(
    body: &[u8],
    config: &ManagedProvidersConfig,
    backend: &dyn ProbeBackend,
    state: &mut ProbesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid capability probe request" }),
        ));
    };
    let allowed = [
        "name",
        "model",
        "checks",
        "efforts",
        "confirmMetered",
        "apply",
    ];
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid capability probe request" }),
        ));
    }
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let raw_model = obj.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let model = raw_model.trim();
    let apply = obj.get("apply").and_then(|v| v.as_bool()).unwrap_or(false);
    if model.is_empty()
        || model.len() > 256
        || has_control_chars(raw_model)
        || (apply && matches!(model, "__proto__" | "prototype" | "constructor"))
    {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid capability probe request" }),
        ));
    }
    let Some(planned_requests) = parse_capability_planned_requests(&obj) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid capability probe request" }),
        ));
    };
    let Some(provider) = is_valid_provider_name(&name)
        .then(|| config.providers.get(&name))
        .flatten()
    else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown provider" }),
        ));
    };
    if !state.capability_in_flight.insert(name.clone()) {
        return Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": "capability probe already running for this provider" }),
        ));
    }

    let wire = match provider.adapter.as_str() {
        "openai-compatible" | "openai-chat" => Some("openai-chat"),
        "openai-responses" => Some("openai-responses"),
        _ => None,
    };
    let resp = if provider.disabled {
        json_response(
            StatusCode::OK,
            &json!({ "applicable": false, "reason": "disabled", "sent": false, "provider": name, "model": model }),
        )
    } else if let Some(wire_name) = wire {
        let confirm_metered = obj
            .get("confirmMetered")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let is_local = is_loopback_http_url(&provider.base_url);
        if provider.auth_mode == "key" && !is_local && !confirm_metered {
            json_response(
                StatusCode::OK,
                &json!({
                    "applicable": true,
                    "sent": false,
                    "requiresConfirmation": true,
                    "metered": true,
                    "plannedRequests": planned_requests,
                }),
            )
        } else {
            match backend.probe_completion(&name, wire_name, model) {
                Some((ok, _, _)) => json_response(
                    StatusCode::OK,
                    &json!({
                        "applicable": true,
                        "sent": true,
                        "metered": !is_local,
                        "provider": name,
                        "model": model,
                        "baseline": { "status": if ok { "accepted" } else { "rejected" } },
                    }),
                ),
                None => json_response(
                    StatusCode::OK,
                    &json!({
                        "applicable": false,
                        "reason": "unported_provider",
                        "adapter": provider.adapter,
                        "sent": false,
                        "provider": name,
                        "model": model,
                    }),
                ),
            }
        }
    } else {
        json_response(
            StatusCode::OK,
            &json!({
                "applicable": false,
                "reason": "unsupported_adapter",
                "adapter": provider.adapter,
                "sent": false,
                "provider": name,
                "model": model,
            }),
        )
    };
    state.capability_in_flight.remove(&name);
    Some(resp)
}

fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(uri) = raw.trim().parse::<hyper::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("http") {
        return false;
    }
    matches!(
        uri.host().map(|h| h.to_ascii_lowercase()).as_deref(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    )
}

fn parse_capability_planned_requests(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Option<usize> {
    let (has_image, has_reasoning) = match obj.get("checks") {
        None => (true, true),
        Some(v) => {
            let arr = v.as_array()?;
            if arr.is_empty() {
                return None;
            }
            let (mut img, mut rsn) = (false, false);
            for item in arr {
                match item.as_str()? {
                    "image" => img = true,
                    "reasoning" => rsn = true,
                    _ => return None,
                }
            }
            (img, rsn)
        }
    };
    let efforts_len = match obj.get("efforts") {
        None => usize::from(has_reasoning) * 3,
        Some(v) => {
            if !has_reasoning {
                return None;
            }
            let arr = v.as_array()?;
            if arr.is_empty() || arr.len() > 6 {
                return None;
            }
            for item in arr {
                if !matches!(
                    item.as_str()?,
                    "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
                ) {
                    return None;
                }
            }
            arr.len()
        }
    };
    Some(1 + usize::from(has_image) + efforts_len)
}

fn handle_openrouter_endpoints(
    query: Option<&str>,
    config: &ManagedProvidersConfig,
    backend: &dyn ProbeBackend,
) -> Option<Response<RespBody>> {
    let model = query_param(query, "model")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if model.is_empty() || has_control_chars(&model) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "model query parameter is required" }),
        ));
    }
    if !config.providers.contains_key("openrouter") {
        return Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": false,
                "applicable": false,
                "reason": "provider_not_configured",
                "endpoints": [],
            }),
        ));
    }
    match backend.probe_openrouter_endpoints(&model) {
        Some(endpoints) => Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "model": model, "endpoints": endpoints }),
        )),
        None => Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": false,
                "applicable": false,
                "reason": "unported_provider",
                "error": "openrouter endpoint discovery is not yet ported in ocx-host",
                "endpoints": [],
            }),
        )),
    }
}

fn handle_decision_test(
    body: &[u8],
    config: &ManagedProvidersConfig,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "request body must be an object" }),
        ));
    };
    let decision_provider = obj
        .get("decisionProvider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let decision_model = obj
        .get("decisionModel")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if decision_provider.is_some() && decision_model.is_some() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "choose either decisionProvider or decisionModel, not both" }),
        ));
    }
    if let Some(t) = obj.get("decisionTimeoutMs").filter(|v| !v.is_null()) {
        let valid = t.as_i64().is_some_and(|ms| {
            (JEV_DECISION_TIMEOUT_MIN_MS..=JEV_DECISION_TIMEOUT_MAX_MS).contains(&ms)
        });
        if !valid {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "error": format!(
                        "decisionTimeoutMs must be an integer from {JEV_DECISION_TIMEOUT_MIN_MS} to {JEV_DECISION_TIMEOUT_MAX_MS}"
                    )
                }),
            ));
        }
    }
    let provider_id = decision_provider.unwrap_or("jev");
    match resolve_jev_api_key(config, provider_id, env_snapshot, keychain) {
        Err(msg) => Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": msg }),
        )),
        Ok(None) => Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": false,
                "backend": provider_id,
                "gate": "missing_key",
                "latencyMs": 0,
            }),
        )),
        Ok(Some(_)) => Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": false,
                "backend": provider_id,
                "gate": "unported_provider",
                "reason": "JEV live decision execution is not yet ported in ocx-host",
                "latencyMs": 0,
            }),
        )),
    }
}
