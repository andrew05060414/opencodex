//! Live model catalog gathering (P16-27b) and Codex catalog writer/sync (P16-19).
//!
//! Keeps `#![forbid(unsafe_code)]`, zero new Cargo dependencies, and TS byte-level
//! serialization parity across `catalog.json` and `models_cache.json`.

pub mod auto_refresh;
pub mod entry_derive;
pub mod gather;
pub mod heal_recovery;
pub mod lock;
pub mod model_cache;
pub mod multi_agent;
pub mod ordered_json;
pub mod payload_parse;
pub mod provider_fetch;
pub mod retained_sync;
pub mod route_decision;
pub mod route_presets;
pub mod route_sizing;
pub mod routes;
pub mod self_heal;
pub mod singleflight;
pub mod writer;

use serde::{Deserialize, Serialize};

pub use auto_refresh::{
    CATALOG_AUTO_REFRESH_DEFAULT_INTERVAL_MS, CATALOG_AUTO_REFRESH_INITIAL_DELAY_MS,
    CATALOG_AUTO_REFRESH_MIN_INTERVAL_MS, CatalogAutoRefreshConfig, CatalogAutoRefreshHandle,
};
pub use gather::{
    CatalogGatherer, GatherResult, ProviderGatherInput, ProviderModelOutcome, ProviderOutcomeState,
};
pub use heal_recovery::{
    CATALOG_HEAL_MAX_BYTES, CatalogObservation, ObservedCatalogContent, RecoveryOutcome,
    observe_catalog_heal_file, recover_corrupted_catalog,
};
pub use lock::{
    CatalogLockConfig, CatalogSerializationOutcome, CatalogWriteIntent, CatalogWriteOptions,
    CatalogWritePermit, CatalogWritePermitRefusal, LockUnavailableReason,
    assert_catalog_write_permit, catalog_write_permit_context, is_catalog_write_permit_live,
    resolve_catalog_lock_path, with_catalog_write_serialization,
};
pub use model_cache::{DEFAULT_MODEL_CACHE_TTL_MS, MODELS_FETCH_FAILURE_COOLDOWN_MS, ModelCache};
pub use multi_agent::{
    MultiAgentModeOptions, apply_multi_agent_mode, ensure_strict_catalog_fields,
    normalize_routed_catalog_entry,
};
pub use ordered_json::{OrderedJson, OrderedObject, parse_ordered_json};
pub use payload_parse::{parse_models_payload, provider_models_url};
pub use provider_fetch::{
    HttpProviderFetcher, ProviderFetchError, ProviderFetchRequest, ProviderFetchResult,
    ProviderFetcher,
};
pub use retained_sync::{
    CodexCacheInvalidationOutcome, CodexCatalogSyncOptions, RetainedCatalogSyncResult,
    SyncSkippedReason, invalidate_codex_models_cache, invalidate_codex_models_cache_with_permit,
    sync_catalog_models,
};
pub use route_decision::{DecisionDiscoveryResponse, system_one_endpoint};
pub use route_sizing::{InjectionSuggestResponse, RoleAutoAssignResponse};
pub use routes::{
    CatalogRefreshOutcome, CatalogRouteConfig, CatalogRouteRuntime, CatalogSyncHook,
    ModelDiscoveryPutResponse, ModelDiscoveryRefreshResponse, ModelPresetsPutResponse,
    RouteProviderEntry, dispatch_catalog_route, has_model_preset, materialize_model_preset,
};
pub use self_heal::{
    CATALOG_HEAL_MAX_ATTEMPTS, CATALOG_HEAL_MAX_HEALS, CATALOG_HEAL_RECHECK_MS,
    CATALOG_HEAL_TICK_MS, CATALOG_HEAL_WINDOW_MS, CatalogSelfHealConfig, CatalogSelfHealGate,
    CatalogSelfHealGates, CatalogSelfHealHandle, CatalogSelfHealRecord, CatalogSelfHealState,
    evaluate_catalog_self_heal_gates,
};
pub use singleflight::{
    AdmissionGate, AdmissionMetrics, CatalogGatherBusyError, MAX_CONCURRENT_CATALOG_GATHERS,
    SingleFlight, SingleFlightError, SingleFlightMetrics,
};
pub use writer::{
    CatalogBackupPublication, CatalogFileReplacement, CatalogWriteError, PreparedCatalogFileWrite,
    atomic_write_file, catalog_backup_path_for, format_codex_models_cache,
    legacy_catalog_backup_path, prepared_bytes_differ_from_disk,
    publish_hashed_codex_catalog_backup, publish_legacy_codex_catalog_backup,
    replace_active_codex_catalog, replace_codex_models_cache,
};

/// Provenance key recording the pre-stamp `multi_agent_version` value so returning
/// to `"default"` restores original pins (`src/codex/catalog/parsing.ts`).
pub const MULTI_AGENT_ORIGIN_FIELD: &str = "opencodex_multi_agent_version_origin";

/// Multi-agent surface mode (`src/types/multi-agent.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MultiAgentMode {
    #[serde(rename = "default")]
    #[default]
    Default,
    #[serde(rename = "v1")]
    V1,
    #[serde(rename = "v2")]
    V2,
    #[serde(rename = "v2-plaintext")]
    V2Plaintext,
}

/// Per-model override mode (`Exclude<MultiAgentMode, "default">`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MultiAgentModelMode {
    #[serde(rename = "v1")]
    V1,
    #[serde(rename = "v2")]
    V2,
    #[serde(rename = "v2-plaintext")]
    V2Plaintext,
}

/// Auth mode for provider model discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderAuthMode {
    #[default]
    ApiKey,
    Oauth,
    Forward,
}

/// Normalized catalog model row returned by live provider discovery & gathering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogModel {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, rename = "owned_by", skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_token_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning_summaries: Option<bool>,
}

impl CatalogModel {
    pub fn minimal(provider: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            provider: provider.into(),
            alias: None,
            display_name: None,
            description: None,
            owned_by: None,
            context_window: None,
            max_input_tokens: None,
            max_output_tokens: None,
            auto_compact_token_limit: None,
            input_modalities: None,
            reasoning_efforts: None,
            default_reasoning_effort: None,
            parallel_tool_calls: None,
            supports_reasoning_summaries: None,
        }
    }

    pub fn catalog_slug(&self) -> String {
        if let Some(alias) = &self.alias {
            return alias.clone();
        }
        crate::slug_codec::routed_slug(&self.provider, &self.id)
    }
}

/// Discovery status observed for one provider (`src/codex/model-cache.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CatalogDiscoveryStatus {
    Ok,
    Failed {
        reason: DiscoveryFailureReason,
        #[serde(
            default,
            rename = "httpStatus",
            skip_serializing_if = "Option::is_none"
        )]
        http_status: Option<u16>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryFailureReason {
    Http,
    Blocked,
    InvalidResponse,
    Network,
    Provider,
}
