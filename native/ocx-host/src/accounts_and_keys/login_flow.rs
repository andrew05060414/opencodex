use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

pub use crate::accounts_and_keys::account_wal::{
    AccountTombstoneWal, RefreshCommitError, StoredAccountCredential,
};
use crate::accounts_and_keys::atomic_io::{
    base64url_encode, has_control_chars, parse_query_params, random_bytes, random_hex,
    random_uuid_v4, sha256_bytes,
};
use crate::secret::{SecretString, constant_time_eq_bytes, redact_text};

pub const MAX_LOGIN_FLOWS_PER_PROVIDER: usize = 64;
pub const CODE_LOGIN_TTL_MS: i64 = 600_000;
pub const DEVICE_FLOW_TTL_MS: i64 = 900_000;
pub const DEVICE_POLL_MIN_MS: i64 = 1_000;
pub const DEVICE_POLL_MAX_MS: i64 = 900_000;
pub const DEVICE_POLL_DEFAULT_MS: i64 = 5_000;
pub const MAX_PASTE_INPUT_BYTES: usize = 4096;
pub const MAX_LABEL_CHARS: usize = 80;

#[derive(Debug, Clone)]
pub struct PkcePair {
    pub verifier: SecretString,
    pub challenge: String,
    pub method: &'static str,
}

pub fn generate_pkce() -> Result<PkcePair, String> {
    let raw = random_bytes(96)?;
    let verifier = base64url_encode(&raw);
    let challenge = base64url_encode(&sha256_bytes(verifier.as_bytes()));
    Ok(PkcePair {
        verifier: SecretString::new(verifier),
        challenge,
        method: "S256",
    })
}

pub fn generate_oauth_state() -> Result<String, String> {
    random_hex(16)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoginMode {
    Callback,
    Device,
    Code,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginCodeError {
    StateMismatch,
    InvalidOrExpiredCode,
    NoPendingLogin,
    ProviderUnreachable,
    MalformedInput,
    CodeModeUnsupported,
    OauthAuthenticationFailed,
}

impl LoginCodeError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StateMismatch => "state_mismatch",
            Self::InvalidOrExpiredCode => "invalid_or_expired_code",
            Self::NoPendingLogin => "no_pending_login",
            Self::ProviderUnreachable => "provider_unreachable",
            Self::MalformedInput => "malformed_input",
            Self::CodeModeUnsupported => "code_mode_unsupported",
            Self::OauthAuthenticationFailed => "oauth_authentication_failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LoginHint {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoginFlowPhase {
    Idle,
    Pending,
    Complete,
    Error,
}

#[derive(Debug, Clone)]
pub struct LoginFlowRecord {
    pub flow_id: String,
    pub owner_token: String,
    pub provider: String,
    pub mode: LoginMode,
    pub state: String,
    pub pkce: Option<PkcePair>,
    pub device_auth_id: Option<SecretString>,
    pub poll_interval_ms: i64,
    pub started_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub hint: Option<LoginHint>,
    pub done: bool,
    pub publishing: bool,
    pub account_id: Option<String>,
    pub reauth_account_id: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<LoginCodeError>,
    pub submitted_code: Option<SecretString>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LoginStatusPublic {
    pub status: LoginFlowPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<LoginMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<LoginHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<LoginCodeError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCallbackInput {
    pub code: String,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCollisionError {
    ReauthAccountMismatch { expected: String, actual: String },
    DuplicateNativeMainAccount { account_id: String },
    DuplicatePoolAccount { account_id: String },
}

/// Parse pasted callback URL, query string, or `code#state` without mixing query & fragment.
pub fn parse_callback_input(raw: &str) -> Result<ParsedCallbackInput, LoginCodeError> {
    if raw.len() > MAX_PASTE_INPUT_BYTES {
        return Err(LoginCodeError::MalformedInput);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_control_chars(trimmed) {
        return Err(LoginCodeError::MalformedInput);
    }

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let after_scheme = trimmed.split_once("://").map(|(_, r)| r).unwrap_or("");
        let (before_frag, frag) = match after_scheme.split_once('#') {
            Some((b, f)) => (b, Some(f)),
            None => (after_scheme, None),
        };
        let query = before_frag.split_once('?').map(|(_, q)| q);
        if let Some(q) = query
            && let Some(parsed) = extract_code_from_query(q)
        {
            return Ok(parsed);
        }
        if let Some(f) = frag
            && let Some(parsed) = extract_code_from_query(f)
        {
            return Ok(parsed);
        }
        return Err(LoginCodeError::MalformedInput);
    }

    if trimmed.contains("code=") {
        let cleaned = trimmed.trim_start_matches(['?', '#']);
        return extract_code_from_query(cleaned).ok_or(LoginCodeError::MalformedInput);
    }

    let (code_part, state_part) = match trimmed.split_once('#') {
        Some((c, s)) => (
            c.trim(),
            Some(s.trim().to_owned()).filter(|x| !x.is_empty()),
        ),
        None => (trimmed, None),
    };
    if code_part.is_empty() || code_part.chars().any(char::is_whitespace) {
        return Err(LoginCodeError::MalformedInput);
    }
    Ok(ParsedCallbackInput {
        code: code_part.to_owned(),
        state: state_part,
    })
}

fn extract_code_from_query(query: &str) -> Option<ParsedCallbackInput> {
    let params = parse_query_params(Some(query));
    let (_, code) = params.iter().find(|(k, _)| k == "code")?;
    if code.trim().is_empty() {
        return None;
    }
    let state = params
        .iter()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.clone())
        .filter(|s| !s.is_empty());
    Some(ParsedCallbackInput {
        code: code.clone(),
        state,
    })
}

/// D18: blank label is allowed and clears the stored alias to `None`.
pub fn normalize_optional_label(raw: &str) -> Result<Option<String>, String> {
    if has_control_chars(raw) {
        return Err("alias must be at most 80 printable characters".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_LABEL_CHARS {
        return Err("alias must be at most 80 printable characters".to_owned());
    }
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

pub fn check_account_collision(
    reauth_expected_id: Option<&str>,
    incoming_account_id: &str,
    native_main_account_id: Option<&str>,
    existing_pool_ids: &HashSet<String>,
) -> Result<(), AccountCollisionError> {
    if let Some(expected) = reauth_expected_id {
        if expected != incoming_account_id {
            return Err(AccountCollisionError::ReauthAccountMismatch {
                expected: expected.to_owned(),
                actual: incoming_account_id.to_owned(),
            });
        }
        return Ok(());
    }
    if native_main_account_id == Some(incoming_account_id) {
        return Err(AccountCollisionError::DuplicateNativeMainAccount {
            account_id: incoming_account_id.to_owned(),
        });
    }
    if existing_pool_ids.contains(incoming_account_id) {
        return Err(AccountCollisionError::DuplicatePoolAccount {
            account_id: incoming_account_id.to_owned(),
        });
    }
    Ok(())
}

#[derive(Default)]
pub struct LoginFlowMachine {
    flows: HashMap<String, LoginFlowRecord>,
    provider_order: HashMap<String, Vec<String>>,
}

impl LoginFlowMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reap_expired(&mut self, provider: &str, now_ms: i64) {
        let Some(ids) = self.provider_order.get(provider) else {
            return;
        };
        for id in ids {
            if let Some(row) = self.flows.get_mut(id)
                && !row.done
                && row.expires_at_ms.is_some_and(|exp| now_ms > exp)
            {
                row.done = true;
                row.hint = None;
                row.error = Some("Login expired".to_owned());
                row.error_code = Some(LoginCodeError::NoPendingLogin);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_flow(
        &mut self,
        provider: &str,
        mode: LoginMode,
        hint: LoginHint,
        reauth_account_id: Option<String>,
        device_auth_id: Option<SecretString>,
        poll_interval_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<(String, String, LoginFlowRecord), String> {
        self.reap_expired(provider, now_ms);

        let ids = self.provider_order.entry(provider.to_owned()).or_default();
        if ids.len() >= MAX_LOGIN_FLOWS_PER_PROVIDER
            && let Some(pos) = ids
                .iter()
                .position(|id| self.flows.get(id).is_some_and(|r| r.done))
        {
            let dropped = ids.remove(pos);
            self.flows.remove(&dropped);
        }
        if ids.len() >= MAX_LOGIN_FLOWS_PER_PROVIDER {
            return Err(format!("Too many logins in progress for {provider}"));
        }

        let in_flight: Vec<&LoginFlowRecord> = ids
            .iter()
            .filter_map(|id| self.flows.get(id))
            .filter(|r| !r.done)
            .collect();
        let overlap_allowed =
            mode == LoginMode::Code && in_flight.iter().all(|r| r.mode == LoginMode::Code);
        if !in_flight.is_empty() && !overlap_allowed {
            return Err(format!("A login for {provider} is already in progress"));
        }

        let flow_id = random_uuid_v4();
        let owner_token = random_uuid_v4();
        let state = generate_oauth_state()?;
        let pkce = match mode {
            LoginMode::Callback | LoginMode::Code => Some(generate_pkce()?),
            LoginMode::Device => None,
        };
        let expires_at_ms = match mode {
            LoginMode::Code => Some(now_ms.saturating_add(CODE_LOGIN_TTL_MS)),
            LoginMode::Device => Some(now_ms.saturating_add(DEVICE_FLOW_TTL_MS)),
            LoginMode::Callback => Some(now_ms.saturating_add(300_000)),
        };
        let clamped_poll = poll_interval_ms
            .unwrap_or(DEVICE_POLL_DEFAULT_MS)
            .clamp(DEVICE_POLL_MIN_MS, DEVICE_POLL_MAX_MS);

        let rec = LoginFlowRecord {
            flow_id: flow_id.clone(),
            owner_token: owner_token.clone(),
            provider: provider.to_owned(),
            mode,
            state,
            pkce,
            device_auth_id,
            poll_interval_ms: clamped_poll,
            started_at_ms: now_ms,
            expires_at_ms,
            hint: Some(hint),
            done: false,
            publishing: false,
            account_id: None,
            reauth_account_id,
            error: None,
            error_code: None,
            submitted_code: None,
        };
        ids.push(flow_id.clone());
        self.flows.insert(flow_id.clone(), rec.clone());
        Ok((flow_id, owner_token, rec))
    }

    pub fn replace_hint(&mut self, flow_id: &str, owner_token: &str, next: LoginHint) -> bool {
        let Some(row) = self.flows.get_mut(flow_id) else {
            return false;
        };
        if row.done || row.owner_token != owner_token {
            return false;
        }
        row.hint = Some(next);
        true
    }

    pub fn mark_publishing(&mut self, flow_id: &str, owner_token: &str) -> bool {
        let Some(row) = self.flows.get_mut(flow_id) else {
            return false;
        };
        if row.done || row.owner_token != owner_token {
            return false;
        }
        row.publishing = true;
        true
    }

    pub fn submit_paste_code(
        &mut self,
        provider: &str,
        flow_id: Option<&str>,
        raw_input: &str,
        now_ms: i64,
    ) -> Result<(String, ParsedCallbackInput), LoginCodeError> {
        self.reap_expired(provider, now_ms);
        let parsed = parse_callback_input(raw_input)?;

        let target_id = match flow_id {
            Some(id) => id.to_owned(),
            None => {
                if let Some(ref supplied_state) = parsed.state
                    && let Some(matched) = self.provider_order.get(provider).and_then(|ids| {
                        ids.iter().rev().find(|id| {
                            self.flows.get(*id).is_some_and(|r| {
                                !r.done
                                    && r.mode != LoginMode::Device
                                    && constant_time_eq_bytes(
                                        supplied_state.as_bytes(),
                                        r.state.as_bytes(),
                                    )
                            })
                        })
                    })
                {
                    matched.clone()
                } else {
                    self.latest_pending_flow_id(provider)
                        .ok_or(LoginCodeError::NoPendingLogin)?
                }
            }
        };

        let Some(row) = self.flows.get_mut(&target_id) else {
            return Err(LoginCodeError::NoPendingLogin);
        };
        if row.provider != provider || row.done {
            return Err(LoginCodeError::NoPendingLogin);
        }
        if row.mode == LoginMode::Device {
            return Err(LoginCodeError::CodeModeUnsupported);
        }
        if row.submitted_code.is_some() {
            return Err(LoginCodeError::InvalidOrExpiredCode);
        }
        if let Some(ref supplied_state) = parsed.state
            && !constant_time_eq_bytes(supplied_state.as_bytes(), row.state.as_bytes())
        {
            return Err(LoginCodeError::StateMismatch);
        }
        row.submitted_code = Some(SecretString::new(parsed.code.clone()));
        Ok((target_id, parsed))
    }

    pub fn settle_complete(
        &mut self,
        flow_id: &str,
        owner_token: &str,
        account_id: String,
    ) -> bool {
        let Some(row) = self.flows.get_mut(flow_id) else {
            return false;
        };
        if row.done || row.owner_token != owner_token {
            return false;
        }
        row.done = true;
        row.publishing = false;
        row.hint = None;
        row.account_id = Some(account_id);
        row.error = None;
        row.error_code = None;
        true
    }

    pub fn settle_error(
        &mut self,
        flow_id: &str,
        owner_token: &str,
        error: &str,
        error_code: LoginCodeError,
    ) -> bool {
        let Some(row) = self.flows.get_mut(flow_id) else {
            return false;
        };
        if row.done || row.owner_token != owner_token {
            return false;
        }
        row.done = true;
        row.publishing = false;
        row.hint = None;
        row.error = Some(redact_text(error));
        row.error_code = Some(error_code);
        true
    }

    pub fn cancel_flow(&mut self, provider: &str, flow_id: Option<&str>) -> Result<bool, String> {
        let target = match flow_id {
            Some(id) => Some(id.to_owned()),
            None => self.latest_pending_flow_id(provider),
        };
        let Some(id) = target else {
            return Ok(false);
        };
        let Some(row) = self.flows.get_mut(&id) else {
            return Ok(false);
        };
        if row.provider != provider {
            return Ok(false);
        }
        if row.publishing {
            return Err(
                "login is already committing credentials and cannot be cancelled".to_owned(),
            );
        }
        if row.done {
            return Ok(false);
        }
        row.done = true;
        row.hint = None;
        row.error = Some("Login cancelled".to_owned());
        row.error_code = Some(LoginCodeError::NoPendingLogin);
        row.owner_token = random_uuid_v4();
        Ok(true)
    }

    pub fn clear_provider(&mut self, provider: &str) {
        if let Some(ids) = self.provider_order.remove(provider) {
            for id in ids {
                self.flows.remove(&id);
            }
        }
    }

    pub fn get_status(
        &mut self,
        provider: &str,
        flow_id: Option<&str>,
        now_ms: i64,
    ) -> LoginStatusPublic {
        self.reap_expired(provider, now_ms);
        let row = match flow_id {
            Some(id) => self.flows.get(id).filter(|r| r.provider == provider),
            None => self
                .provider_order
                .get(provider)
                .and_then(|ids| ids.last())
                .and_then(|id| self.flows.get(id)),
        };
        let Some(r) = row else {
            return LoginStatusPublic {
                status: LoginFlowPhase::Idle,
                flow_id: None,
                mode: None,
                hint: None,
                expires_at: None,
                account_id: None,
                error: None,
                error_code: None,
            };
        };
        let status = if !r.done {
            LoginFlowPhase::Pending
        } else if r.error.is_some() {
            LoginFlowPhase::Error
        } else {
            LoginFlowPhase::Complete
        };
        LoginStatusPublic {
            status,
            flow_id: Some(r.flow_id.clone()),
            mode: Some(r.mode),
            hint: if r.done { None } else { r.hint.clone() },
            expires_at: r.expires_at_ms,
            account_id: r.account_id.clone(),
            error: r.error.clone(),
            error_code: r.error_code,
        }
    }

    fn latest_pending_flow_id(&self, provider: &str) -> Option<String> {
        self.provider_order
            .get(provider)?
            .iter()
            .rev()
            .find(|id| self.flows.get(*id).is_some_and(|r| !r.done))
            .cloned()
    }
}
