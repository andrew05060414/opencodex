use std::collections::{BTreeMap, HashSet};

use hyper::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{parse_json_object, query_param};
use crate::auth::principal::ManagementPrincipal;
use crate::management::{RespBody, json_response};

pub const STAR_REPO: &str = "lidge-jun/opencodex";
pub const STAR_REPO_URL: &str = "https://github.com/lidge-jun/opencodex";
pub const WORKFLOW_EVENT_CAPACITY: usize = 200;
pub const DEFAULT_WORKFLOW_LIMIT: usize = 20;
pub const MAX_ROOT_ID_LENGTH: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PricingSourceStatus {
    pub source: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitHubStarStatus {
    pub state: String,
    pub repo: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub channel: String,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateJobStatus {
    pub job_id: String,
    pub status: String,
    pub channel: String,
    pub started_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowBudgetSnapshot {
    pub root_id: String,
    pub active_children: usize,
    pub physical_sends: usize,
    pub distinct_children: usize,
    pub throttled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowBudgetEvent {
    pub root_id: String,
    pub kind: String,
    pub at_ms: i64,
}

pub trait ProbeBackend: Send + Sync {
    fn probe_provider_models(&self, provider: &str, adapter: &str) -> Option<ProviderTestResult>;
    fn probe_completion(
        &self,
        provider: &str,
        wire: &str,
        model: &str,
    ) -> Option<(bool, Option<String>, u64)>;
    fn probe_openrouter_endpoints(&self, model: &str) -> Option<Vec<String>>;
    fn refresh_pricing(&self) -> Vec<PricingSourceStatus>;
    fn github_star_status(&self) -> GitHubStarStatus;
    fn github_star_repo(&self) -> (bool, GitHubStarStatus, Option<String>);
    fn check_update(&self, channel: &str) -> UpdateCheckResult;
}

/// Default offline backend that reports explicit unported/unavailable reasons and never fakes success.
#[derive(Default)]
pub struct DefaultProbeBackend {
    pub starred: std::sync::Mutex<bool>,
    pub probe_calls: std::sync::atomic::AtomicUsize,
    pub pricing_calls: std::sync::atomic::AtomicUsize,
    pub star_calls: std::sync::atomic::AtomicUsize,
}

impl ProbeBackend for DefaultProbeBackend {
    fn probe_provider_models(&self, _provider: &str, _adapter: &str) -> Option<ProviderTestResult> {
        self.probe_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        None
    }

    fn probe_completion(
        &self,
        _provider: &str,
        _wire: &str,
        _model: &str,
    ) -> Option<(bool, Option<String>, u64)> {
        self.probe_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        None
    }

    fn probe_openrouter_endpoints(&self, _model: &str) -> Option<Vec<String>> {
        self.probe_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        None
    }

    fn refresh_pricing(&self) -> Vec<PricingSourceStatus> {
        self.pricing_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        vec![
            PricingSourceStatus {
                source: "openrouter".to_owned(),
                ok: false,
                error_code: Some("network_unavailable".to_owned()),
            },
            PricingSourceStatus {
                source: "litellm".to_owned(),
                ok: false,
                error_code: Some("network_unavailable".to_owned()),
            },
        ]
    }

    fn github_star_status(&self) -> GitHubStarStatus {
        let starred = *self.starred.lock().unwrap_or_else(|e| e.into_inner());
        GitHubStarStatus {
            state: if starred { "starred" } else { "not-starred" }.to_owned(),
            repo: STAR_REPO.to_owned(),
            url: STAR_REPO_URL.to_owned(),
        }
    }

    fn github_star_repo(&self) -> (bool, GitHubStarStatus, Option<String>) {
        self.star_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (
            false,
            self.github_star_status(),
            Some("gh_unavailable".to_owned()),
        )
    }

    fn check_update(&self, channel: &str) -> UpdateCheckResult {
        UpdateCheckResult {
            channel: channel.to_owned(),
            current_version: crate::management::VERSION.to_owned(),
            latest_version: None,
            update_available: false,
        }
    }
}

#[derive(Default)]
pub struct ProbesState {
    pub completion_in_flight: HashSet<String>,
    pub capability_in_flight: HashSet<String>,
    pub update_jobs: BTreeMap<String, UpdateJobStatus>,
    pub workflow_roots: BTreeMap<String, WorkflowBudgetSnapshot>,
    pub workflow_events: Vec<WorkflowBudgetEvent>,
    pub agent_markers: Vec<String>,
}

impl ProbesState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Exact 7 reasoned `501` routes (`pending: models` 6 + `pending: jev` 1).
/// Guaranteed to mutate 0 config bytes and never emit `Retry-After`.
pub fn match_reasoned_501(method: &Method, path: &str) -> Option<(&'static str, &'static str)> {
    match (method, path) {
        (&Method::GET, "/api/models") => Some((
            "models",
            "model catalog projection is pending Rust model-catalog port",
        )),
        (&Method::GET, "/api/model-presets") => Some((
            "models",
            "model presets read is pending Rust model-selection port",
        )),
        (&Method::PUT, "/api/model-presets") => Some((
            "models",
            "model presets write is pending Rust model-selection port",
        )),
        (&Method::GET, "/api/selected-models") => Some((
            "models",
            "selected models read is pending Rust model-selection port",
        )),
        (&Method::PUT, "/api/model-discovery") => Some((
            "models",
            "model discovery config write is pending Rust model-discovery port",
        )),
        (&Method::POST, "/api/model-discovery/refresh") => Some((
            "models",
            "model discovery refresh is pending Rust model-discovery port",
        )),
        (&Method::GET, "/api/combos/decision-discovery") => Some((
            "jev",
            "JEV decision discovery is pending Rust decision-service discovery port",
        )),
        _ => None,
    }
}

pub fn reasoned_501_response(
    method: &Method,
    path: &str,
    pending: &str,
    reason: &str,
) -> Response<RespBody> {
    json_response(
        StatusCode::NOT_IMPLEMENTED,
        &json!({
            "error": {
                "type": "not_implemented",
                "code": "engine_route_unported",
                "pending": pending,
                "reason": reason,
                "message": format!("Route {method} {path} is pending ({pending}): {reason}"),
            }
        }),
    )
}

pub(crate) fn handle_github_star_post(
    principal: ManagementPrincipal,
    backend: &dyn ProbeBackend,
    state: &ProbesState,
) -> Option<Response<RespBody>> {
    // Consent boundary (AGENTS.md & sidebar-routes.ts): starring writes to the user's own GitHub
    // account, so only a minted browser dashboard session (`GuiSession`) may invoke it.
    if principal != ManagementPrincipal::GuiSession {
        let markers: Vec<&str> = state
            .agent_markers
            .iter()
            .take(3)
            .map(String::as_str)
            .collect();
        let marker_note = if markers.is_empty() {
            String::new()
        } else {
            format!(" (agent session detected: {})", markers.join(", "))
        };
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "state": "not-starred",
                "repo": STAR_REPO,
                "url": STAR_REPO_URL,
                "code": "agent_consent_required",
                "message": format!(
                    "Refused: this request carries no dashboard session{marker_note}. \
                     Starring writes to the user's own GitHub account, so ask the user directly \
                     and only if they say yes run: gh api -X PUT /user/starred/{STAR_REPO}"
                ),
            }),
        ));
    }
    let (ok, status, code) = backend.github_star_repo();
    let mut payload = json!({
        "ok": ok,
        "state": status.state,
        "repo": status.repo,
        "url": status.url,
    });
    if let Some(c) = code {
        payload["code"] = json!(c);
    }
    Some(json_response(StatusCode::OK, &payload))
}

pub(crate) fn handle_update_check(
    query: Option<&str>,
    backend: &dyn ProbeBackend,
) -> Option<Response<RespBody>> {
    let channel = match query_param(query, "tag") {
        None => "latest",
        Some(ref t) if t == "latest" => "latest",
        Some(ref t) if t == "preview" => "preview",
        Some(_) => {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "tag must be latest or preview" }),
            ));
        }
    };
    Some(json_response(
        StatusCode::OK,
        &backend.check_update(channel),
    ))
}

pub(crate) fn handle_update_status(
    query: Option<&str>,
    state: &ProbesState,
) -> Option<Response<RespBody>> {
    let job_id = query_param(query, "jobId").unwrap_or_default();
    let Some(job) = state.update_jobs.get(&job_id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "update job not found" }),
        ));
    };
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "job": job }),
    ))
}

pub(crate) fn handle_workflow_budget_get(
    query: Option<&str>,
    state: &ProbesState,
) -> Option<Response<RespBody>> {
    let limit = match query_param(query, "limit") {
        None => DEFAULT_WORKFLOW_LIMIT,
        Some(raw) => {
            if !raw.bytes().all(|b| b.is_ascii_digit()) || raw.is_empty() {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": {
                            "code": "invalid_limit",
                            "message": "limit must be a non-negative integer",
                        }
                    }),
                ));
            }
            raw.parse::<usize>()
                .unwrap_or(WORKFLOW_EVENT_CAPACITY)
                .min(WORKFLOW_EVENT_CAPACITY)
        }
    };

    if let Some(raw_root) = query_param(query, "root") {
        let trimmed = raw_root.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_ROOT_ID_LENGTH {
            return Some(invalid_root_response());
        }
        let snapshot = state.workflow_roots.get(trimmed).cloned();
        let events: Vec<_> = state
            .workflow_events
            .iter()
            .filter(|e| e.root_id == trimmed)
            .take(limit)
            .cloned()
            .collect();
        return Some(json_response(
            StatusCode::OK,
            &json!({ "root": snapshot, "events": events }),
        ));
    }

    let roots: Vec<_> = state.workflow_roots.values().take(limit).cloned().collect();
    let events: Vec<_> = state.workflow_events.iter().take(limit).cloned().collect();
    Some(json_response(
        StatusCode::OK,
        &json!({ "roots": roots, "events": events }),
    ))
}

pub(crate) fn handle_workflow_budget_clear(
    body: &[u8],
    state: &mut ProbesState,
) -> Option<Response<RespBody>> {
    let obj = parse_json_object(body).unwrap_or_default();
    let Some(raw_root) = obj.get("root").and_then(|v| v.as_str()) else {
        return Some(invalid_root_response());
    };
    let trimmed = raw_root.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ROOT_ID_LENGTH {
        return Some(invalid_root_response());
    }
    let Some(before) = state.workflow_roots.remove(trimmed) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({
                "error": {
                    "code": "unknown_root",
                    "message": "root is not currently tracked",
                }
            }),
        ));
    };
    Some(json_response(
        StatusCode::OK,
        &json!({ "cleared": true, "root": trimmed, "before": before }),
    ))
}

fn invalid_root_response() -> Response<RespBody> {
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({
            "error": {
                "code": "invalid_root",
                "message": "root must be a non-empty string of at most 200 characters",
            }
        }),
    )
}
