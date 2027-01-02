use hyper::{Method, Response, StatusCode};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{parse_json_object, query_param};
use crate::accounts_and_keys::login_flow::{LoginCodeError, LoginHint, LoginMode};
pub use crate::accounts_and_keys::oauth_routes_ops::{
    OAuthAccountEntry, OAuthAccountPublicView, OAuthRoutesState, PUBLIC_OAUTH_PROVIDERS,
    ProviderOAuthAccountSet, is_public_oauth_provider, oauth_credential_slot,
};
use crate::accounts_and_keys::oauth_routes_ops::{
    handle_oauth_alias, handle_oauth_auto_switch, handle_oauth_clear_cooldown, handle_oauth_import,
    handle_oauth_pause, handle_oauth_priority, handle_oauth_probe, has_antigravity_risk_ack,
    is_anthropic_oauth, requires_gui_session_for_meta_muse,
};
use crate::auth::principal::ManagementPrincipal;
use crate::management::{RespBody, json_response};

/// Complete `/api/oauth/*` route dispatcher covering all 17+ Phase-15 routes.
/// Zero tokens are ever serialized into responses.
pub fn handle_oauth_route(
    method: &Method,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    if !path.starts_with("/api/oauth") && path != "/api/accounts/events" {
        return None;
    }

    match (method, path) {
        (&Method::GET, "/api/oauth/providers") => {
            let providers: Vec<&str> = PUBLIC_OAUTH_PROVIDERS
                .iter()
                .copied()
                .filter(|p| !requires_gui_session_for_meta_muse(p, principal))
                .collect();
            Some(json_response(
                StatusCode::OK,
                &json!({ "providers": providers }),
            ))
        }
        (&Method::GET, "/api/oauth/status") => {
            let provider =
                oauth_credential_slot(&query_param(query, "provider").unwrap_or_default());
            if !is_public_oauth_provider(&provider) {
                return Some(json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "unknown oauth provider" }),
                ));
            }
            let flow_id = query_param(query, "flowId");
            let status = state
                .login_machine
                .get_status(&provider, flow_id.as_deref(), now_ms);
            Some(json_response(StatusCode::OK, &status))
        }
        (&Method::POST, "/api/oauth/login") => handle_oauth_login(body, principal, state, now_ms),
        (&Method::POST, "/api/oauth/login/cancel") => handle_oauth_cancel(body, state),
        (&Method::POST, "/api/oauth/login/code") => {
            handle_oauth_code(body, principal, state, now_ms)
        }
        (&Method::POST, "/api/oauth/logout") => handle_oauth_logout(query, state, now_ms),
        (&Method::GET, "/api/oauth/accounts") => handle_oauth_accounts_list(query, state),
        (&Method::DELETE, "/api/oauth/accounts") => {
            handle_oauth_account_delete(query, state, now_ms)
        }
        (&Method::PUT, "/api/oauth/accounts/active") => handle_oauth_active(body, state),
        (&Method::PUT, "/api/oauth/accounts/alias") => handle_oauth_alias(body, state),
        (&Method::PUT, "/api/oauth/accounts/pause") => handle_oauth_pause(body, state),
        (&Method::PUT, "/api/oauth/accounts/priority") => handle_oauth_priority(body, state),
        (&Method::PUT, "/api/oauth/accounts/auto-switch") => handle_oauth_auto_switch(body, state),
        (&Method::PUT, "/api/oauth/accounts/affinity-reset") => {
            handle_oauth_affinity_reset(body, state)
        }
        (&Method::POST, "/api/oauth/accounts/clear-cooldown") => {
            handle_oauth_clear_cooldown(body, state)
        }
        (&Method::POST, "/api/oauth/accounts/import") => {
            handle_oauth_import(body, principal, state, now_ms)
        }
        (&Method::POST, "/api/oauth/accounts/probe") => {
            handle_oauth_probe(body, principal, state, now_ms)
        }
        (&Method::GET, "/api/oauth/accounts/diagnostics") => {
            let diagnostics: Vec<_> = state
                .sets
                .iter()
                .map(|(prov, set)| {
                    json!({
                        "provider": prov,
                        "accountCount": set.accounts.len(),
                        "activeAccountId": set.active_account_id,
                    })
                })
                .collect();
            Some(json_response(
                StatusCode::OK,
                &json!({ "providers": diagnostics }),
            ))
        }
        (&Method::GET, "/api/accounts/events") => Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "stream": "account-selection-events" }),
        )),
        _ => None,
    }
}

fn handle_oauth_login(
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    if provider == "google-antigravity" && !has_antigravity_risk_ack(&obj) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "code": "antigravity_risk_acknowledgement_required",
                "error": "Antigravity login requires explicit account risk acknowledgement.",
            }),
        ));
    }
    if requires_gui_session_for_meta_muse(&provider, principal) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "code": "session_required",
                "error": "Meta Muse OAuth login requires a dashboard session.",
            }),
        ));
    }
    let mode_str = obj.get("mode").and_then(|v| v.as_str());
    let device = obj.get("device").and_then(|v| v.as_bool()).unwrap_or(false);
    let mode = match mode_str {
        None | Some("callback") if device => LoginMode::Device,
        None | Some("callback") => LoginMode::Callback,
        Some("code") if !device => LoginMode::Code,
        Some("code") => {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "device_login_unsupported" }),
            ));
        }
        Some(_) => {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "mode must be \"callback\" or \"code\"" }),
            ));
        }
    };
    let reauth_id = obj
        .get("accountId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref acc_id) = reauth_id {
        let exists = state
            .sets
            .get(&provider)
            .is_some_and(|s| s.accounts.contains_key(acc_id));
        if !exists {
            return Some(json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": "Unknown account for reauth" }),
            ));
        }
    }
    let hint = LoginHint {
        url: format!("https://oauth.example.invalid/{provider}/authorize"),
        instructions: Some("Complete sign-in and return to opencodex.".to_owned()),
        device_code: (mode == LoginMode::Device).then(|| "OCX-OAUTH-DEV".to_owned()),
    };
    match state.login_machine.start_flow(
        &provider,
        mode,
        hint.clone(),
        reauth_id,
        None,
        None,
        now_ms,
    ) {
        Ok((flow_id, _, rec)) => Some(json_response(
            StatusCode::OK,
            &json!({
                "url": hint.url,
                "instructions": hint.instructions,
                "deviceCode": hint.device_code,
                "browserLaunch": "skipped",
                "mode": rec.mode,
                "flowId": flow_id,
                "expiresAt": rec.expires_at_ms,
            }),
        )),
        Err(msg) => Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": msg }),
        )),
    }
}

fn handle_oauth_cancel(body: &[u8], state: &mut OAuthRoutesState) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    let flow_id = obj.get("flowId").and_then(|v| v.as_str());
    match state.login_machine.cancel_flow(&provider, flow_id) {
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

fn handle_oauth_code(
    body: &[u8],
    principal: ManagementPrincipal,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "malformed_input" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    if requires_gui_session_for_meta_muse(&provider, principal) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "code": "session_required", "error": "dashboard session required" }),
        ));
    }
    let input = obj
        .get("input")
        .or_else(|| obj.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let flow_id = obj.get("flowId").and_then(|v| v.as_str());
    match state
        .login_machine
        .submit_paste_code(&provider, flow_id, input, now_ms)
    {
        Ok((matched_id, _)) => Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "flowId": matched_id }),
        )),
        Err(code) => {
            let status = if code == LoginCodeError::NoPendingLogin {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            Some(json_response(
                status,
                &json!({ "ok": false, "error": code.as_str() }),
            ))
        }
    }
}

fn handle_oauth_logout(
    query: Option<&str>,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let provider = oauth_credential_slot(&query_param(query, "provider").unwrap_or_default());
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    let ids: Vec<String> = state
        .sets
        .get(&provider)
        .map(|set| set.accounts.keys().cloned().collect())
        .unwrap_or_default();
    for acc_id in &ids {
        if let Err(err) = state.wal.tombstone_account(&state.wal_path, acc_id, now_ms) {
            return Some(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": crate::secret::redact_text(&err) }),
            ));
        }
    }
    state.sets.remove(&provider);
    state.login_machine.clear_provider(&provider);
    Some(json_response(StatusCode::OK, &json!({ "success": true })))
}

fn handle_oauth_accounts_list(
    query: Option<&str>,
    state: &OAuthRoutesState,
) -> Option<Response<RespBody>> {
    let provider = oauth_credential_slot(&query_param(query, "provider").unwrap_or_default());
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    let set = state.sets.get(&provider);
    let active_id = set.and_then(|s| s.active_account_id.clone());
    let accounts: Vec<OAuthAccountPublicView> = set
        .map(|s| {
            s.accounts
                .values()
                .map(|a| OAuthAccountPublicView {
                    id: a.id.clone(),
                    email: a.email.clone(),
                    alias: a.alias.clone(),
                    paused: a.paused,
                    priority: a.priority,
                    auto_switch_threshold_override: a.auto_switch_threshold_override,
                    cooldown_until: a.cooldown_until_ms,
                    needs_reauth: a.needs_reauth,
                    active: s.active_account_id.as_deref() == Some(a.id.as_str()),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(json_response(
        StatusCode::OK,
        &json!({
            "activeAccountId": active_id,
            "accounts": accounts,
        }),
    ))
}

fn handle_oauth_account_delete(
    query: Option<&str>,
    state: &mut OAuthRoutesState,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    let provider = oauth_credential_slot(&query_param(query, "provider").unwrap_or_default());
    let id = query_param(query, "id").unwrap_or_default();
    if !is_public_oauth_provider(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown oauth provider" }),
        ));
    }
    if id.is_empty() {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "missing id" }),
        ));
    }
    let exists = state
        .sets
        .get(&provider)
        .is_some_and(|s| s.accounts.contains_key(&id));
    if !exists {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    }
    if let Err(err) = state.wal.tombstone_account(&state.wal_path, &id, now_ms) {
        return Some(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": crate::secret::redact_text(&err) }),
        ));
    }
    if let Some(set) = state.sets.get_mut(&provider) {
        set.accounts.remove(&id);
        if set.active_account_id.as_deref() == Some(id.as_str()) {
            set.active_account_id = set
                .accounts
                .values()
                .find(|a| !a.paused)
                .map(|a| a.id.clone());
        }
        if set.accounts.is_empty() {
            state.sets.remove(&provider);
            state.login_machine.clear_provider(&provider);
        }
    }
    Some(json_response(StatusCode::OK, &json!({ "ok": true })))
}

fn handle_oauth_active(body: &[u8], state: &mut OAuthRoutesState) -> Option<Response<RespBody>> {
    let Ok(obj) = parse_json_object(body) else {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid JSON body" }),
        ));
    };
    let provider =
        oauth_credential_slot(obj.get("provider").and_then(|v| v.as_str()).unwrap_or(""));
    let account_id = obj.get("accountId").and_then(|v| v.as_str()).unwrap_or("");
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
    let Some(set) = state.sets.get_mut(&provider) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    let Some(acc) = set.accounts.get(account_id) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "account not found" }),
        ));
    };
    if acc.paused {
        return Some(json_response(
            StatusCode::CONFLICT,
            &json!({ "error": "account is paused" }),
        ));
    }
    set.active_account_id = Some(account_id.to_owned());
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "provider": provider, "activeAccountId": account_id }),
    ))
}

fn handle_oauth_affinity_reset(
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
    if !is_anthropic_oauth(&provider) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "session-affinity reset is only supported for Anthropic OAuth instances" }),
        ));
    }
    let set = state.sets.entry(provider.clone()).or_default();
    set.affinity_epoch += 1;
    Some(json_response(
        StatusCode::OK,
        &json!({ "ok": true, "provider": provider, "affinityResetConfirmed": true }),
    ))
}
