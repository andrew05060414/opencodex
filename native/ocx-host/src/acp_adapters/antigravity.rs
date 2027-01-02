//! P15-22: Antigravity (`antigravity-acp`) adapter pool, failover, cooldown, and env hygiene.

use std::collections::BTreeMap;

pub use super::account_selector::{
    AccountBlockReason, AccountPoolStrategy, DEFAULT_QUOTA_COOLDOWN_MS,
    MAX_POOL_ACCOUNTS_PER_REQUEST, MAX_QUOTA_COOLDOWN_MS, PoolAccount, PoolDecision,
    PoolRefusalReason, PoolRequest, SIGN_IN_VERDICT_TTL_MS, quota_cooldown_until,
    select_pool_account,
};
use super::env_scrub::{EgressMode, EnvScrubConfig, build_scrubbed_env};
use super::session_pool::{MAX_RETIRED_SESSIONS, RetiredSessions};

pub const AGY_PROVIDER_ID: &str = "antigravity-acp";
pub const AGY_QUOTA_EXHAUSTED_CODE: &str = "agy_quota_exhausted";
pub const AGY_LOGIN_REQUIRED_CODE: &str = "agy_login_required";
pub const AGY_ACP_PROTOCOL_CODE: &str = "agy_acp_protocol";
pub const AGY_ACP_UNAVAILABLE_CODE: &str = "agy_acp_unavailable";
pub const AGY_PARKED_TOOL_TIMEOUT_MS: u64 = 150_000;
pub const AGY_END_TURN_RETENTION_MS: u64 = 900_000;

pub const AGY_DENIED_ENV_KEYS: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "ANTIGRAVITY_HARNESS_PATH",
    "BROWSER",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgyQuotaFamily {
    Gemini,
    ThirdParty,
}

impl AgyQuotaFamily {
    pub fn for_model(model: &str) -> Self {
        if model.trim().to_ascii_lowercase().contains("gemini") {
            Self::Gemini
        } else {
            Self::ThirdParty
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgyAccountRecord {
    pub id: String,
    pub authority: Option<String>,
    pub remaining_fraction: Option<f64>,
    pub quota_updated_at_ms: Option<u64>,
    pub reset_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct CooldownEntry {
    since_ms: u64,
    until_ms: u64,
}

#[derive(Debug, Default)]
pub struct AgyAccountPool {
    selection_revision: String,
    current_by_family: BTreeMap<AgyQuotaFamily, String>,
    previous_by_family: BTreeMap<AgyQuotaFamily, String>,
    cooldowns: BTreeMap<(String, AgyQuotaFamily), CooldownEntry>,
    signed_out: BTreeMap<String, u64>,
    retired_sessions: RetiredSessions,
}

impl AgyAccountPool {
    pub fn new(selection_revision: impl Into<String>) -> Self {
        Self {
            selection_revision: selection_revision.into(),
            retired_sessions: RetiredSessions::new(MAX_RETIRED_SESSIONS),
            ..Self::default()
        }
    }

    pub fn update_selection_revision(
        &mut self,
        new_revision: &str,
        selected_authority: Option<&str>,
    ) {
        if self.selection_revision == new_revision {
            return;
        }
        self.selection_revision = new_revision.to_owned();
        if let Some(auth) = selected_authority {
            self.signed_out.remove(auth);
            self.cooldowns
                .remove(&(auth.to_owned(), AgyQuotaFamily::Gemini));
            self.cooldowns
                .remove(&(auth.to_owned(), AgyQuotaFamily::ThirdParty));
        }
        self.current_by_family.clear();
        self.previous_by_family.clear();
    }

    fn effective_cooldown(
        &mut self,
        authority: &str,
        family: AgyQuotaFamily,
        record: &AgyAccountRecord,
        now_ms: u64,
    ) -> Option<u64> {
        let key = (authority.to_owned(), family);
        let entry = *self.cooldowns.get(&key)?;
        let refilled = record.quota_updated_at_ms.unwrap_or(0) > entry.since_ms
            && record.remaining_fraction.unwrap_or(0.0) > 0.0;
        let until = if refilled {
            entry
                .until_ms
                .min(entry.since_ms.saturating_add(DEFAULT_QUOTA_COOLDOWN_MS))
        } else {
            entry.until_ms
        };
        if until <= now_ms {
            self.cooldowns.remove(&key);
            None
        } else {
            Some(until)
        }
    }

    fn is_signed_out(&mut self, authority: &str, record: &AgyAccountRecord, now_ms: u64) -> bool {
        let Some(&since) = self.signed_out.get(authority) else {
            return false;
        };
        let refreshed_ok = record.quota_updated_at_ms.unwrap_or(0) > since;
        if now_ms.saturating_sub(since) < SIGN_IN_VERDICT_TTL_MS && !refreshed_ok {
            true
        } else {
            self.signed_out.remove(authority);
            false
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors TS chooseAgyAccount request parameters explicitly"
    )]
    pub fn choose(
        &mut self,
        strategy: AccountPoolStrategy,
        selected: &str,
        model: &str,
        records: &[AgyAccountRecord],
        tried: &[String],
        conversation: Option<&str>,
        now_ms: u64,
    ) -> PoolDecision {
        let family = AgyQuotaFamily::for_model(model);
        let choosing = records.len() > 1 && strategy != AccountPoolStrategy::Pinned;
        let accounts: Vec<PoolAccount> = records
            .iter()
            .map(|rec| {
                if !choosing {
                    return PoolAccount::ready(rec.id.clone());
                }
                let Some(auth) = rec.authority.as_deref() else {
                    return PoolAccount {
                        id: rec.id.clone(),
                        blocked: Some(AccountBlockReason::NeedsLogin),
                        remaining_fraction: None,
                        reset_at_ms: None,
                        cooldown_until_ms: None,
                    };
                };
                if self.is_signed_out(auth, rec, now_ms) {
                    return PoolAccount {
                        id: rec.id.clone(),
                        blocked: Some(AccountBlockReason::NeedsLogin),
                        remaining_fraction: None,
                        reset_at_ms: None,
                        cooldown_until_ms: None,
                    };
                }
                let cooldown = self.effective_cooldown(auth, family, rec, now_ms);
                PoolAccount {
                    id: rec.id.clone(),
                    blocked: None,
                    remaining_fraction: rec.remaining_fraction,
                    reset_at_ms: rec.reset_at_ms,
                    cooldown_until_ms: cooldown,
                }
            })
            .collect();

        let current = if strategy == AccountPoolStrategy::StickyCache {
            self.current_by_family
                .get(&family)
                .map(String::as_str)
                .unwrap_or(selected)
        } else {
            selected
        };
        let previous = self.previous_by_family.get(&family).map(String::as_str);
        let decision = select_pool_account(&PoolRequest {
            strategy,
            accounts: &accounts,
            now_ms,
            current: Some(current),
            previous,
            conversation: if choosing && strategy != AccountPoolStrategy::StickyCache {
                conversation
            } else {
                None
            },
            tried,
        });

        if let PoolDecision::Selected { id } = &decision
            && choosing
        {
            match strategy {
                AccountPoolStrategy::StickyCache => {
                    self.current_by_family.insert(family, id.clone());
                }
                AccountPoolStrategy::RoundRobin => {
                    self.previous_by_family.insert(family, id.clone());
                }
                AccountPoolStrategy::LeastUsed | AccountPoolStrategy::Pinned => {}
            }
        }
        decision
    }

    pub fn note_quota_refusal(
        &mut self,
        authority: &str,
        model: &str,
        reset_at_ms: Option<u64>,
        now_ms: u64,
    ) -> u64 {
        let family = AgyQuotaFamily::for_model(model);
        let until = quota_cooldown_until(now_ms, reset_at_ms);
        self.cooldowns.insert(
            (authority.to_owned(), family),
            CooldownEntry {
                since_ms: now_ms,
                until_ms: until,
            },
        );
        until
    }

    pub fn note_signed_out(&mut self, authority: &str, account_id: &str, model: &str, now_ms: u64) {
        self.signed_out.insert(authority.to_owned(), now_ms);
        let family = AgyQuotaFamily::for_model(model);
        if self.current_by_family.get(&family).map(String::as_str) == Some(account_id) {
            self.current_by_family.remove(&family);
        }
    }

    pub fn note_served(&mut self, authority: &str, model: &str) {
        self.signed_out.remove(authority);
        self.cooldowns
            .remove(&(authority.to_owned(), AgyQuotaFamily::for_model(model)));
    }

    pub fn cooldown_until(&self, authority: &str, model: &str, now_ms: u64) -> Option<u64> {
        let entry = self
            .cooldowns
            .get(&(authority.to_owned(), AgyQuotaFamily::for_model(model)))?;
        (entry.until_ms > now_ms).then_some(entry.until_ms)
    }

    pub fn retire_corrupted_session(&mut self, session_id: &str) {
        self.retired_sessions.retire(session_id.to_owned());
    }

    pub fn is_session_retired(&self, session_id: &str) -> bool {
        self.retired_sessions.is_retired(session_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgyAttemptOutcome {
    Served {
        account_id: String,
        output: String,
    },
    QuotaExhausted {
        reset_at_ms: Option<u64>,
        emitted_output: bool,
    },
    LoginRequired {
        emitted_output: bool,
    },
    FatalError {
        code: String,
        message: String,
        emitted_output: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyFailoverResult {
    pub tried_accounts: Vec<String>,
    pub served_by: Option<String>,
    pub output: Option<String>,
    pub final_error_code: Option<String>,
    pub failover_blocked_after_output: bool,
}

/// Runs a turn across eligible Antigravity accounts with pre-output failover on 429 and logged-out.
/// Once any visible output has been emitted, failover is strictly prohibited.
pub fn run_across_agy_accounts<F>(
    pool: &mut AgyAccountPool,
    strategy: AccountPoolStrategy,
    selected: &str,
    model: &str,
    records: &[AgyAccountRecord],
    now_ms: u64,
    mut attempt: F,
) -> AgyFailoverResult
where
    F: FnMut(&str) -> AgyAttemptOutcome,
{
    let mut tried = Vec::new();
    let mut last_error_code: Option<String> = None;

    loop {
        let decision = pool.choose(strategy, selected, model, records, &tried, None, now_ms);
        let account_id = match decision {
            PoolDecision::Selected { id } => id,
            PoolDecision::Refused { reason, .. } => {
                let fallback_code = match reason {
                    PoolRefusalReason::NeedsLogin => AGY_LOGIN_REQUIRED_CODE,
                    PoolRefusalReason::Exhausted => AGY_QUOTA_EXHAUSTED_CODE,
                    PoolRefusalReason::NotEligible | PoolRefusalReason::None => {
                        AGY_ACP_UNAVAILABLE_CODE
                    }
                };
                return AgyFailoverResult {
                    tried_accounts: tried,
                    served_by: None,
                    output: None,
                    final_error_code: Some(
                        last_error_code.unwrap_or_else(|| fallback_code.to_owned()),
                    ),
                    failover_blocked_after_output: false,
                };
            }
        };

        let authority = records
            .iter()
            .find(|r| r.id == account_id)
            .and_then(|r| r.authority.clone());

        match attempt(&account_id) {
            AgyAttemptOutcome::Served { account_id, output } => {
                if let Some(auth) = authority.as_deref() {
                    pool.note_served(auth, model);
                }
                tried.push(account_id.clone());
                return AgyFailoverResult {
                    tried_accounts: tried,
                    served_by: Some(account_id),
                    output: Some(output),
                    final_error_code: None,
                    failover_blocked_after_output: false,
                };
            }
            AgyAttemptOutcome::QuotaExhausted {
                reset_at_ms,
                emitted_output,
            } => {
                if let Some(auth) = authority.as_deref() {
                    pool.note_quota_refusal(auth, model, reset_at_ms, now_ms);
                }
                tried.push(account_id);
                if emitted_output {
                    return AgyFailoverResult {
                        tried_accounts: tried,
                        served_by: None,
                        output: None,
                        final_error_code: Some(AGY_QUOTA_EXHAUSTED_CODE.to_owned()),
                        failover_blocked_after_output: true,
                    };
                }
                last_error_code = Some(AGY_QUOTA_EXHAUSTED_CODE.to_owned());
            }
            AgyAttemptOutcome::LoginRequired { emitted_output } => {
                if let Some(auth) = authority.as_deref() {
                    pool.note_signed_out(auth, &account_id, model, now_ms);
                }
                tried.push(account_id);
                if emitted_output {
                    return AgyFailoverResult {
                        tried_accounts: tried,
                        served_by: None,
                        output: None,
                        final_error_code: Some(AGY_LOGIN_REQUIRED_CODE.to_owned()),
                        failover_blocked_after_output: true,
                    };
                }
                if last_error_code.as_deref() != Some(AGY_QUOTA_EXHAUSTED_CODE) {
                    last_error_code = Some(AGY_LOGIN_REQUIRED_CODE.to_owned());
                }
            }
            AgyAttemptOutcome::FatalError {
                code,
                emitted_output,
                ..
            } => {
                tried.push(account_id);
                return AgyFailoverResult {
                    tried_accounts: tried,
                    served_by: None,
                    output: None,
                    final_error_code: Some(code),
                    failover_blocked_after_output: emitted_output,
                };
            }
        }
    }
}

pub fn build_agy_acp_env(
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    profile_dir: Option<&str>,
    egress: Option<EgressMode>,
) -> BTreeMap<String, String> {
    let mut cfg = EnvScrubConfig::standard(workspace_tmp)
        .deny_keys(AGY_DENIED_ENV_KEYS)
        .pin("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
    cfg.extra_ca_keys.push("AGY_CA_CERT".to_owned());
    cfg.egress = egress;
    if let Some(dir) = profile_dir {
        cfg = cfg
            .pin("GEMINI_HOME", dir)
            .pin("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");
    }
    build_scrubbed_env(host_env, &cfg)
}

pub fn is_corrupted_thinking_signature(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    (lower.contains("thought signature") || lower.contains("thinking signature"))
        && (lower.contains("corrupt") || lower.contains("invalid") || lower.contains("mismatch"))
}
