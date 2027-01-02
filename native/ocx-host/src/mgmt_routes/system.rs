//! Batch 1 System & Runtime management routes: `/api/system/{status,health,runtime,engine}`
//! and `/api/feature-safety`.

use std::path::Path;

use hyper::{Response, StatusCode};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::health::PackageGuardStatus;
use crate::management::{
    BUILD_SHA, BUILD_SHA_SOURCE, RespBody, VERSION, build_dirty, json_response,
};
use crate::mgmt_routes::feature_safety::feature_safety_status_json;
pub use crate::mgmt_routes::runtime::handle_system_runtime;
use crate::mgmt_routes::sanitize::{
    MAX_PASSIVE_JSON_BYTES, PassiveFileRead, clean_hex, clean_ident, clean_semver, is_secret_free,
    read_bounded_home_file, sanitize_output_tree,
};
use crate::state::{HomeOwnershipSnapshot, HostState};

pub const SYSTEM_RUNTIME_SCHEMA: &str = "ocx.system-runtime/1";
pub const STATE_MANIFEST_SCHEMA: u64 = 1;
pub const CONFIG_SCHEMA_VERSION: u64 = 2;
pub const PROTOCOL_CONTRACT_VERSION: &str = "2026-09-25.2";
const HOME_LOCK_UNSUPPORTED: &str = "home-lock-unsupported";
const MAX_WRITER_EPOCH: i64 = (1i64 << 48) - 1;
const MAX_REQUESTED_ENGINE_DISPLAY_LEN: usize = 4096;

pub const KNOWN_STORE_FORMATS: [(&str, u64); 12] = [
    ("config", CONFIG_SCHEMA_VERSION),
    ("config-mutation", 1),
    ("feature-safety", 1),
    ("auth", 1),
    ("admin-api-token", 1),
    ("dashboard-sessions", 1),
    ("home-lease", 1),
    ("home-lease-descriptor", 1),
    ("usage-ledger", 1),
    ("usage-filter-index", 7),
    ("responses-state", 2),
    ("service-state", 2),
];

#[derive(Debug, Clone)]
pub struct StateManifestSummary {
    pub status: &'static str,
    pub schema: u64,
    pub written_by_version: Option<String>,
    pub written_by_engine: Option<String>,
    pub recorded_store_count: Option<usize>,
    pub recorded_config_format: Option<u64>,
}

fn is_valid_home_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

pub fn read_state_manifest_summary(home_dir: &Path) -> StateManifestSummary {
    let text =
        match read_bounded_home_file(home_dir, &["state-manifest.json"], MAX_PASSIVE_JSON_BYTES) {
            PassiveFileRead::Missing => {
                return StateManifestSummary {
                    status: "missing",
                    schema: STATE_MANIFEST_SCHEMA,
                    written_by_version: None,
                    written_by_engine: None,
                    recorded_store_count: None,
                    recorded_config_format: None,
                };
            }
            PassiveFileRead::Unreadable => {
                return StateManifestSummary {
                    status: "unknown",
                    schema: STATE_MANIFEST_SCHEMA,
                    written_by_version: None,
                    written_by_engine: None,
                    recorded_store_count: None,
                    recorded_config_format: None,
                };
            }
            PassiveFileRead::Ok(t) => t,
        };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return corrupt_manifest();
    };
    if let Some(schema) = root.get("schema").and_then(Value::as_u64)
        && schema > STATE_MANIFEST_SCHEMA
    {
        return StateManifestSummary {
            status: "unsupported",
            schema,
            written_by_version: None,
            written_by_engine: None,
            recorded_store_count: None,
            recorded_config_format: None,
        };
    }
    let schema_ok = root
        .get("schema")
        .and_then(Value::as_u64)
        .is_some_and(|s| s >= 1);
    let home_id_ok = root
        .get("homeId")
        .and_then(Value::as_str)
        .is_some_and(is_valid_home_id);
    let stores = root.get("stores").and_then(Value::as_object);
    let written_by = root.get("writtenBy").and_then(Value::as_object);
    let wb_ver = written_by
        .and_then(|w| w.get("version"))
        .and_then(Value::as_str);
    let wb_eng = written_by
        .and_then(|w| w.get("engine"))
        .and_then(Value::as_str);

    let known_rows_valid = stores.is_some_and(|map| {
        KNOWN_STORE_FORMATS.iter().all(|(id, _)| {
            !map.contains_key(*id)
                || map
                    .get(*id)
                    .and_then(Value::as_object)
                    .and_then(|row| row.get("format"))
                    .and_then(Value::as_u64)
                    .is_some_and(|fmt| fmt >= 1)
        })
    });

    if schema_ok
        && home_id_ok
        && known_rows_valid
        && let (Some(stores), Some(ver), Some(eng)) = (stores, wb_ver, wb_eng)
    {
        let recorded_config_format = stores
            .get("config")
            .and_then(Value::as_object)
            .and_then(|c| c.get("format"))
            .and_then(Value::as_u64);
        StateManifestSummary {
            status: "ready",
            schema: root
                .get("schema")
                .and_then(Value::as_u64)
                .unwrap_or(STATE_MANIFEST_SCHEMA),
            written_by_version: Some(
                clean_semver(Some(ver)).unwrap_or_else(|| "unknown".to_owned()),
            ),
            written_by_engine: Some(clean_ident(Some(eng)).unwrap_or_else(|| "unknown".to_owned())),
            recorded_store_count: Some(stores.len()),
            recorded_config_format,
        }
    } else {
        corrupt_manifest()
    }
}

fn corrupt_manifest() -> StateManifestSummary {
    StateManifestSummary {
        status: "corrupt",
        schema: STATE_MANIFEST_SCHEMA,
        written_by_version: None,
        written_by_engine: None,
        recorded_store_count: None,
        recorded_config_format: None,
    }
}

pub struct HomeLeaseView {
    pub state: &'static str,
    pub writer_epoch: Option<i64>,
    pub engine_switch_blocked: Option<&'static str>,
}

pub fn read_home_lease_view(state: &HostState) -> HomeLeaseView {
    read_home_lease_view_with(state, state.home_ownership_snapshot())
}

fn read_home_lease_view_with(state: &HostState, ownership: HomeOwnershipSnapshot) -> HomeLeaseView {
    if let PassiveFileRead::Ok(text) = read_bounded_home_file(
        &state.home_dir,
        &["home-lease.json"],
        MAX_PASSIVE_JSON_BYTES,
    ) && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
    {
        let epoch = obj
            .get("writerEpoch")
            .and_then(Value::as_i64)
            .filter(|&v| (1..=MAX_WRITER_EPOCH).contains(&v));
        let blocked = obj
            .get("engineSwitchBlocked")
            .and_then(Value::as_str)
            .filter(|&v| v == HOME_LOCK_UNSUPPORTED)
            .map(|_| HOME_LOCK_UNSUPPORTED);
        let released = obj
            .get("released")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let lease_state = if blocked.is_some() && !released {
            "unsupported"
        } else if ownership.lock_held {
            "held"
        } else {
            "unheld"
        };
        let writer_epoch = match lease_state {
            "unheld" => None,
            "held" | "unsupported" => epoch.or(ownership.writer_epoch),
            _ => None,
        };
        return HomeLeaseView {
            state: lease_state,
            writer_epoch,
            engine_switch_blocked: if lease_state == "unsupported" {
                blocked
            } else {
                None
            },
        };
    }
    HomeLeaseView {
        state: if ownership.lock_held {
            "held"
        } else {
            "unheld"
        },
        writer_epoch: if ownership.lock_held {
            ownership.writer_epoch
        } else {
            None
        },
        engine_switch_blocked: None,
    }
}

pub enum PersistedEngineRequest {
    DefaultTs,
    Requested(String),
    Unavailable,
}

pub fn read_persisted_engine_request(home_dir: &Path) -> PersistedEngineRequest {
    match read_bounded_home_file(home_dir, &["config.json"], MAX_PASSIVE_JSON_BYTES) {
        PassiveFileRead::Missing => PersistedEngineRequest::DefaultTs,
        PassiveFileRead::Unreadable => PersistedEngineRequest::Unavailable,
        PassiveFileRead::Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => match map.get("engine") {
                None | Some(Value::Null) => PersistedEngineRequest::DefaultTs,
                Some(Value::String(s)) => PersistedEngineRequest::Requested(s.clone()),
                Some(_) => PersistedEngineRequest::Unavailable,
            },
            _ => PersistedEngineRequest::Unavailable,
        },
    }
}

pub struct EngineBlocker {
    pub kind: &'static str,
    pub id: &'static str,
    pub message: &'static str,
}

pub fn resolve_engine_blockers(requested: &str, lock_blocked: bool) -> Vec<EngineBlocker> {
    let mut blockers = Vec::new();
    if requested != "ts" {
        if requested == "rust" {
            blockers.push(EngineBlocker {
                kind: "version",
                id: "rust-engine",
                message: "Rust is unavailable in this version. The proxy uses TypeScript.",
            });
        } else {
            blockers.push(EngineBlocker {
                kind: "version",
                id: "unknown-engine",
                message: "This version does not recognize the requested engine. The proxy uses TypeScript.",
            });
        }
    }
    if lock_blocked {
        blockers.push(EngineBlocker {
            kind: "home",
            id: HOME_LOCK_UNSUPPORTED,
            message: "OpenCodex cannot lock this home. Engine changes are blocked.",
        });
    }
    blockers
}

fn engine_diagnostics_fields(home_dir: &Path, lease: &HomeLeaseView) -> Map<String, Value> {
    let mut out = Map::new();
    match build_engine_selection_dto(home_dir, lease) {
        Some(selection) => {
            if let Ok(val) = serde_json::to_value(selection) {
                out.insert("engineSelection".into(), val);
            }
        }
        None => {
            out.insert("engineSelectionUnavailable".into(), json!(true));
        }
    }
    out
}

pub fn clean_role(raw: Option<&str>) -> &'static str {
    match raw {
        None | Some("standalone") => "standalone",
        Some("hub") => "hub",
        Some("client") => "client",
        Some(_) => "unknown",
    }
}

pub fn package_status_str(status: PackageGuardStatus) -> &'static str {
    match status {
        PackageGuardStatus::Ok => "ok",
        PackageGuardStatus::Replaced => "replaced",
        PackageGuardStatus::Unreadable => "unreadable",
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SpendLedgerHealthDto {
    ownership: &'static str,
    initialized: bool,
    configured: bool,
    degraded: bool,
    persist_failures: u64,
    corrupt_records: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HomeLeaseDto {
    state: &'static str,
    writer_epoch: Option<i64>,
    engine_switch_blocked: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EngineBlockerDto {
    kind: &'static str,
    id: &'static str,
    message: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EngineSelectionDto {
    requested: String,
    engine: &'static str,
    blockers: Vec<EngineBlockerDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_truncated: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CoreBrainHealthDto {
    backend: &'static str,
    abi_version: u64,
    wasm_enabled: bool,
    fallback_reason: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemHealthDto {
    status: &'static str,
    service: &'static str,
    version: &'static str,
    uptime: f64,
    pid: u32,
    spend_ledger: SpendLedgerHealthDto,
    home_lease: HomeLeaseDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_selection: Option<EngineSelectionDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_selection_unavailable: Option<bool>,
    core_brain: CoreBrainHealthDto,
}

fn build_engine_selection_dto(
    home_dir: &Path,
    lease: &HomeLeaseView,
) -> Option<EngineSelectionDto> {
    let lock_blocked = lease.engine_switch_blocked.is_some();
    let requested = match read_persisted_engine_request(home_dir) {
        PersistedEngineRequest::DefaultTs => "ts".to_owned(),
        PersistedEngineRequest::Requested(r) => r,
        PersistedEngineRequest::Unavailable => return None,
    };
    let blockers = resolve_engine_blockers(&requested, lock_blocked)
        .into_iter()
        .map(|b| EngineBlockerDto {
            kind: b.kind,
            id: b.id,
            message: b.message,
        })
        .collect();
    let (display_requested, requested_truncated) = if !is_secret_free(&requested) {
        ("unknown".to_owned(), None)
    } else if requested.chars().count() > MAX_REQUESTED_ENGINE_DISPLAY_LEN {
        let truncated: String = requested
            .chars()
            .take(MAX_REQUESTED_ENGINE_DISPLAY_LEN)
            .collect();
        let candidate = format!("{truncated}\u{2026}");
        if is_secret_free(&candidate) {
            (candidate, Some(true))
        } else {
            ("unknown".to_owned(), None)
        }
    } else {
        (requested, None)
    };
    Some(EngineSelectionDto {
        requested: display_requested,
        engine: "ts",
        blockers,
        requested_truncated,
    })
}

/// `GET /api/system/health` — TS-exact authenticated health payload (`system-routes.ts:81-96`).
pub fn handle_system_health(state: &HostState) -> Response<RespBody> {
    let ownership = state.home_ownership_snapshot();
    let lease = read_home_lease_view_with(state, ownership);
    let engine_selection = build_engine_selection_dto(&state.home_dir, &lease);
    let engine_selection_unavailable = engine_selection.is_none().then_some(true);
    let body = SystemHealthDto {
        status: "ok",
        service: "opencodex",
        version: VERSION,
        uptime: state.uptime_secs(),
        pid: std::process::id(),
        spend_ledger: SpendLedgerHealthDto {
            ownership: if ownership.lock_held {
                "held"
            } else {
                "unheld"
            },
            initialized: ownership.spend_ledger_initialized,
            configured: false,
            degraded: false,
            persist_failures: 0,
            corrupt_records: 0,
        },
        home_lease: HomeLeaseDto {
            state: lease.state,
            writer_epoch: lease.writer_epoch,
            engine_switch_blocked: lease.engine_switch_blocked,
        },
        engine_selection,
        engine_selection_unavailable,
        core_brain: CoreBrainHealthDto {
            backend: "ts-fallback",
            abi_version: 1,
            wasm_enabled: false,
            fallback_reason: Some("wasm_disabled"),
        },
    };
    json_response(StatusCode::OK, &body)
}

/// `GET /api/system/status` — passive read-only runtime status overview.
pub fn handle_system_status(state: &HostState) -> Response<RespBody> {
    let lease = read_home_lease_view(state);
    let pkg = state.package_guard().status();
    let status = if state.is_draining() {
        "draining"
    } else if !pkg.is_ok() {
        "restart_required"
    } else {
        "ok"
    };
    let body = json!({
        "status": status,
        "service": "opencodex",
        "version": VERSION,
        "engine": "ts",
        "hostEngine": "rust-m1",
        "pid": std::process::id(),
        "port": state.port(),
        "uptime": state.uptime_secs(),
        "startedAt": state.started_at_iso(),
        "runtimeRole": clean_role(state.config.runtime_role.as_deref()),
        "isDraining": state.is_draining(),
        "activeTurnCount": state.active_turn_count(),
        "siblingMode": state.is_sibling(),
        "packageStatus": package_status_str(pkg),
        "buildSha": clean_hex(Some(BUILD_SHA), 40),
        "buildShaSource": BUILD_SHA_SOURCE,
        "buildDirty": build_dirty(),
        "providerCount": state.config.providers.len(),
        "comboCount": state.config.combos.len(),
        "homeLease": {
            "state": lease.state,
            "writerEpoch": lease.writer_epoch,
            "engineSwitchBlocked": lease.engine_switch_blocked,
        },
    });
    json_response(StatusCode::OK, &sanitize_output_tree(body))
}

/// `GET /api/system/engine` — passive read-only engine selection & host diagnostics.
pub fn handle_system_engine(state: &HostState) -> Response<RespBody> {
    let lease = read_home_lease_view(state);
    let mut body = Map::new();
    body.insert(
        "active".into(),
        json!({
            "engine": "ts",
            "version": clean_semver(Some(VERSION)),
            "buildSha": clean_hex(Some(BUILD_SHA), 40),
            "startedAt": state.started_at_iso(),
            "protocol": PROTOCOL_CONTRACT_VERSION,
            "runtimeRole": clean_role(state.config.runtime_role.as_deref()),
        }),
    );
    body.insert(
        "homeLease".into(),
        json!({
            "state": lease.state,
            "writerEpoch": lease.writer_epoch,
            "engineSwitchBlocked": lease.engine_switch_blocked,
        }),
    );
    body.extend(engine_diagnostics_fields(&state.home_dir, &lease));
    json_response(StatusCode::OK, &sanitize_output_tree(Value::Object(body)))
}

/// `GET /api/feature-safety` — TS-exact passive kill-switch status (`feature-safety-routes.ts:11-13`).
pub fn handle_feature_safety(state: &HostState) -> Response<RespBody> {
    let raw_env = crate::config::disable_features_from_env();
    let payload = feature_safety_status_json(&state.home_dir, raw_env.as_deref());
    json_response(StatusCode::OK, &payload)
}
