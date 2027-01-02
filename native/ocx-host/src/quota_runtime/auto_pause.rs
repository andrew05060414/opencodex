//! Account auto-pause refusal classification and pause/unpause state machine.
//! Mirrors `src/oauth/account-auto-pause.ts` and `src/oauth/account-auto-pause-policy.ts`.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::secret::redact_text;

use super::host_pin::parse_strict_https_url;

const MAX_TRACKED_STREAKS: usize = 2048;
const MAX_EVIDENCE_MESSAGE_LEN: usize = 300;
const MAX_APPEAL_URL_LENGTH: usize = 512;
const MAX_APPEAL_TEXT_LENGTH: usize = 80;
const CCA_TOS_BAN_PREFIX: &str =
    "This service has been disabled in this account for violation of Terms of Service.";
const CCA_TOS_BAN_CONTACT: &str = concat!(
    " If you believe this is an error, contact gemini-code-assist-user-feedback",
    "@",
    "google.com."
);
const CCA_TOS_BAN_APPEAL: &str = " Please submit an appeal to continue using this product.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountPauseReason {
    OauthOrganizationDisabled,
    SubscriptionExpired,
    SubscriptionInactive,
    PlanDowngraded,
    AccountPermissionDenied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPauseEvidence {
    pub status_code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appeal_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appeal_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentRefusalEvidence {
    pub reason: AccountPauseReason,
    pub evidence: AccountPauseEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPauseDetails {
    pub reason: AccountPauseReason,
    pub paused_at: u64,
    pub evidence: AccountPauseEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountAutoPausePolicy {
    pub threshold: u32,
    pub conclusive_only: bool,
}

impl Default for AccountAutoPausePolicy {
    fn default() -> Self {
        Self {
            threshold: 3,
            conclusive_only: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountPauseTransition {
    NoChange,
    Paused(AccountPauseDetails),
    Unpaused,
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sanitize_evidence_message(raw: &str) -> Option<String> {
    let first = redact_text(raw);
    let collapsed = collapse_whitespace(&first);
    let second = redact_text(&collapsed);
    if second.is_empty() {
        return None;
    }
    let truncated: String = second.chars().take(MAX_EVIDENCE_MESSAGE_LEN).collect();
    Some(truncated)
}

fn strip_terminal_punct(s: &str) -> &str {
    s.strip_suffix('.')
        .or_else(|| s.strip_suffix('!'))
        .unwrap_or(s)
}

/// Exact Cloud Code Assist Terms-of-Service ban classifier (`isConclusiveAccountBan` in TS).
pub fn is_conclusive_account_ban(status: u16, payload: &Value) -> bool {
    if status != 403 {
        return false;
    }
    let Some(err) = payload.get("error").and_then(Value::as_object) else {
        return false;
    };
    if let Some(raw_type) = err.get("type") {
        let Some(t) = raw_type.as_str() else {
            return false;
        };
        if !matches!(
            t,
            "permission_error" | "authentication_error" | "invalid_request_error"
        ) {
            return false;
        }
    }
    let code_ok = err.get("code").and_then(Value::as_u64) == Some(403);
    let status_ok = err.get("status").and_then(Value::as_str) == Some("PERMISSION_DENIED");
    let Some(message) = err.get("message").and_then(Value::as_str) else {
        return false;
    };
    if !code_ok || !status_ok {
        return false;
    }
    let normalized = collapse_whitespace(message);
    normalized == CCA_TOS_BAN_PREFIX
        || normalized == format!("{CCA_TOS_BAN_PREFIX}{CCA_TOS_BAN_CONTACT}")
        || normalized == format!("{CCA_TOS_BAN_PREFIX}{CCA_TOS_BAN_APPEAL}")
}

/// Whole-account refusal classifier matching `classifyPermanentAccountRefusal` in TS.
pub fn classify_permanent_account_refusal(
    status: u16,
    payload: &Value,
    conclusive_only: bool,
) -> Option<PermanentRefusalEvidence> {
    if status != 401 && status != 403 {
        return None;
    }
    let err = payload.get("error")?.as_object()?;
    let conclusive_ban = is_conclusive_account_ban(status, payload);
    if conclusive_only {
        if !conclusive_ban {
            return None;
        }
        return Some(build_evidence(
            AccountPauseReason::AccountPermissionDenied,
            status,
            err,
            true,
        ));
    }

    let google_status = err.get("status").and_then(Value::as_str);
    let is_google = matches!(google_status, Some("PERMISSION_DENIED" | "UNAUTHENTICATED"));
    let err_type = err
        .get("type")
        .and_then(Value::as_str)
        .or(match google_status {
            Some("PERMISSION_DENIED") => Some("permission_error"),
            Some("UNAUTHENTICATED") => Some("authentication_error"),
            _ => None,
        })?;
    if !matches!(
        err_type,
        "permission_error" | "authentication_error" | "invalid_request_error"
    ) {
        return None;
    }
    if let Some(code_val) = err.get("code")
        && !code_val.is_null()
    {
        let google_num_ok = is_google && code_val.as_u64() == Some(u64::from(status));
        let str_ok = code_val.as_str().is_some_and(|c| {
            matches!(
                c,
                "permission_error"
                    | "permission_denied"
                    | "subscription_inactive"
                    | "subscription_expired"
                    | "subscription_required"
                    | "plan_downgraded"
            )
        });
        if !google_num_ok && !str_ok {
            return None;
        }
    }

    let message = err.get("message")?.as_str()?.trim();
    let lower = strip_terminal_punct(message).to_ascii_lowercase();

    let reason = if matches!(
        lower.as_str(),
        "oauth authentication is not allowed for this organization"
            | "oauth authentication is currently not allowed for this organization"
            | "oauth authentication is not allowed for this organisation"
            | "oauth authentication is currently not allowed for this organisation"
    ) {
        AccountPauseReason::OauthOrganizationDisabled
    } else if matches!(
        lower.as_str(),
        "subscription has expired"
            | "subscription is expired"
            | "your subscription has expired"
            | "your subscription is expired"
            | "the subscription has expired"
            | "the subscription is expired"
            | "your claude subscription has expired"
            | "your claude subscription is expired"
            | "your chatgpt subscription has expired"
            | "your chatgpt subscription is expired"
            | "the claude subscription has expired"
            | "the chatgpt subscription has expired"
    ) {
        AccountPauseReason::SubscriptionExpired
    } else if matches!(
        lower.as_str(),
        "subscription is inactive"
            | "your subscription is inactive"
            | "the subscription is inactive"
            | "your claude subscription is inactive"
            | "your chatgpt subscription is inactive"
            | "your account does not have an active subscription"
    ) {
        AccountPauseReason::SubscriptionInactive
    } else if matches!(
        lower.as_str(),
        "your account has been downgraded to the free plan and has no remaining credits"
            | "your account was downgraded to the free plan and has no remaining credits"
            | "your plan has been downgraded to the free plan and has no remaining credits"
            | "your plan was downgraded to the free plan with no credits"
            | "your account has been downgraded to free with no remaining credits"
            | "your account has been downgraded to the free plan without credits"
    ) {
        AccountPauseReason::PlanDowngraded
    } else if conclusive_ban
        || (err_type == "permission_error"
            && matches!(
                lower.as_str(),
                "your account does not have access to claude code"
                    | "your account is disabled"
                    | "your account is suspended"
                    | "your account is not permitted to use the api"
                    | "your account is not permitted to use this api"
                    | "your account is not permitted to use api"
            ))
    {
        AccountPauseReason::AccountPermissionDenied
    } else {
        return None;
    };

    Some(build_evidence(reason, status, err, conclusive_ban))
}

fn build_evidence(
    reason: AccountPauseReason,
    status: u16,
    err: &serde_json::Map<String, Value>,
    extract_appeal: bool,
) -> PermanentRefusalEvidence {
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .and_then(sanitize_evidence_message);
    let (appeal_url, appeal_text) = if extract_appeal {
        extract_cloud_code_appeal(err.get("details"))
    } else {
        (None, None)
    };
    PermanentRefusalEvidence {
        reason,
        evidence: AccountPauseEvidence {
            status_code: status,
            message,
            appeal_url,
            appeal_text,
        },
    }
}

fn normalize_cloud_code_appeal_url(raw: &str) -> Option<String> {
    if raw.len() > MAX_APPEAL_URL_LENGTH
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    // Reject explicit `:443` and fragments, mirroring `APPEAL_AUTHORITY` in TS.
    let rest = raw.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains(':') || authority.contains('@') {
        return None;
    }
    let without_hash = raw.split('#').next().unwrap_or(raw);
    let mut parsed = parse_strict_https_url(without_hash, true).ok()?;
    match parsed.host.as_str() {
        "forms.gle" => {}
        "docs.google.com" => {
            if !parsed.path.starts_with("/forms/") {
                return None;
            }
        }
        "support.google.com" => {
            parsed.query = None;
        }
        _ => return None,
    }
    let canonical = parsed.canonical_url();
    (canonical.len() <= MAX_APPEAL_URL_LENGTH).then_some(canonical)
}

fn normalize_cloud_code_appeal_text(raw: &str) -> Option<String> {
    if raw.chars().count() > MAX_APPEAL_TEXT_LENGTH {
        return None;
    }
    if raw
        .chars()
        .any(|c| matches!(c, '<' | '>' | '\u{2028}' | '\u{2029}') || c.is_control())
    {
        return None;
    }
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn extract_cloud_code_appeal(details: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(items) = details.and_then(Value::as_array) else {
        return (None, None);
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("@type").and_then(Value::as_str)
            != Some("type.googleapis.com/google.rpc.ErrorInfo")
            || obj.get("reason").and_then(Value::as_str) != Some("TOS_VIOLATION")
            || obj.get("domain").and_then(Value::as_str) != Some("cloudcode-pa.googleapis.com")
        {
            continue;
        }
        let Some(meta) = obj.get("metadata").and_then(Value::as_object) else {
            continue;
        };
        let Some(raw_url) = meta.get("appeal_url").and_then(Value::as_str) else {
            continue;
        };
        let Some(appeal_url) = normalize_cloud_code_appeal_url(raw_url) else {
            continue;
        };
        let text = meta
            .get("appeal_url_link_text")
            .and_then(Value::as_str)
            .and_then(normalize_cloud_code_appeal_text);
        return (Some(appeal_url), text);
    }
    (None, None)
}

#[derive(Debug, Clone)]
struct StreakState {
    incarnation: String,
    consecutive_refusals: u32,
    paused: Option<AccountPauseDetails>,
}

/// Process-local streak and pause/unpause state machine matching `AccountRefusalStreaks`.
#[derive(Debug, Default)]
pub struct AccountAutoPauseTracker {
    entries: Mutex<HashMap<String, StreakState>>,
}

impl AccountAutoPauseTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_paused(&self, account_key: &str) -> bool {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(account_key)
            .is_some_and(|entry| entry.paused.is_some())
    }

    pub fn pause_details(&self, account_key: &str) -> Option<AccountPauseDetails> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(account_key)
            .and_then(|entry| entry.paused.clone())
    }

    /// Observe an upstream response for an account. Returns `Paused` when threshold is met,
    /// `Unpaused` if a healthy response/new incarnation clears a previously paused state, or `NoChange`.
    pub fn observe_response(
        &self,
        account_key: &str,
        incarnation: &str,
        policy: AccountAutoPausePolicy,
        status: u16,
        body: Option<&Value>,
        now_ms: u64,
    ) -> AccountPauseTransition {
        let threshold = policy.threshold.max(1);
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(account_key) && guard.len() >= MAX_TRACKED_STREAKS {
            return AccountPauseTransition::NoChange;
        }
        let state = guard
            .entry(account_key.to_owned())
            .or_insert_with(|| StreakState {
                incarnation: incarnation.to_owned(),
                consecutive_refusals: 0,
                paused: None,
            });

        let mut cleared_by_incarnation = false;
        if state.incarnation != incarnation {
            cleared_by_incarnation = state.paused.take().is_some();
            state.incarnation = incarnation.to_owned();
            state.consecutive_refusals = 0;
            if (200..300).contains(&status) {
                return if cleared_by_incarnation {
                    AccountPauseTransition::Unpaused
                } else {
                    AccountPauseTransition::NoChange
                };
            }
        }

        if (200..300).contains(&status) {
            state.consecutive_refusals = 0;
            return if state.paused.take().is_some() || cleared_by_incarnation {
                AccountPauseTransition::Unpaused
            } else {
                AccountPauseTransition::NoChange
            };
        }

        if state.paused.is_some() {
            return AccountPauseTransition::NoChange;
        }

        let Some(refusal) = body
            .and_then(|v| classify_permanent_account_refusal(status, v, policy.conclusive_only))
        else {
            return if cleared_by_incarnation {
                AccountPauseTransition::Unpaused
            } else {
                AccountPauseTransition::NoChange
            };
        };

        state.consecutive_refusals = state.consecutive_refusals.saturating_add(1).min(threshold);
        if state.consecutive_refusals < threshold {
            return if cleared_by_incarnation {
                AccountPauseTransition::Unpaused
            } else {
                AccountPauseTransition::NoChange
            };
        }

        let details = AccountPauseDetails {
            reason: refusal.reason,
            paused_at: now_ms,
            evidence: refusal.evidence,
        };
        state.paused = Some(details.clone());
        AccountPauseTransition::Paused(details)
    }

    /// Explicitly unpause an account (e.g., manual resume or quota reset recovery) and reset streak.
    pub fn unpause(&self, account_key: &str, new_incarnation: &str) -> AccountPauseTransition {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.get_mut(account_key) else {
            return AccountPauseTransition::NoChange;
        };
        state.incarnation = new_incarnation.to_owned();
        state.consecutive_refusals = 0;
        if state.paused.take().is_some() {
            AccountPauseTransition::Unpaused
        } else {
            AccountPauseTransition::NoChange
        }
    }
}
