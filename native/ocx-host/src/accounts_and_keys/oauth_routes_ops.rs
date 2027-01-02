use std::collections::BTreeMap;
use std::path::PathBuf;

use hyper::{Response, StatusCode};
use serde::Serialize;
use serde_json::json;

use crate::accounts_and_keys::atomic_io::parse_json_object;
use crate::accounts_and_keys::login_flow::{
    AccountTombstoneWal, LoginFlowMachine, normalize_optional_label,
};
use crate::auth::principal::ManagementPrincipal;
use crate::management::{RespBody, json_response};
use crate::secret::SecretString;

pub const PUBLIC_OAUTH_PROVIDERS: [&str; 9] = [
    "anthropic",
    "anthropic2",
    "chatgpt",
    "google-antigravity",
    "grok-legacy-oauth",
    "kimi",
    "kiro",
    "meta-muse",
    "xai",
];

#[derive(Debug, Clone)]
pub struct OAuthAccountEntry {
    pub id: String,
    pub email: Option<String>,
    pub alias: Option<String>,
    pub paused: bool,
    pub priority: i32,
    pub auto_switch_threshold_override: Option<u8>,
    pub cooldown_until_ms: Option<i64>,
    pub needs_reauth: bool,
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthAccountPublicView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub paused: bool,
    pub priority: i32,
    pub auto_switch_threshold_override: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<i64>,
    pub needs_reauth: bool,
    pub active: bool,
}

#[derive(Default)]
pub struct ProviderOAuthAccountSet {
    pub active_account_id: Option<String>,
    pub accounts: BTreeMap<String, OAuthAccountEntry>,
    pub affinity_epoch: u64,
}

pub struct OAuthRoutesState {
    pub sets: BTreeMap<String, ProviderOAuthAccountSet>,
    pub login_machine: LoginFlowMachine,
    pub wal: AccountTombstoneWal,
    pub wal_path: PathBuf,
    pub probe_in_flight: bool,
}

impl OAuthRoutesState {
    pub fn new(wal_path: PathBuf) -> Self {
        Self {
            sets: BTreeMap::new(),
            login_machine: LoginFlowMachine::new(),
            wal: AccountTombstoneWal::new(),
            wal_path,
            probe_in_flight: false,
        }
    }
}

pub fn oauth_credential_slot(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kimi-responses" => "kimi".to_owned(),
        other => other.to_owned(),
    }
}

pub fn is_public_oauth_provider(provider: &str) -> bool {
    PUBLIC_OAUTH_PROVIDERS.contains(&provider)
}

pub fn is_anthropic_oauth(provider: &str) -> bool {
    matches!(provider, "anthropic" | "anthropic2")
}

pub fn requires_gui_session_for_meta_muse(provider: &str, principal: ManagementPrincipal) -> bool {
    provider == "meta-muse" && principal != ManagementPrincipal::GuiSession
}

pub fn has_antigravity_risk_ack(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    obj.get("acknowledgeAccountRisk")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub(crate) fn handle_oauth_alias(
    body: &[u8],
    state: &mut OAuthRoutesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    let account_id = obj
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    if account_id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "missing accountId" }),
        ));
    }
    let Some(raw_alias) = obj.get("alias").and_then(|v| v.as_str()) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "alias must be at most 80 printable characters" }),
        ));
    };
    let Ok(normalized) = normalize_optional_label(raw_alias) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "alias must be at most 80 printable characters" }),
        ));
    };
    let Some(acc) = state
        .sets
        .get_mut(&provider)
        .and_then(|s| s.accounts.get_mut(account_id))
    else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    acc.alias = normalized.clone();
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "provider": provider, "accountId": account_id, "alias": normalized }),
    ))
}

pub(crate) fn handle_oauth_pause(
    body: &[u8],
    state: &mut OAuthRoutesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "body must be an object" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    let account_id = obj.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    let Some(paused) = obj.get("paused").and_then(|v| v.as_bool()) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "paused must be a boolean" }),
        ));
    };
    if !is_public_oauth_provider(&provider) || account_id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid provider or accountId" }),
        ));
    }
    let Some(set) = state.sets.get_mut(&provider) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    let Some(acc) = set.accounts.get_mut(account_id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    acc.paused = paused;
    let prev_active = set.active_account_id.clone();
    if paused && set.active_account_id.as_deref() == Some(account_id) {
        set.active_account_id = set
            .accounts
            .values()
            .find(|a| !a.paused)
            .map(|a| a.id.clone());
    } else if !paused && set.active_account_id.is_none() {
        set.active_account_id = Some(account_id.to_owned());
    }
    let active_changed = set.active_account_id != prev_active;
    Some(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "provider": provider,
            "accountId": account_id,
            "paused": paused,
            "activeAccountId": set.active_account_id,
            "activeAccountChanged": active_changed,
        }),
    ))
}

pub(crate) fn handle_oauth_priority(
    body: &[u8],
    state: &mut OAuthRoutesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "body must be an object" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    let account_id = obj.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    if !is_public_oauth_provider(&provider) || account_id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid provider or accountId" }),
        ));
    }
    let priority = match obj.get("priority") {
        Some(serde_json::Value::Null) => 50i32,
        Some(v) => match v.as_i64() {
            Some(p) if (1..=100).contains(&p) => p as i32,
            _ => {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "priority must be null or an integer 1-100" }),
                ));
            }
        },
        None => {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "priority required" }),
            ));
        }
    };
    let Some(acc) = state
        .sets
        .get_mut(&provider)
        .and_then(|s| s.accounts.get_mut(account_id))
    else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    acc.priority = priority;
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "provider": provider, "accountId": account_id, "priority": priority }),
    ))
}

pub(crate) fn handle_oauth_auto_switch(
    body: &[u8],
    state: &mut OAuthRoutesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "body must be an object" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    let account_id = obj.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    if !is_public_oauth_provider(&provider) || account_id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid provider or accountId" }),
        ));
    }
    let threshold = match obj.get("threshold") {
        Some(serde_json::Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(t) if t <= 100 => Some(t as u8),
            _ => {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "threshold must be null or an integer 0-100" }),
                ));
            }
        },
        None => {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "threshold required" }),
            ));
        }
    };
    let Some(acc) = state
        .sets
        .get_mut(&provider)
        .and_then(|s| s.accounts.get_mut(account_id))
    else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    acc.auto_switch_threshold_override = threshold;
    Some(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "provider": provider,
            "accountId": account_id,
            "autoSwitchThresholdOverride": threshold,
        }),
    ))
}

pub(crate) fn handle_oauth_clear_cooldown(
    body: &[u8],
    state: &mut OAuthRoutesState,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    let account_id = obj
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if account_id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "missing accountId" }),
        ));
    }
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    let cleared = state
        .sets
        .get_mut(&provider)
        .and_then(|s| s.accounts.get_mut(account_id))
        .and_then(|a| a.cooldown_until_ms.take())
        .is_some();
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "cleared": cleared }),
    ))
}

pub(crate) fn handle_oauth_import(
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "code": "invalid_document" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    if provider == "google-antigravity" && !has_antigravity_risk_ack(&obj) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "code": "antigravity_risk_acknowledgement_required" }),
        ));
    }
    if requires_gui_session_for_meta_muse(&provider, principal) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "code": "session_required" }),
        ));
    }
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "code": "unsupported_provider" }),
        ));
    }
    let Some(accounts_arr) = obj
        .get("document")
        .and_then(|d| d.get("accounts"))
        .and_then(|a| a.as_array())
    else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "code": "invalid_document" }),
        ));
    };
    let set = state.sets.entry(provider).or_default();
    let mut imported_count = 0usize;
    let mut updated_count = 0usize;
    for item in accounts_arr {
        let Some(id) = item
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(tok) = item
            .get("accessToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let email = item
            .get("email")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let existed = set.accounts.contains_key(id);
        if let Err(err) = state.wal.upsert_explicit_login(
            &state.wal_path,
            id,
            email.clone(),
            None,
            SecretString::new(tok),
            None,
            now_ms,
        ) {
            return Some(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": crate::secret::redact_text(&err) }),
            ));
        }
        set.accounts.insert(
            id.to_owned(),
            OAuthAccountEntry {
                id: id.to_owned(),
                email,
                alias: None,
                paused: false,
                priority: 50,
                auto_switch_threshold_override: None,
                cooldown_until_ms: None,
                needs_reauth: false,
                access_token: SecretString::new(tok),
                refresh_token: None,
            },
        );
        if set.active_account_id.is_none() {
            set.active_account_id = Some(id.to_owned());
        }
        if existed {
            updated_count += 1;
        } else {
            imported_count += 1;
        }
    }
    Some(json_response(
        StatusCode::OK,
        &json!({
            "importedCount": imported_count,
            "updatedCount": updated_count,
            "skippedCount": 0,
        }),
    ))
}

pub(crate) fn handle_oauth_probe(
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    if !matches!(
        principal,
        ManagementPrincipal::AdminToken | ManagementPrincipal::GuiSession
    ) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "account probe requires management authorization" }),
        ));
    }
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "body must be an object" }),
        ));
    };
    let provider = obj
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if provider != "google-antigravity" {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "account probe is not supported for this provider" }),
        ));
    }
    if state.probe_in_flight {
        return Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": "an account probe is already running" }),
        ));
    }
    state.probe_in_flight = true;
    let target_id = obj
        .get("accountId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let resp = match state.sets.get(&provider) {
        None => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ),
        Some(set) => {
            if let Some(id) = target_id
                && !set.accounts.contains_key(id)
            {
                json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "account not found" }),
                )
            } else {
                let results: Vec<_> = set
                    .accounts
                    .values()
                    .filter(|a| target_id.is_none_or(|id| a.id == id))
                    .map(|a| {
                        json!({
                            "accountId": a.id,
                            "ok": !a.needs_reauth,
                            "needsReauth": a.needs_reauth,
                        })
                    })
                    .collect();
                json_response(
                    StatusCode::OK,
                    &json!({ "provider": provider, "probedAtMs": now_ms, "results": results }),
                )
            }
        }
    };
    state.probe_in_flight = false;
    Some(resp)
}
