//! Pool policy invariants: priority tiers, per-request failover/account caps,
//! provider exclusion gates (`anthropic2`, dedicated pools), and D8 SIWC guard.

use std::collections::BTreeSet;

pub const POOL_KEY_CODEX: &str = "codex";
pub const POOL_KEY_ANTHROPIC: &str = "anthropic";
pub const POOL_KEY_ANTHROPIC2: &str = "anthropic2";

pub const GENERIC_OAUTH_MAX_FAILOVERS_PER_REQUEST: usize = 3;
pub const GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST: usize = 6;

pub const DEFAULT_ACCOUNT_PRIORITY: i32 = 0;
pub const MIN_ACCOUNT_PRIORITY: i32 = -100;
pub const MAX_ACCOUNT_PRIORITY: i32 = 100;

pub const DEFAULT_STICKY_LIMIT: u32 = 1;
pub const MIN_STICKY_LIMIT: u32 = 1;
pub const MAX_STICKY_LIMIT: u32 = 100;

pub const CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED: &str = "codex_app_server_siwc_rotation_blocked";
pub const CODEX_APP_SERVER_PROFILE_REQUIRED: &str = "codex_app_server_profile_required";

const SIWC_ROTATION_MESSAGE: &str = "Automatic account rotation and pool failover are disabled for Codex (App Server) Sign in with ChatGPT (SIWC) profiles to protect app-level registration. Select a single profile manually instead.";
const SIWC_POOL_FALLBACK_MESSAGE: &str = "Codex (App Server) is a separate provider and cannot automatically fall back to the OpenAI (Codex OAuth) account pool.";
const SIWC_PROFILE_REQUIRED_MESSAGE: &str = "Codex (App Server) requires an explicitly selected named profile isolated from default ~/.codex.";

pub fn generic_pool_key(provider_name: &str, family: Option<&str>) -> String {
    match family.filter(|f| !f.is_empty()) {
        Some(f) => format!("generic:{provider_name}:{f}"),
        None => format!("generic:{provider_name}"),
    }
}

pub fn is_anthropic_oauth_instance_id(provider_name: &str) -> bool {
    provider_name == POOL_KEY_ANTHROPIC || provider_name == POOL_KEY_ANTHROPIC2
}

/// Generic OAuth failover strictly excludes dedicated pools (`openai`, `anthropic`, `anthropic2`)
/// and SIWC (`codex-app-server`), matching `isGenericFailoverProvider`.
pub fn is_generic_failover_provider(
    provider_name: &str,
    auth_mode: Option<&str>,
    is_builtin_anthropic_instance: bool,
) -> bool {
    if auth_mode != Some("oauth") {
        return false;
    }
    if is_builtin_anthropic_instance || is_anthropic_oauth_instance_id(provider_name) {
        return false;
    }
    !matches!(provider_name, "openai" | "codex-app-server")
}

pub fn parse_account_priority(raw: i64) -> Option<i32> {
    if (i64::from(MIN_ACCOUNT_PRIORITY)..=i64::from(MAX_ACCOUNT_PRIORITY)).contains(&raw) {
        i32::try_from(raw).ok()
    } else {
        None
    }
}

pub fn normalize_account_priority(raw: Option<i64>) -> i32 {
    raw.and_then(parse_account_priority)
        .unwrap_or(DEFAULT_ACCOUNT_PRIORITY)
}

pub fn parse_sticky_limit(raw: i64) -> Option<u32> {
    if (i64::from(MIN_STICKY_LIMIT)..=i64::from(MAX_STICKY_LIMIT)).contains(&raw) {
        u32::try_from(raw).ok()
    } else {
        None
    }
}

pub fn normalize_sticky_limit(raw: Option<i64>) -> u32 {
    raw.and_then(parse_sticky_limit)
        .unwrap_or(DEFAULT_STICKY_LIMIT)
}

/// Narrow an already-eligible account slice to the highest priority tier with headroom,
/// preserving caller storage order. Returns the input unchanged when all priorities match
/// or when every tier is exhausted.
pub fn select_priority_tier<F, H>(
    ids: &[String],
    priority_of: F,
    has_headroom: H,
    pinned_id: Option<&str>,
) -> Vec<String>
where
    F: Fn(&str) -> i32,
    H: Fn(&str) -> bool,
{
    if ids.len() <= 1 {
        return ids.to_vec();
    }
    let priorities: Vec<i32> = ids.iter().map(|id| priority_of(id)).collect();
    let first = priorities[0];
    if priorities.iter().all(|p| *p == first) {
        return ids.to_vec();
    }

    let ceiling = pinned_id.and_then(|pin| {
        let idx = ids.iter().position(|id| id == pin)?;
        has_headroom(pin).then_some(priorities[idx])
    });

    let distinct: BTreeSet<i32> = priorities.iter().copied().collect();
    for tier in distinct.into_iter().rev() {
        if ceiling.is_some_and(|cap| tier > cap) {
            continue;
        }
        let members: Vec<String> = ids
            .iter()
            .zip(priorities.iter())
            .filter(|&(_, p)| *p == tier)
            .map(|(id, _)| id.clone())
            .collect();
        if members.iter().any(|id| has_headroom(id)) {
            return members;
        }
    }
    ids.to_vec()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverBudgetError {
    FailoverLimitReached,
    AccountCapReached,
    AlreadyAttempted,
}

/// Enforces per-request failover hops (default 3) and total distinct accounts (default 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolFailoverBudget {
    max_failovers: usize,
    max_accounts: usize,
    failovers_used: usize,
    attempted: Vec<String>,
}

impl Default for PoolFailoverBudget {
    fn default() -> Self {
        Self::new(
            GENERIC_OAUTH_MAX_FAILOVERS_PER_REQUEST,
            GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST,
        )
    }
}

impl PoolFailoverBudget {
    pub fn new(max_failovers: usize, max_accounts: usize) -> Self {
        Self {
            max_failovers,
            max_accounts: max_accounts.max(1),
            failovers_used: 0,
            attempted: Vec::new(),
        }
    }

    pub fn max_failovers(&self) -> usize {
        self.max_failovers
    }

    pub fn max_accounts(&self) -> usize {
        self.max_accounts
    }

    pub fn failovers_used(&self) -> usize {
        self.failovers_used
    }

    pub fn attempted(&self) -> &[String] {
        &self.attempted
    }

    pub fn has_attempted(&self, account_id: &str) -> bool {
        self.attempted.iter().any(|id| id == account_id)
    }

    pub fn remaining_account_slots(&self) -> usize {
        self.max_accounts.saturating_sub(self.attempted.len())
    }

    pub fn remaining_failovers(&self) -> usize {
        self.max_failovers.saturating_sub(self.failovers_used)
    }

    pub fn can_attempt(&self, account_id: &str, is_failover: bool) -> bool {
        if self.has_attempted(account_id) {
            return false;
        }
        if self.attempted.len() >= self.max_accounts {
            return false;
        }
        if is_failover && self.failovers_used >= self.max_failovers {
            return false;
        }
        true
    }

    pub fn record_attempt(
        &mut self,
        account_id: impl Into<String>,
        is_failover: bool,
    ) -> Result<(), FailoverBudgetError> {
        let account_id = account_id.into();
        if self.has_attempted(&account_id) {
            return Err(FailoverBudgetError::AlreadyAttempted);
        }
        if is_failover && self.failovers_used >= self.max_failovers {
            return Err(FailoverBudgetError::FailoverLimitReached);
        }
        if self.attempted.len() >= self.max_accounts {
            return Err(FailoverBudgetError::AccountCapReached);
        }
        if is_failover {
            self.failovers_used += 1;
        }
        self.attempted.push(account_id);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiwcAuthKind {
    ApiKey,
    ChatGptSiwc,
    Unknown,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiwcSelectionMode {
    Manual,
    AutoRotate,
    PoolFailover,
    RoundRobin,
    LeastUsed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiwcSelectionTrigger {
    UserSelected,
    QuotaExhausted,
    RateLimit,
    ErrorFailover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcPolicyInput {
    pub auth_kind: SiwcAuthKind,
    pub selection_mode: SiwcSelectionMode,
    pub profile_name: Option<String>,
    pub candidate_profiles: Vec<String>,
    pub triggered_by: Option<SiwcSelectionTrigger>,
    pub allow_openai_codex_pool_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcPolicyRefusal {
    pub status: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub message: &'static str,
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiwcPolicyVerdict {
    Allowed { profile_name: String },
    Refused(SiwcPolicyRefusal),
}

pub fn valid_siwc_profile_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && name != "default"
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn refuse_siwc(code: &'static str, message: &'static str) -> SiwcPolicyVerdict {
    SiwcPolicyVerdict::Refused(SiwcPolicyRefusal {
        status: 403,
        error_type: "permission_error",
        code,
        message,
        retryable: false,
    })
}

/// D8 SIWC no-rotation guard (fail-closed for non-`ApiKey` profiles).
pub fn evaluate_siwc_rotation_policy(input: &SiwcPolicyInput) -> SiwcPolicyVerdict {
    if input.allow_openai_codex_pool_fallback {
        return refuse_siwc(
            CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
            SIWC_POOL_FALLBACK_MESSAGE,
        );
    }
    let protected = input.auth_kind != SiwcAuthKind::ApiKey;
    if protected {
        if input.selection_mode != SiwcSelectionMode::Manual {
            return refuse_siwc(
                CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
                SIWC_ROTATION_MESSAGE,
            );
        }
        if input
            .triggered_by
            .is_some_and(|trigger| trigger != SiwcSelectionTrigger::UserSelected)
        {
            return refuse_siwc(
                CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
                SIWC_ROTATION_MESSAGE,
            );
        }
        if input.candidate_profiles.len() > 1 {
            return refuse_siwc(
                CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
                SIWC_ROTATION_MESSAGE,
            );
        }
    }
    match input.profile_name.as_deref() {
        Some(name) if valid_siwc_profile_name(name) => SiwcPolicyVerdict::Allowed {
            profile_name: name.to_owned(),
        },
        _ => refuse_siwc(
            CODEX_APP_SERVER_PROFILE_REQUIRED,
            SIWC_PROFILE_REQUIRED_MESSAGE,
        ),
    }
}
