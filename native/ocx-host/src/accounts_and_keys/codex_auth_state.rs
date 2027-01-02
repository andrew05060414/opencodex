use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use hyper::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{parse_json_object, query_param, random_uuid_v4};
use crate::accounts_and_keys::login_flow::{
    AccountTombstoneWal, LoginCodeError, LoginFlowMachine, LoginHint, LoginMode,
};
use crate::management::{RespBody, json_response};
use crate::secret::SecretString;

pub const MAIN_CODEX_ACCOUNT_ID: &str = "__main__";
pub const DEFAULT_AUTO_SWITCH_THRESHOLD: u8 = 80;
pub const DEFAULT_ACCOUNT_PRIORITY: i32 = 50;
pub const MAIN_DEVICE_REAUTH_TTL_MS: i64 = 900_000;

#[derive(Debug, Clone)]
pub struct CodexPoolAccount {
    pub id: String,
    pub email: Option<String>,
    pub alias: Option<String>,
    pub is_main: bool,
    pub paused: bool,
    pub credits_after_limit: bool,
    pub priority: i32,
    pub cooldown_until_ms: Option<i64>,
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
    pub reset_credits_available: u32,
    pub quota_observations: Vec<CodexQuotaObservation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexQuotaObservation {
    pub observed_at_ms: i64,
    pub five_hour_used_pct: f64,
    pub weekly_used_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LowQuotaEvent {
    pub account_id: String,
    pub at_ms: i64,
    pub remaining_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountPublicView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub is_main: bool,
    pub paused: bool,
    pub credits_after_limit: bool,
    pub priority: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<i64>,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MainDeviceReauthStatus {
    Pending,
    Committing,
    Succeeded,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone)]
pub struct MainDeviceReauthFlow {
    pub flow_id: String,
    pub status: MainDeviceReauthStatus,
    pub verification_uri: String,
    pub user_code: String,
    pub published: bool,
    pub expires_at_ms: i64,
}

impl MainDeviceReauthFlow {
    pub fn to_public_json(&self) -> serde_json::Value {
        json!({
            "flowId": self.flow_id,
            "status": self.status,
            "verificationUri": self.verification_uri,
            "userCode": self.user_code,
            "expiresAt": self.expires_at_ms,
        })
    }
}

pub struct CodexAuthState {
    pub accounts: BTreeMap<String, CodexPoolAccount>,
    pub active_account_id: Option<String>,
    pub pinned_account_id: Option<String>,
    pub preserve_signed_in: bool,
    pub auto_switch_threshold: u8,
    pub login_machine: LoginFlowMachine,
    pub wal: AccountTombstoneWal,
    pub wal_path: PathBuf,
    pub consumed_operations: HashSet<String>,
    pub last_refresh_validated_pending: bool,
    pub main_device_reauth: Option<MainDeviceReauthFlow>,
    pub low_quota_events: Vec<LowQuotaEvent>,
}

impl CodexAuthState {
    pub fn new(wal_path: PathBuf) -> Self {
        Self {
            accounts: BTreeMap::new(),
            active_account_id: None,
            pinned_account_id: None,
            preserve_signed_in: false,
            auto_switch_threshold: DEFAULT_AUTO_SWITCH_THRESHOLD,
            login_machine: LoginFlowMachine::new(),
            wal: AccountTombstoneWal::new(),
            wal_path,
            consumed_operations: HashSet::new(),
            last_refresh_validated_pending: false,
            main_device_reauth: None,
            low_quota_events: Vec::new(),
        }
    }

    pub fn public_accounts(&self) -> Vec<CodexAccountPublicView> {
        self.accounts
            .values()
            .map(|a| CodexAccountPublicView {
                id: a.id.clone(),
                email: a.email.clone(),
                alias: a.alias.clone(),
                is_main: a.is_main,
                paused: a.paused,
                credits_after_limit: a.credits_after_limit,
                priority: a.priority,
                cooldown_until: a.cooldown_until_ms,
                active: self.active_account_id.as_deref() == Some(a.id.as_str()),
            })
            .collect()
    }
}

pub fn is_valid_codex_account_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn exact_flow_id_query(query: Option<&str>) -> Option<String> {
    let q = query?;
    let mut found: Option<String> = None;
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, _) = pair.split_once('=').unwrap_or((pair, ""));
        if k != "flowId" {
            return None;
        }
        found = query_param(Some(pair), "flowId");
    }
    found.filter(|s| !s.trim().is_empty())
}

pub fn handle_main_device_reauth_route(
    method: &Method,
    query: Option<&str>,
    body: &[u8],
    state: &mut CodexAuthState,
    now_ms: i64,
) -> Response<RespBody> {
    match *method {
        Method::POST => {
            if !body.iter().all(u8::is_ascii_whitespace) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": "The reauth-device start takes no request body",
                        "code": "invalid_request",
                    }),
                );
            }
            if let Some(ref flow) = state.main_device_reauth
                && matches!(
                    flow.status,
                    MainDeviceReauthStatus::Pending | MainDeviceReauthStatus::Committing
                )
                && now_ms <= flow.expires_at_ms
            {
                return json_response(
                    StatusCode::CONFLICT,
                    &json!({
                        "error": "A main device reauth flow is already in progress",
                        "code": "flow_busy",
                    }),
                );
            }
            let flow = MainDeviceReauthFlow {
                flow_id: random_uuid_v4(),
                status: MainDeviceReauthStatus::Pending,
                verification_uri: "https://auth.openai.com/codex/device".to_owned(),
                user_code: "OCX-MAIN".to_owned(),
                published: false,
                expires_at_ms: now_ms.saturating_add(MAIN_DEVICE_REAUTH_TTL_MS),
            };
            let payload = flow.to_public_json();
            state.main_device_reauth = Some(flow);
            json_response(StatusCode::OK, &payload)
        }
        Method::GET => {
            let Some(flow_id) = exact_flow_id_query(query) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": "An exact flowId query is required",
                        "code": "invalid_request",
                    }),
                );
            };
            let Some(ref flow) = state.main_device_reauth else {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Unknown or expired reauth flow", "code": "unknown_flow" }),
                );
            };
            if flow.flow_id != flow_id || now_ms > flow.expires_at_ms {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Unknown or expired reauth flow", "code": "unknown_flow" }),
                );
            }
            json_response(StatusCode::OK, &flow.to_public_json())
        }
        Method::DELETE => {
            let Some(flow_id) = exact_flow_id_query(query) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": "An exact flowId query is required",
                        "code": "invalid_request",
                    }),
                );
            };
            let Some(ref mut flow) = state.main_device_reauth else {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Unknown or expired reauth flow", "code": "unknown_flow" }),
                );
            };
            if flow.flow_id != flow_id || now_ms > flow.expires_at_ms {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Unknown or expired reauth flow", "code": "unknown_flow" }),
                );
            }
            if !flow.published && flow.status == MainDeviceReauthStatus::Pending {
                flow.status = MainDeviceReauthStatus::Cancelled;
            }
            json_response(StatusCode::OK, &flow.to_public_json())
        }
        _ => json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({ "error": "Method not allowed", "code": "method_not_allowed" }),
        ),
    }
}

pub fn handle_low_quota_events(query: Option<&str>, state: &CodexAuthState) -> Response<RespBody> {
    let limit = match query_param(query, "limit") {
        None => 20usize,
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": {
                            "code": "invalid_limit",
                            "message": "limit must be a non-negative integer",
                        }
                    }),
                );
            }
            raw.parse::<usize>().unwrap_or(100).min(100)
        }
    };
    let events: Vec<_> = state.low_quota_events.iter().take(limit).cloned().collect();
    json_response(StatusCode::OK, &json!({ "events": events }))
}

pub(crate) fn handle_login_start(
    body: &[u8],
    state: &mut CodexAuthState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let obj = parse_json_object(body).unwrap_or_default();
    let use_device = obj.get("device").and_then(|v| v.as_bool()).unwrap_or(false);
    let mode = if use_device {
        LoginMode::Device
    } else if obj.get("mode").and_then(|v| v.as_str()) == Some("code") {
        LoginMode::Code
    } else {
        LoginMode::Callback
    };
    let reauth_id = obj
        .get("accountId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let hint = match mode {
        LoginMode::Device => LoginHint {
            url: "https://auth.openai.com/codex/device".to_owned(),
            instructions: Some("Enter code: OCX-DEV1".to_owned()),
            device_code: Some("OCX-DEV1".to_owned()),
        },
        _ => LoginHint {
            url: "https://auth.openai.com/oauth/authorize".to_owned(),
            instructions: Some(
                "Complete login in your browser or paste the redirect URL.".to_owned(),
            ),
            device_code: None,
        },
    };
    let device_secret = (mode == LoginMode::Device).then(|| SecretString::new(random_uuid_v4()));
    match state.login_machine.start_flow(
        "chatgpt",
        mode,
        hint.clone(),
        reauth_id,
        device_secret,
        None,
        now_ms,
    ) {
        Ok((flow_id, _, rec)) => Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "flowId": flow_id,
                "mode": rec.mode,
                "url": hint.url,
                "instructions": hint.instructions,
                "deviceCode": hint.device_code,
                "expiresAt": rec.expires_at_ms,
            }),
        )),
        Err(msg) => Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": msg }),
        )),
    }
}

pub(crate) fn handle_login_code(
    body: &[u8],
    state: &mut CodexAuthState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "malformed_input" }),
        ));
    };
    let input = obj
        .get("input")
        .or_else(|| obj.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let flow_id = obj.get("flowId").and_then(|v| v.as_str());
    match state
        .login_machine
        .submit_paste_code("chatgpt", flow_id, input, now_ms)
    {
        Ok((matched_flow_id, _)) => Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "flowId": matched_flow_id }),
        )),
        Err(err) => {
            let status = if err == LoginCodeError::NoPendingLogin {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            Some(json_response(
                status,
                &json!({ "ok": false, "error": err.as_str() }),
            ))
        }
    }
}

pub(crate) fn handle_login_cancel(
    body: &[u8],
    state: &mut CodexAuthState,
) -> Option<Response<RespBody>> {
    let obj = parse_json_object(body).unwrap_or_default();
    let flow_id = obj.get("flowId").and_then(|v| v.as_str());
    match state.login_machine.cancel_flow("chatgpt", flow_id) {
        Ok(cancelled) => Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "cancelled": cancelled }),
        )),
        Err(msg) => Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": msg }),
        )),
    }
}
