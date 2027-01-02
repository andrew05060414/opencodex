//! Codex / ChatGPT account pool scoring, native `__main__` usability/pinning rules,
//! and storage-order selection.
//!
//! Mirrors `src/codex/routing/selection.ts`, `src/codex/routing/cooldown-math.ts`,
//! and `src/codex/account-usability.ts`. Health, cooldown, and single-slot RAII probe
//! lease types live in [`super::codex_health`] and are re-exported here.

use std::collections::BTreeSet;

pub use super::codex_health::{
    CODEX_DEFAULT_QUOTA_COOLDOWN_MS, CODEX_FAILURE_WINDOW_MS, CODEX_MAX_QUOTA_AVOID_MS,
    CODEX_MAX_QUOTA_COOLDOWN_MS, CODEX_MAX_RESET_DERIVED_COOLDOWN_MS,
    CODEX_QUOTA_PROBE_INTERVAL_MS, CODEX_TRANSIENT_SOFT_AVOID_ESCALATION_MS, CodexAccountHealth,
    CodexCooldownSource, CodexForbiddenDenial, CodexOutcomeClass, CodexPoolHealthStore,
    CodexProbeLeaseGuard, CodexQuotaCooldown, CodexQuotaScope, CodexUpstreamOutcome,
    DEFAULT_CODEX_FAILOVER_THRESHOLD, classify_codex_upstream_outcome,
    compute_codex_quota_cooldown,
};
use super::policy::select_priority_tier;

pub const MAIN_CODEX_ACCOUNT_ID: &str = "__main__";
pub const CODEX_EXHAUSTED_USAGE_PERCENT: f64 = 100.0;
pub const CODEX_UNKNOWN_USAGE_SCORE: f64 = 101.0;
pub const TERMINAL_SHORT_WINDOW_FRESHNESS_MS: u64 = 5 * 60_000;
pub const CODEX_CREDITS_FRESHNESS_MS: u64 = 5 * 60_000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodexSpendableCredits {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<f64>,
    pub overage_limit_reached: bool,
    pub allowed: Option<bool>,
    pub observed_at_ms: u64,
}

impl CodexSpendableCredits {
    pub fn is_spendable(&self, now_ms: u64) -> bool {
        if now_ms < self.observed_at_ms
            || now_ms.saturating_sub(self.observed_at_ms) > CODEX_CREDITS_FRESHNESS_MS
        {
            return false;
        }
        if self.allowed == Some(false) || self.overage_limit_reached || !self.has_credits {
            return false;
        }
        self.unlimited || self.balance.is_some_and(|b| b.is_finite() && b > 0.0)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodexQuotaSnapshot {
    pub weekly_percent: Option<f64>,
    pub monthly_percent: Option<f64>,
    pub short_percent: Option<f64>,
    pub short_reset_at_ms: Option<u64>,
    pub short_observed_at_ms: Option<u64>,
    pub credits: Option<CodexSpendableCredits>,
    pub is_thirty_day_only_plan: bool,
}

fn has_elapsed_short_window(short_reset_at_ms: Option<u64>, now_ms: u64) -> bool {
    short_reset_at_ms.is_some_and(|reset| reset <= now_ms)
}

fn is_terminal_short_window(quota: &CodexQuotaSnapshot, now_ms: u64) -> bool {
    let Some(short) = quota.short_percent.filter(|v| v.is_finite()) else {
        return false;
    };
    if short < CODEX_EXHAUSTED_USAGE_PERCENT {
        return false;
    }
    if let Some(reset_at) = quota.short_reset_at_ms {
        return reset_at > now_ms;
    }
    quota.short_observed_at_ms.is_some_and(|obs| {
        now_ms >= obs && now_ms.saturating_sub(obs) <= TERMINAL_SHORT_WINDOW_FRESHNESS_MS
    })
}

/// Exact parity with `computeCodexUsageScore` in `src/codex/routing/cooldown-math.ts`.
pub fn compute_codex_usage_score(
    quota: Option<&CodexQuotaSnapshot>,
    now_ms: u64,
    allow_credits: bool,
) -> f64 {
    let Some(quota) = quota else {
        return CODEX_UNKNOWN_USAGE_SCORE;
    };
    let spendable = allow_credits
        && quota
            .credits
            .as_ref()
            .is_some_and(|c| c.is_spendable(now_ms));
    let mut known_long = Vec::with_capacity(2);
    if !quota.is_thirty_day_only_plan
        && let Some(w) = quota.weekly_percent.filter(|v| v.is_finite())
    {
        known_long.push(w);
    }
    if let Some(m) = quota.monthly_percent.filter(|v| v.is_finite()) {
        known_long.push(m);
    }
    if known_long.is_empty() {
        return if is_terminal_short_window(quota, now_ms) {
            if spendable {
                CODEX_EXHAUSTED_USAGE_PERCENT - 1.0
            } else {
                CODEX_EXHAUSTED_USAGE_PERCENT
            }
        } else {
            CODEX_UNKNOWN_USAGE_SCORE
        };
    }
    let mut max_val = known_long.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if let Some(short) = quota.short_percent.filter(|v| v.is_finite())
        && !has_elapsed_short_window(quota.short_reset_at_ms, now_ms)
    {
        max_val = max_val.max(short);
    }
    if spendable {
        max_val.min(CODEX_EXHAUSTED_USAGE_PERCENT - 1.0)
    } else {
        max_val
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexUnusableReason {
    AlreadyAttempted,
    ModelNotEntitled,
    PoolOnly,
    MainHardLocked,
    MainTrafficBlocked,
    LegacyPoolSentinel,
    NeedsReauth,
    MainCredentialUnavailable,
    Paused,
    PlanExcluded,
    DuplicateMain,
    MissingCredential,
}

#[derive(Debug, Clone, Default)]
pub struct CodexAccountCandidate {
    pub id: String,
    pub plan: Option<String>,
    pub paused: bool,
    pub needs_reauth: bool,
    pub has_credential: bool,
    pub duplicate_main: bool,
    pub priority: i32,
    pub allow_credits: bool,
    pub quota: Option<CodexQuotaSnapshot>,
}

#[derive(Debug, Clone)]
pub struct CodexPoolPolicy {
    pub pool_only: bool,
    pub main_hard_locked: bool,
    pub main_traffic_blocked: bool,
    pub has_legacy_main_sentinel: bool,
    pub explicit_account_selector: bool,
    pub native_main_selection_only: bool,
    pub request_owned_main_credential: bool,
    pub pinned_account_id: Option<String>,
    pub excluded_plans: BTreeSet<String>,
    pub auto_switch_threshold: u8,
}

impl Default for CodexPoolPolicy {
    fn default() -> Self {
        Self {
            pool_only: false,
            main_hard_locked: false,
            main_traffic_blocked: false,
            has_legacy_main_sentinel: false,
            explicit_account_selector: false,
            native_main_selection_only: false,
            request_owned_main_credential: false,
            pinned_account_id: None,
            excluded_plans: BTreeSet::new(),
            auto_switch_threshold: 80,
        }
    }
}

pub fn codex_account_unusable_reason(
    candidate: &CodexAccountCandidate,
    policy: &CodexPoolPolicy,
    attempted: &BTreeSet<String>,
) -> Option<CodexUnusableReason> {
    if attempted.contains(&candidate.id) {
        return Some(CodexUnusableReason::AlreadyAttempted);
    }
    if candidate.paused {
        return Some(CodexUnusableReason::Paused);
    }
    if candidate.id == MAIN_CODEX_ACCOUNT_ID {
        if policy.pool_only && !policy.explicit_account_selector {
            return Some(CodexUnusableReason::PoolOnly);
        }
        if policy.main_hard_locked {
            return Some(CodexUnusableReason::MainHardLocked);
        }
        if !policy.native_main_selection_only && policy.main_traffic_blocked {
            return Some(CodexUnusableReason::MainTrafficBlocked);
        }
        if policy.has_legacy_main_sentinel {
            return Some(CodexUnusableReason::LegacyPoolSentinel);
        }
        if policy.native_main_selection_only {
            return None;
        }
        if candidate.needs_reauth {
            return Some(CodexUnusableReason::NeedsReauth);
        }
        if !candidate.has_credential {
            return Some(CodexUnusableReason::MainCredentialUnavailable);
        }
        return None;
    }
    if candidate
        .plan
        .as_deref()
        .is_some_and(|p| policy.excluded_plans.contains(&p.to_ascii_lowercase()))
    {
        return Some(CodexUnusableReason::PlanExcluded);
    }
    if candidate.needs_reauth {
        return Some(CodexUnusableReason::NeedsReauth);
    }
    if !candidate.has_credential {
        return Some(CodexUnusableReason::MissingCredential);
    }
    if candidate.duplicate_main {
        return Some(CodexUnusableReason::DuplicateMain);
    }
    None
}

/// Request-owned `__main__` credentials serve only this request and never mutate shared active state.
pub fn shares_active_codex_selection(account_id: &str, policy: &CodexPoolPolicy) -> bool {
    !(account_id == MAIN_CODEX_ACCOUNT_ID && policy.request_owned_main_credential)
}

pub fn has_codex_headroom(candidate: &CodexAccountCandidate, threshold: u8, now_ms: u64) -> bool {
    if threshold == 0 {
        return true;
    }
    let score =
        compute_codex_usage_score(candidate.quota.as_ref(), now_ms, candidate.allow_credits);
    score >= CODEX_UNKNOWN_USAGE_SCORE || score < f64::from(threshold)
}

/// Select the best Codex account respecting usability, cooldown/avoid windows,
/// native `__main__` pinning ceiling rule, priority tiers, and lowest usage score
/// (storage order breaks ties).
pub fn select_codex_account(
    candidates: &[CodexAccountCandidate],
    health: &CodexPoolHealthStore,
    policy: &CodexPoolPolicy,
    scope: CodexQuotaScope,
    attempted: &BTreeSet<String>,
    now_ms: u64,
) -> Option<String> {
    let eligible: Vec<&CodexAccountCandidate> = candidates
        .iter()
        .filter(|c| codex_account_unusable_reason(c, policy, attempted).is_none())
        .filter(|c| {
            let acct_h = health.get(&c.id, CodexQuotaScope::Account);
            let scope_h = (scope != CodexQuotaScope::Account)
                .then(|| health.get(&c.id, scope))
                .flatten();
            let blocked = |h: Option<&CodexAccountHealth>| {
                h.is_some_and(|x| {
                    x.is_hard_cooled(now_ms)
                        || x.is_quota_avoided(now_ms)
                        || x.is_soft_avoided(now_ms)
                })
            };
            !blocked(acct_h.as_ref()) && !blocked(scope_h.as_ref())
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }

    if let Some(pin) = policy.pinned_account_id.as_deref()
        && let Some(pinned) = eligible.iter().find(|c| c.id == pin)
        && has_codex_headroom(pinned, policy.auto_switch_threshold, now_ms)
    {
        return Some(pinned.id.clone());
    }

    let ids: Vec<String> = eligible.iter().map(|c| c.id.clone()).collect();
    let tiered_ids = select_priority_tier(
        &ids,
        |id| {
            eligible
                .iter()
                .find(|c| c.id == id)
                .map_or(0, |c| c.priority)
        },
        |id| {
            eligible
                .iter()
                .find(|c| c.id == id)
                .is_some_and(|c| has_codex_headroom(c, policy.auto_switch_threshold, now_ms))
        },
        policy.pinned_account_id.as_deref(),
    );

    let mut best: Option<&CodexAccountCandidate> = None;
    let mut best_score = f64::INFINITY;
    for id in &tiered_ids {
        let Some(cand) = eligible.iter().find(|c| c.id == *id).copied() else {
            continue;
        };
        let score = compute_codex_usage_score(cand.quota.as_ref(), now_ms, cand.allow_credits);
        if best.is_none() || score < best_score {
            best = Some(cand);
            best_score = score;
        }
    }
    best.map(|c| c.id.clone())
}
