//! Dispatcher and model-discovery handlers for the 6 `pending: models`
//! management routes:
//! - `PUT /api/model-discovery`
//! - `POST /api/model-discovery/refresh`
//! - `PUT /api/model-presets` (delegated to `route_presets`)
//! - `GET /api/combos/decision-discovery` (delegated to `route_sizing`)
//! - `POST /api/injection-model/suggest` (delegated to `route_sizing`)
//! - `POST /api/codex-agent-roles/auto-assign` (delegated to `route_sizing`)

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::catalog::CatalogDiscoveryStatus;
use crate::catalog::gather::{CatalogGatherer, ProviderGatherInput, ProviderOutcomeState};
use crate::catalog::route_decision::handle_get_decision_discovery;
pub use crate::catalog::route_decision::{DecisionDiscoveryResponse, system_one_endpoint};
use crate::catalog::route_presets::handle_put_model_presets;
pub use crate::catalog::route_presets::{
    ModelPresetsPutResponse, has_model_preset, materialize_model_preset,
};
pub use crate::catalog::route_sizing::{
    InjectionSuggestResponse, ROLE_INSTRUCTIONS_EXCERPT_CHARS, RoleAutoAssignResponse,
};
use crate::catalog::route_sizing::{handle_post_injection_suggest, handle_post_role_auto_assign};
use crate::management::{RespBody, json_response};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPresetState {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownModelBaseline {
    pub ids: Vec<String>,
    pub removed: Vec<String>,
    pub updated_at: String,
    pub separate_limits: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentArrivalRow {
    pub id: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RouteProviderEntry {
    pub gather: ProviderGatherInput,
    pub default_model: Option<String>,
    pub new_model_policy: Option<String>,
    pub model_preset: Option<ModelPresetState>,
    pub initial_model_selection_pending: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CatalogRouteConfig {
    pub providers: BTreeMap<String, RouteProviderEntry>,
    pub global_new_model_policy: Option<String>,
    pub known_models: BTreeMap<String, KnownModelBaseline>,
    pub recent_arrivals: BTreeMap<String, Vec<RecentArrivalRow>>,
    pub default_codex_model: Option<String>,
    pub injection_model: Option<String>,
    pub injection_effort: Option<String>,
    pub codex_home: Option<PathBuf>,
    pub lazycodex_detected: bool,
}

pub type CatalogSyncHook = Arc<dyn Fn(&CatalogRouteConfig) -> CatalogRefreshOutcome + Send + Sync>;

/// Shared runtime backing the 6 catalog management route handlers.
pub struct CatalogRouteRuntime {
    pub gatherer: Arc<CatalogGatherer>,
    pub config: Mutex<CatalogRouteConfig>,
    pub catalog_sync_hook: Option<CatalogSyncHook>,
}

impl CatalogRouteRuntime {
    pub fn new(gatherer: Arc<CatalogGatherer>, config: CatalogRouteConfig) -> Self {
        Self {
            gatherer,
            config: Mutex::new(config),
            catalog_sync_hook: None,
        }
    }

    pub fn with_catalog_sync_hook(mut self, hook: CatalogSyncHook) -> Self {
        self.catalog_sync_hook = Some(hook);
        self
    }

    pub fn snapshot_gather_inputs(&self) -> Vec<ProviderGatherInput> {
        self.config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .providers
            .values()
            .map(|p| p.gather.clone())
            .collect()
    }

    pub(crate) fn run_catalog_sync(&self) -> CatalogRefreshOutcome {
        let Some(hook) = &self.catalog_sync_hook else {
            return CatalogRefreshOutcome::skipped("not-configured");
        };
        let snapshot = self
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        hook(&snapshot)
    }
}

/// Formats the current wall-clock time as UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn format_utc_now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRefreshOutcome {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

impl CatalogRefreshOutcome {
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            status: "skipped".to_owned(),
            reason: Some(reason.into()),
            retryable: Some(false),
        }
    }

    pub fn committed() -> Self {
        Self {
            status: "committed".to_owned(),
            reason: None,
            retryable: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDiscoveryPutResponse {
    pub ok: bool,
    pub policy: String,
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_bootstrapped: Option<bool>,
    pub catalog_refresh: CatalogRefreshOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDiscoveryRefreshResponse {
    pub ok: bool,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<CatalogDiscoveryStatus>,
    pub live_model_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_arrivals: Option<Vec<RecentArrivalRow>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_arrivals: Option<Vec<RecentArrivalRow>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_refresh: Option<CatalogRefreshOutcome>,
}

/// Dispatches any of the 6 `pending: models` management routes.
pub async fn dispatch_catalog_route(
    runtime: &CatalogRouteRuntime,
    method: &Method,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    cancel: &CancellationToken,
) -> Option<Response<RespBody>> {
    match (method, path) {
        (&Method::PUT, "/api/model-discovery") => {
            Some(handle_put_model_discovery(runtime, body, cancel).await)
        }
        (&Method::POST, "/api/model-discovery/refresh") => {
            Some(handle_post_model_discovery_refresh(runtime, body, cancel).await)
        }
        (&Method::PUT, "/api/model-presets") => {
            Some(handle_put_model_presets(runtime, body, cancel).await)
        }
        (&Method::GET, "/api/combos/decision-discovery") => {
            Some(handle_get_decision_discovery(runtime, query, cancel).await)
        }
        (&Method::POST, "/api/injection-model/suggest") => {
            Some(handle_post_injection_suggest(runtime, body, cancel).await)
        }
        (&Method::POST, "/api/codex-agent-roles/auto-assign") => {
            Some(handle_post_role_auto_assign(runtime, body, cancel).await)
        }
        _ => None,
    }
}

pub(crate) fn parse_json_object(
    body: &[u8],
) -> Result<serde_json::Map<String, Value>, Response<RespBody>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        )),
    }
}

async fn handle_put_model_discovery(
    runtime: &CatalogRouteRuntime,
    body: &[u8],
    cancel: &CancellationToken,
) -> Response<RespBody> {
    let obj = match parse_json_object(body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let policy = match obj.get("policy").and_then(Value::as_str) {
        Some(p @ ("on" | "off" | "admit")) => p.to_owned(),
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "policy must be on, off or admit" }),
            );
        }
    };
    let provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let needs_bootstrap = {
        let mut cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref prov_name) = provider {
            let Some(entry) = cfg.providers.get_mut(prov_name) else {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "unknown provider" }),
                );
            };
            entry.new_model_policy = Some(policy.clone());
            false
        } else {
            let was_absent = cfg.global_new_model_policy.is_none();
            cfg.global_new_model_policy = Some(policy.clone());
            policy == "off" && was_absent
        }
    };

    let mut baseline_bootstrapped = None;
    if needs_bootstrap {
        let inputs = runtime.snapshot_gather_inputs();
        if let Ok(gathered) = runtime.gatherer.gather_routed_models(&inputs, cancel).await {
            let now_iso = format_utc_now_iso8601();
            let mut cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
            let names: Vec<String> = cfg.providers.keys().cloned().collect();
            for name in names {
                let mut ids: Vec<String> = gathered
                    .models
                    .iter()
                    .filter(|m| m.provider == name)
                    .map(|m| m.id.clone())
                    .collect();
                ids.sort();
                ids.dedup();
                cfg.known_models
                    .entry(name)
                    .or_insert_with(|| KnownModelBaseline {
                        ids,
                        removed: Vec::new(),
                        updated_at: now_iso.clone(),
                        separate_limits: true,
                    });
            }
            baseline_bootstrapped = Some(true);
        }
    }

    json_response(
        StatusCode::OK,
        &ModelDiscoveryPutResponse {
            ok: true,
            policy,
            provider,
            baseline_bootstrapped,
            catalog_refresh: runtime.run_catalog_sync(),
        },
    )
}

async fn handle_post_model_discovery_refresh(
    runtime: &CatalogRouteRuntime,
    body: &[u8],
    cancel: &CancellationToken,
) -> Response<RespBody> {
    let obj = match parse_json_object(body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let entry = {
        let cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.providers.get(&provider).cloned()
    };
    let Some(entry) = entry else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown provider" }),
        );
    };
    if !entry.gather.live_models {
        return json_response(
            StatusCode::OK,
            &ModelDiscoveryRefreshResponse {
                ok: false,
                provider,
                applicable: Some(false),
                reason: Some("static_catalog".to_owned()),
                discovery: None,
                live_model_count: None,
                new_arrivals: None,
                recent_arrivals: None,
                catalog_refresh: None,
            },
        );
    }
    let Some(_refresh_guard) = runtime
        .gatherer
        .cache()
        .try_enter_provider_in_flight(&provider)
    else {
        return json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": "Model discovery is already in progress. Try again shortly.",
                "code": "discovery_in_progress",
            }),
        );
    };

    let (models, outcome) = runtime
        .gatherer
        .refresh_single_provider(&entry.gather, cancel)
        .await;
    drop(_refresh_guard);
    if cancel.is_cancelled() || !outcome.observed_fresh {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "live model discovery did not produce a fresh observation" }),
        );
    }
    let Some(status) = runtime.gatherer.cache().discovery_status(&provider) else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "live model discovery did not produce an observation" }),
        );
    };

    let now_iso = format_utc_now_iso8601();
    let (new_arrivals, recent_arrivals) = {
        let mut cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        let known: HashSet<String> = cfg
            .known_models
            .get(&provider)
            .map(|b| b.ids.iter().cloned().collect())
            .unwrap_or_default();
        let mut fresh = Vec::new();
        if outcome.state == ProviderOutcomeState::Authoritative {
            for m in &models {
                if !known.is_empty() && !known.contains(&m.id) {
                    fresh.push(RecentArrivalRow {
                        id: m.id.clone(),
                        at: now_iso.clone(),
                        state: Some("active".to_owned()),
                    });
                }
            }
            if !fresh.is_empty() {
                cfg.recent_arrivals
                    .entry(provider.clone())
                    .or_default()
                    .extend(fresh.clone());
            }
            let mut updated_ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
            updated_ids.sort();
            updated_ids.dedup();
            let baseline =
                cfg.known_models
                    .entry(provider.clone())
                    .or_insert_with(|| KnownModelBaseline {
                        ids: Vec::new(),
                        removed: Vec::new(),
                        updated_at: now_iso.clone(),
                        separate_limits: true,
                    });
            baseline.ids = updated_ids;
            baseline.updated_at = now_iso;
        }
        let all = cfg
            .recent_arrivals
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        (fresh, all)
    };

    let catalog_refresh =
        if entry.gather.adapter == "agy-acp" && matches!(status, CatalogDiscoveryStatus::Ok) {
            runtime.run_catalog_sync()
        } else {
            CatalogRefreshOutcome::skipped("not-requested")
        };

    json_response(
        StatusCode::OK,
        &ModelDiscoveryRefreshResponse {
            ok: true,
            provider: provider.clone(),
            applicable: None,
            reason: None,
            discovery: Some(status),
            live_model_count: runtime.gatherer.cache().live_model_count(&provider),
            new_arrivals: Some(new_arrivals),
            recent_arrivals: Some(recent_arrivals),
            catalog_refresh: Some(catalog_refresh),
        },
    )
}
