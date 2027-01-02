use hyper::{Method, Response, StatusCode};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{parse_json_object, query_param, random_uuid_v4};
pub use crate::accounts_and_keys::codex_auth_state::{
    CodexAccountPublicView, CodexAuthState, CodexPoolAccount, CodexQuotaObservation,
    DEFAULT_ACCOUNT_PRIORITY, DEFAULT_AUTO_SWITCH_THRESHOLD, LowQuotaEvent, MAIN_CODEX_ACCOUNT_ID,
    MainDeviceReauthFlow, MainDeviceReauthStatus, is_valid_codex_account_id,
};
use crate::accounts_and_keys::codex_auth_state::{
    handle_login_cancel, handle_login_code, handle_login_start, handle_low_quota_events,
    handle_main_device_reauth_route,
};
use crate::accounts_and_keys::login_flow::normalize_optional_label;
use crate::auth::principal::ManagementPrincipal;
use crate::management::{RespBody, json_response};

fn is_human_gui_session(principal: ManagementPrincipal) -> bool {
    principal == ManagementPrincipal::GuiSession
}

/// Complete `/api/codex-auth` route dispatcher covering all Phase-15 routes
/// (16 core routes + main device reauth 3 + low-quota events 1 + alias/pause/active).
/// Zero tokens are ever serialized into responses.
pub fn handle_codex_auth_route(
    method: &Method,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut CodexAuthState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    if !path.starts_with("/api/codex-auth") {
        return None;
    }

    if path == "/api/codex-auth/main/reauth-device" {
        return Some(handle_main_device_reauth_route(
            method, query, body, state, now_ms,
        ));
    }

    match (method, path) {
        (&Method::GET, "/api/codex-auth/low-quota-events") => {
            Some(handle_low_quota_events(query, state))
        }
        (&Method::GET, "/api/codex-auth/preserve-signed-in") => Some(json_response(
            StatusCode::OK,
            &json!({ "preserveSignedIn": state.preserve_signed_in }),
        )),
        (&Method::PUT, "/api/codex-auth/preserve-signed-in") => {
            let Ok(obj) = parse_json_object(body) else {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "body must be a JSON object" }),
                ));
            };
            let Some(val) = obj.get("preserveSignedIn").and_then(|v| v.as_bool()) else {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "preserveSignedIn must be a boolean" }),
                ));
            };
            state.preserve_signed_in = val;
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "preserveSignedIn": val }),
            ))
        }
        (&Method::GET, "/api/codex-auth/accounts") => Some(json_response(
            StatusCode::OK,
            &json!({
                "accounts": state.public_accounts(),
                "activeCodexAccountId": state.active_account_id,
            }),
        )),
        (&Method::POST, "/api/codex-auth/accounts/refresh") => {
            state.last_refresh_validated_pending = is_human_gui_session(principal);
            Some(json_response(
                StatusCode::OK,
                &json!({
                    "accounts": state.public_accounts(),
                    "validatedPending": state.last_refresh_validated_pending,
                }),
            ))
        }
        (&Method::DELETE, "/api/codex-auth/accounts") => {
            let id = query_param(query, "id").unwrap_or_default();
            if id.is_empty() {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "Missing id" }),
                ));
            }
            if id != MAIN_CODEX_ACCOUNT_ID && !is_valid_codex_account_id(&id) {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "Invalid account id format" }),
                ));
            }
            if let Err(err) = state.wal.tombstone_account(&state.wal_path, &id, now_ms) {
                return Some(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": crate::secret::redact_text(&err) }),
                ));
            }
            state.accounts.remove(&id);
            if state.active_account_id.as_deref() == Some(id.as_str()) {
                state.active_account_id = state
                    .accounts
                    .values()
                    .find(|a| !a.paused)
                    .map(|a| a.id.clone());
            }
            if state.pinned_account_id.as_deref() == Some(id.as_str()) {
                state.pinned_account_id = None;
            }
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "catalogRefresh": { "status": "ok" } }),
            ))
        }
        (&Method::POST, "/api/codex-auth/accounts/clear-cooldown") => {
            let Ok(obj) = parse_json_object(body) else {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "invalid JSON body" }),
                ));
            };
            let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            if id != MAIN_CODEX_ACCOUNT_ID && !is_valid_codex_account_id(id) {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "Invalid account id format" }),
                ));
            }
            let cleared = state
                .accounts
                .get_mut(id)
                .and_then(|acc| acc.cooldown_until_ms.take())
                .is_some();
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "id": id, "cleared": cleared }),
            ))
        }
        (&Method::PUT, "/api/codex-auth/accounts/credits") => handle_credits(body, state),
        (&Method::PUT, "/api/codex-auth/accounts/alias") => handle_alias(body, state),
        (&Method::PUT, "/api/codex-auth/accounts/pause") => handle_pause(body, state),
        (&Method::PUT, "/api/codex-auth/active") => handle_set_active(body, state),
        (&Method::GET, "/api/codex-auth/active") => Some(json_response(
            StatusCode::OK,
            &json!({
                "activeCodexAccountId": state.active_account_id,
                "pinned": state.pinned_account_id.is_some(),
                "pinnedAccountId": state.pinned_account_id,
                "autoSwitchThreshold": state.auto_switch_threshold,
            }),
        )),
        (&Method::GET, "/api/codex-auth/quota/history") => handle_quota_history(query, state),
        (&Method::GET, "/api/codex-auth/quota/pool-windows") => {
            let windows: Vec<_> = state
                .accounts
                .values()
                .map(|a| {
                    let latest = a.quota_observations.last();
                    json!({
                        "accountId": a.id,
                        "paused": a.paused,
                        "fiveHourUsedPct": latest.map(|o| o.five_hour_used_pct),
                        "weeklyUsedPct": latest.map(|o| o.weekly_used_pct),
                    })
                })
                .collect();
            Some(json_response(
                StatusCode::OK,
                &json!({ "windows": windows }),
            ))
        }
        (&Method::GET, "/api/codex-auth/reset-credits") => {
            let account_id = query_param(query, "accountId").unwrap_or_default();
            if account_id.is_empty() {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "accountId required" }),
                ));
            }
            let Some(acc) = state.accounts.get(&account_id) else {
                return Some(json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Account not found" }),
                ));
            };
            Some(json_response(
                StatusCode::OK,
                &json!({
                    "accountId": acc.id,
                    "available": acc.reset_credits_available,
                    "credits": [],
                }),
            ))
        }
        (&Method::POST, "/api/codex-auth/reset-credits/consume") => {
            handle_consume_reset(body, principal, state, "generic")
        }
        (&Method::POST, "/api/codex-auth/reset-credits/consume-selected") => {
            handle_consume_reset(body, principal, state, "selected")
        }
        (&Method::POST, "/api/codex-auth/reset-credits/consume-confirmed") => {
            handle_consume_reset(body, principal, state, "confirmed")
        }
        (&Method::POST, "/api/codex-auth/login") => handle_login_start(body, state, now_ms),
        (&Method::POST, "/api/codex-auth/login/code") => handle_login_code(body, state, now_ms),
        (&Method::POST, "/api/codex-auth/login/cancel") => handle_login_cancel(body, state),
        (&Method::GET, "/api/codex-auth/login-status") => {
            let flow_id = query_param(query, "flowId");
            let status = state
                .login_machine
                .get_status("chatgpt", flow_id.as_deref(), now_ms);
            Some(json_response(StatusCode::OK, &status))
        }
        _ => None,
    }
}

fn handle_credits(body: &[u8], state: &mut CodexAuthState) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "body must be an object" }),
        ));
    };
    if let Some(all_val) = obj.get("all") {
        let Some(all_bool) = all_val.as_bool() else {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "all must be a boolean" }),
            ));
        };
        for acc in state.accounts.values_mut() {
            acc.credits_after_limit = all_bool;
        }
        let ids: Vec<String> = if all_bool {
            state.accounts.keys().cloned().collect()
        } else {
            Vec::new()
        };
        return Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "all": all_bool, "ids": ids }),
        ));
    }
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    if id != MAIN_CODEX_ACCOUNT_ID && !is_valid_codex_account_id(id) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid account id format" }),
        ));
    }
    let Some(flag) = obj.get("creditsAfterLimit").and_then(|v| v.as_bool()) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "creditsAfterLimit must be a boolean" }),
        ));
    };
    let Some(acc) = state.accounts.get_mut(id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Account not found" }),
        ));
    };
    acc.credits_after_limit = flag;
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "id": id, "creditsAfterLimit": flag }),
    ))
}

fn handle_alias(body: &[u8], state: &mut CodexAuthState) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    if id == MAIN_CODEX_ACCOUNT_ID {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Main Codex account alias is not configurable" }),
        ));
    }
    if !is_valid_codex_account_id(id) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid account id format" }),
        ));
    }
    let Some(raw_alias) = obj.get("alias").and_then(|v| v.as_str()) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Alias must be a string of at most 80 printable characters" }),
        ));
    };
    let Ok(normalized) = normalize_optional_label(raw_alias) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Alias must be a string of at most 80 printable characters" }),
        ));
    };
    let Some(acc) = state.accounts.get_mut(id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Account not found" }),
        ));
    };
    acc.alias = normalized.clone();
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "id": id, "alias": normalized }),
    ))
}

fn handle_pause(body: &[u8], state: &mut CodexAuthState) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    if id != MAIN_CODEX_ACCOUNT_ID && !is_valid_codex_account_id(id) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid account id format" }),
        ));
    }
    let Some(paused) = obj.get("paused").and_then(|v| v.as_bool()) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "paused must be a boolean" }),
        ));
    };
    let Some(acc) = state.accounts.get_mut(id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Account not found" }),
        ));
    };
    acc.paused = paused;
    if paused && state.active_account_id.as_deref() == Some(id) {
        state.active_account_id = state
            .accounts
            .values()
            .find(|a| !a.paused)
            .map(|a| a.id.clone());
    }
    Some(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "id": id,
            "paused": paused,
            "affectedAccountIds": [id],
            "activeCodexAccountId": state.active_account_id,
            "appliesImmediately": true,
        }),
    ))
}

fn handle_set_active(body: &[u8], state: &mut CodexAuthState) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid JSON" }),
        ));
    };
    let Some(raw_val) = obj.get("accountId") else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "accountId must be an account id or null" }),
        ));
    };
    match raw_val {
        serde_json::Value::Null => {
            if let Some(expected) = obj.get("expectedPinnedAccountId").and_then(|v| v.as_str())
                && state.pinned_account_id.as_deref() != Some(expected)
            {
                return Some(json_response(
                    StatusCode::CONFLICT,
                    &json!({ "error": "pinned account changed" }),
                ));
            }
            state.pinned_account_id = None;
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "activeCodexAccountId": state.active_account_id, "pinned": false }),
            ))
        }
        serde_json::Value::String(id) => {
            let Some(acc) = state.accounts.get(id) else {
                return Some(json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Account not found" }),
                ));
            };
            if acc.paused {
                return Some(json_response(
                    StatusCode::CONFLICT,
                    &json!({ "error": "Account is paused" }),
                ));
            }
            state.active_account_id = Some(id.clone());
            state.pinned_account_id = Some(id.clone());
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "activeCodexAccountId": id, "pinned": true }),
            ))
        }
        _ => Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "accountId must be an account id or null" }),
        )),
    }
}

fn handle_quota_history(query: Option<&str>, state: &CodexAuthState) -> Option<Response<RespBody>> {
    let account_id = query_param(query, "accountId").unwrap_or_default();
    if !is_valid_codex_account_id(&account_id) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "A stored pool accountId and optional limit from 1 to 200 are required" }),
        ));
    }
    let limit = match query_param(query, "limit") {
        None => 200usize,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=200).contains(&n) => n,
            _ => {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "A stored pool accountId and optional limit from 1 to 200 are required" }),
                ));
            }
        },
    };
    let Some(acc) = state.accounts.get(&account_id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Unknown pool account" }),
        ));
    };
    let total = acc.quota_observations.len();
    let start = total.saturating_sub(limit);
    let obs = &acc.quota_observations[start..];
    Some(json_response(
        StatusCode::OK,
        &json!({
            "accountId": account_id,
            "observations": obs,
            "truncated": total > limit,
        }),
    ))
}

fn handle_consume_reset(
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut CodexAuthState,
    mode: &str,
) -> Option<Response<RespBody>> {
    if !is_human_gui_session(principal) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "error": {
                    "code": "session_required",
                    "message": "Spending a reset requires a dashboard session.",
                }
            }),
        ));
    }
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "accountId required" }),
        ));
    };
    let account_id = obj.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
    if account_id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "accountId required" }),
        ));
    }
    if mode == "generic" && (obj.contains_key("creditId") || obj.contains_key("credit_id")) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "creditId is only accepted by /api/codex-auth/reset-credits/consume-selected" }),
        ));
    }
    if mode == "confirmed"
        && obj
            .get("accountReceipt")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.trim().is_empty())
    {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid accountReceipt" }),
        ));
    }
    if mode == "selected" {
        if obj
            .get("creditId")
            .and_then(|v| v.as_str())
            .is_none_or(str::is_empty)
        {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "creditId required" }),
            ));
        }
        if obj
            .get("operationId")
            .and_then(|v| v.as_str())
            .is_none_or(str::is_empty)
        {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "operationId required" }),
            ));
        }
    }
    let op_id = obj
        .get("operationId")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(random_uuid_v4);
    let Some(acc) = state.accounts.get_mut(account_id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Account not found" }),
        ));
    };
    if state.consumed_operations.contains(&op_id) {
        return Some(json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "accountId": account_id,
                "operationId": op_id,
                "idempotentReplay": true,
                "remaining": acc.reset_credits_available,
            }),
        ));
    }
    if acc.reset_credits_available == 0 {
        return Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": "no reset credits available" }),
        ));
    }
    acc.reset_credits_available -= 1;
    state.consumed_operations.insert(op_id.clone());
    Some(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "accountId": account_id,
            "operationId": op_id,
            "remaining": acc.reset_credits_available,
        }),
    ))
}
