//! Storage-order-preserving unified pool selector.
//!
//! Mirrors `src/providers/account-pool/selector.ts` and `src/oauth/generic-account-failover.ts`.
//! Account IDs are never sorted alphabetically; caller storage order decides rotation and
//! tie-breaks, and read-only queries (`has_remaining`, `peek_round_robin`) never advance
//! the round-robin cursor.

use std::collections::HashSet;

pub use super::kernel::PoolKernel;
use super::policy::{
    DEFAULT_ACCOUNT_PRIORITY, GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST,
    GENERIC_OAUTH_MAX_FAILOVERS_PER_REQUEST, select_priority_tier,
};

pub const DEFAULT_FILL_FIRST_AUTO_SWITCH_THRESHOLD: u8 = 80;
pub const DEFAULT_QUOTA_COOLDOWN_MS: u64 = 5 * 60_000;
pub const MAX_QUOTA_COOLDOWN_MS: u64 = 8 * 24 * 60 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoolStrategy {
    #[default]
    StickyCache,
    FillFirst,
    RoundRobin,
    LeastUsed,
    ResetFirst,
    Pinned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountBlockReason {
    NeedsLogin,
    NotEligible,
    Paused,
    NeedsReauth,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolAccount {
    pub id: String,
    pub blocked: Option<AccountBlockReason>,
    /// Share remaining in `[0.0, 1.0]` for the tightest window; `None` when unknown.
    pub remaining_fraction: Option<f64>,
    /// Next quota refill timestamp in epoch ms.
    pub reset_at_ms: Option<u64>,
    /// Cooldown expiry timestamp in epoch ms.
    pub cooldown_until_ms: Option<u64>,
    /// Circuit breaker availability preflight.
    pub circuit_available: bool,
    pub circuit_retry_at_ms: Option<u64>,
    pub priority: i32,
    /// Optional fill-first auto-switch threshold (`0` disables threshold switching).
    pub auto_switch_threshold: Option<u8>,
}

impl PoolAccount {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            blocked: None,
            remaining_fraction: None,
            reset_at_ms: None,
            cooldown_until_ms: None,
            circuit_available: true,
            circuit_retry_at_ms: None,
            priority: DEFAULT_ACCOUNT_PRIORITY,
            auto_switch_threshold: None,
        }
    }

    pub fn is_cooling(&self, now_ms: u64) -> bool {
        self.cooldown_until_ms.is_some_and(|until| until > now_ms)
    }

    pub fn is_empty(&self, now_ms: u64) -> bool {
        let Some(frac) = self.remaining_fraction else {
            return false;
        };
        if !frac.is_finite() {
            return false;
        }
        let reset_elapsed = self.reset_at_ms.is_some_and(|reset| reset <= now_ms);
        frac <= 0.0 && !reset_elapsed
    }

    pub fn is_available(&self, now_ms: u64) -> bool {
        self.blocked.is_none()
            && self.circuit_available
            && !self.is_cooling(now_ms)
            && !self.is_empty(now_ms)
    }

    pub fn effective_remaining_fraction(&self, now_ms: u64) -> Option<f64> {
        if self.reset_at_ms.is_some_and(|reset| reset <= now_ms) {
            return None;
        }
        self.remaining_fraction.filter(|v| v.is_finite())
    }

    pub fn has_headroom(&self, now_ms: u64, default_threshold: u8) -> bool {
        if self.is_empty(now_ms) {
            return false;
        }
        let threshold = self.auto_switch_threshold.unwrap_or(default_threshold);
        if threshold == 0 {
            return true;
        }
        let Some(frac) = self.effective_remaining_fraction(now_ms) else {
            return true;
        };
        let used_percent = (1.0 - frac.clamp(0.0, 1.0)) * 100.0;
        used_percent < f64::from(threshold)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolSelectionRequest {
    pub strategy: PoolStrategy,
    /// Stored accounts in caller storage order (never sorted by ID).
    pub accounts: Vec<PoolAccount>,
    pub now_ms: u64,
    pub current_account_id: Option<String>,
    pub conversation_account_id: Option<String>,
    pub pinned_account_id: Option<String>,
    pub tried_account_ids: Vec<String>,
    pub sticky_limit: u32,
    pub max_failovers: usize,
    pub max_accounts: usize,
    pub default_auto_switch_threshold: u8,
}

impl PoolSelectionRequest {
    pub fn new(strategy: PoolStrategy, accounts: Vec<PoolAccount>, now_ms: u64) -> Self {
        Self {
            strategy,
            accounts,
            now_ms,
            current_account_id: None,
            conversation_account_id: None,
            pinned_account_id: None,
            tried_account_ids: Vec::new(),
            sticky_limit: 1,
            max_failovers: GENERIC_OAUTH_MAX_FAILOVERS_PER_REQUEST,
            max_accounts: GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST,
            default_auto_switch_threshold: DEFAULT_FILL_FIRST_AUTO_SWITCH_THRESHOLD,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionReason {
    Sticky,
    FillFirst,
    NextInOrder,
    Conversation,
    RoundRobin,
    LeastUsed,
    ResetFirst,
    Pinned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExhaustedReason {
    Exhausted,
    NeedsLogin,
    NotEligible,
    FailoverLimit,
    AccountCap,
    ProviderExcluded,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolSelectionOutcome {
    Selected {
        account_id: String,
        reason: SelectionReason,
    },
    Exhausted {
        reason: ExhaustedReason,
        retry_at_ms: Option<u64>,
    },
}

pub(crate) fn select_with_kernel(
    kernel: &mut PoolKernel,
    pool_key: &str,
    request: &PoolSelectionRequest,
) -> PoolSelectionOutcome {
    let tried: HashSet<&str> = request
        .tried_account_ids
        .iter()
        .map(String::as_str)
        .collect();

    if request.strategy == PoolStrategy::Pinned {
        return select_pinned(request, &tried);
    }
    if request.accounts.len() == 1 {
        let only = &request.accounts[0];
        return if !tried.contains(only.id.as_str()) && only.circuit_available {
            PoolSelectionOutcome::Selected {
                account_id: only.id.clone(),
                reason: SelectionReason::Sticky,
            }
        } else {
            build_refusal(&request.accounts, request.now_ms)
        };
    }
    if tried.len() >= request.max_accounts {
        return PoolSelectionOutcome::Exhausted {
            reason: ExhaustedReason::AccountCap,
            retry_at_ms: earliest_retry_at(&request.accounts, request.now_ms),
        };
    }
    if tried.len() > request.max_failovers {
        return PoolSelectionOutcome::Exhausted {
            reason: ExhaustedReason::FailoverLimit,
            retry_at_ms: earliest_retry_at(&request.accounts, request.now_ms),
        };
    }

    let eligible: Vec<&PoolAccount> = request
        .accounts
        .iter()
        .filter(|a| !tried.contains(a.id.as_str()) && a.is_available(request.now_ms))
        .collect();
    if eligible.is_empty() {
        return build_refusal(&request.accounts, request.now_ms);
    }

    let eligible_ids: Vec<String> = eligible.iter().map(|a| a.id.clone()).collect();
    let tiered_ids = select_priority_tier(
        &eligible_ids,
        |id| {
            eligible
                .iter()
                .find(|a| a.id == id)
                .map_or(DEFAULT_ACCOUNT_PRIORITY, |a| a.priority)
        },
        |id| {
            eligible.iter().find(|a| a.id == id).is_some_and(|a| {
                a.has_headroom(request.now_ms, request.default_auto_switch_threshold)
            })
        },
        request.pinned_account_id.as_deref(),
    );
    let candidates: Vec<&PoolAccount> = tiered_ids
        .iter()
        .filter_map(|id| eligible.iter().find(|a| a.id == *id).copied())
        .collect();

    if !matches!(
        request.strategy,
        PoolStrategy::StickyCache | PoolStrategy::FillFirst
    ) && let Some(conv_id) = request.conversation_account_id.as_deref()
        && candidates.iter().any(|a| a.id == conv_id)
    {
        return PoolSelectionOutcome::Selected {
            account_id: conv_id.to_owned(),
            reason: SelectionReason::Conversation,
        };
    }

    match request.strategy {
        PoolStrategy::StickyCache => select_sticky_cache(request, &candidates),
        PoolStrategy::FillFirst => select_fill_first(request, &candidates),
        PoolStrategy::RoundRobin => {
            let ids: Vec<String> = candidates.iter().map(|a| a.id.clone()).collect();
            match kernel.pick_round_robin(pool_key, &ids, request.sticky_limit, None) {
                Some(account_id) => PoolSelectionOutcome::Selected {
                    account_id,
                    reason: SelectionReason::RoundRobin,
                },
                None => build_refusal(&request.accounts, request.now_ms),
            }
        }
        PoolStrategy::LeastUsed => select_least_used(&candidates, request),
        PoolStrategy::ResetFirst => select_reset_first(&candidates, request),
        PoolStrategy::Pinned => unreachable!("handled above"),
    }
}

fn select_pinned(request: &PoolSelectionRequest, tried: &HashSet<&str>) -> PoolSelectionOutcome {
    let target_id = request
        .pinned_account_id
        .as_deref()
        .or(request.current_account_id.as_deref());
    let Some(target) = target_id.and_then(|id| request.accounts.iter().find(|a| a.id == id)) else {
        return PoolSelectionOutcome::Exhausted {
            reason: ExhaustedReason::None,
            retry_at_ms: None,
        };
    };
    if !tried.contains(target.id.as_str()) && target.circuit_available {
        PoolSelectionOutcome::Selected {
            account_id: target.id.clone(),
            reason: SelectionReason::Pinned,
        }
    } else {
        build_refusal(std::slice::from_ref(target), request.now_ms)
    }
}

fn next_from_storage<'a>(
    accounts: &'a [PoolAccount],
    candidates: &[&'a PoolAccount],
    start_idx: usize,
) -> Option<&'a PoolAccount> {
    let len = accounts.len();
    if len == 0 {
        return None;
    }
    for step in 0..len {
        let acct = &accounts[(start_idx + step) % len];
        if candidates.iter().any(|c| c.id == acct.id) {
            return Some(acct);
        }
    }
    None
}

fn select_sticky_cache(
    request: &PoolSelectionRequest,
    candidates: &[&PoolAccount],
) -> PoolSelectionOutcome {
    let start = request
        .current_account_id
        .as_deref()
        .and_then(|id| request.accounts.iter().position(|a| a.id == id))
        .unwrap_or(0);
    match next_from_storage(&request.accounts, candidates, start) {
        Some(chosen) => {
            let reason = if request.current_account_id.as_deref() == Some(chosen.id.as_str()) {
                SelectionReason::Sticky
            } else {
                SelectionReason::NextInOrder
            };
            PoolSelectionOutcome::Selected {
                account_id: chosen.id.clone(),
                reason,
            }
        }
        None => build_refusal(&request.accounts, request.now_ms),
    }
}

fn select_fill_first(
    request: &PoolSelectionRequest,
    candidates: &[&PoolAccount],
) -> PoolSelectionOutcome {
    let threshold = request.default_auto_switch_threshold;
    if let Some(current_id) = request.current_account_id.as_deref()
        && let Some(current) = candidates.iter().find(|a| a.id == current_id)
        && current.has_headroom(request.now_ms, threshold)
    {
        return PoolSelectionOutcome::Selected {
            account_id: current.id.clone(),
            reason: SelectionReason::FillFirst,
        };
    }
    let start = request
        .current_account_id
        .as_deref()
        .and_then(|id| request.accounts.iter().position(|a| a.id == id))
        .map_or(0, |idx| (idx + 1) % request.accounts.len().max(1));

    let under_threshold: Vec<&PoolAccount> = candidates
        .iter()
        .copied()
        .filter(|a| a.has_headroom(request.now_ms, threshold))
        .collect();
    let pool = if under_threshold.is_empty() {
        candidates
    } else {
        &under_threshold
    };
    match next_from_storage(&request.accounts, pool, start) {
        Some(chosen) => PoolSelectionOutcome::Selected {
            account_id: chosen.id.clone(),
            reason: SelectionReason::FillFirst,
        },
        None => build_refusal(&request.accounts, request.now_ms),
    }
}

fn select_least_used(
    candidates: &[&PoolAccount],
    request: &PoolSelectionRequest,
) -> PoolSelectionOutcome {
    let mut best: Option<&PoolAccount> = None;
    let mut best_score = -2.0_f64;
    for acct in candidates {
        let score = acct
            .effective_remaining_fraction(request.now_ms)
            .unwrap_or(-1.0);
        if best.is_none() || score > best_score {
            best = Some(acct);
            best_score = score;
        }
    }
    match best {
        Some(acct) => PoolSelectionOutcome::Selected {
            account_id: acct.id.clone(),
            reason: SelectionReason::LeastUsed,
        },
        None => build_refusal(&request.accounts, request.now_ms),
    }
}

fn select_reset_first(
    candidates: &[&PoolAccount],
    request: &PoolSelectionRequest,
) -> PoolSelectionOutcome {
    let mut best: Option<&PoolAccount> = None;
    let mut best_reset = u64::MAX;
    let mut best_frac = -2.0_f64;
    for acct in candidates {
        let reset = acct
            .reset_at_ms
            .filter(|&ts| ts > request.now_ms)
            .unwrap_or(u64::MAX);
        let frac = acct
            .effective_remaining_fraction(request.now_ms)
            .unwrap_or(-1.0);
        let is_better = match best {
            None => true,
            Some(_) => reset < best_reset || (reset == best_reset && frac > best_frac),
        };
        if is_better {
            best = Some(acct);
            best_reset = reset;
            best_frac = frac;
        }
    }
    match best {
        Some(acct) => PoolSelectionOutcome::Selected {
            account_id: acct.id.clone(),
            reason: SelectionReason::ResetFirst,
        },
        None => build_refusal(&request.accounts, request.now_ms),
    }
}

fn earliest_retry_at(accounts: &[PoolAccount], now_ms: u64) -> Option<u64> {
    accounts
        .iter()
        .filter(|a| a.blocked.is_none())
        .filter_map(|a| {
            let mut wait: Option<u64> = None;
            if a.is_cooling(now_ms) {
                wait = wait.max(a.cooldown_until_ms);
            }
            if !a.circuit_available {
                wait = wait.max(a.circuit_retry_at_ms);
            }
            if a.is_empty(now_ms) {
                match a.reset_at_ms {
                    Some(ts) if ts > now_ms => wait = wait.max(Some(ts)),
                    _ => return None,
                }
            }
            wait.filter(|&ts| ts > now_ms)
        })
        .min()
}

fn build_refusal(accounts: &[PoolAccount], now_ms: u64) -> PoolSelectionOutcome {
    let unblocked: Vec<&PoolAccount> = accounts.iter().filter(|a| a.blocked.is_none()).collect();
    if unblocked.is_empty() {
        let reason = if accounts.iter().any(|a| {
            matches!(
                a.blocked,
                Some(AccountBlockReason::NeedsLogin | AccountBlockReason::NeedsReauth)
            )
        }) {
            ExhaustedReason::NeedsLogin
        } else if !accounts.is_empty() {
            ExhaustedReason::NotEligible
        } else {
            ExhaustedReason::None
        };
        return PoolSelectionOutcome::Exhausted {
            reason,
            retry_at_ms: None,
        };
    }
    PoolSelectionOutcome::Exhausted {
        reason: ExhaustedReason::Exhausted,
        retry_at_ms: earliest_retry_at(accounts, now_ms),
    }
}

pub fn quota_cooldown_until(now_ms: u64, reset_at_ms: Option<u64>) -> u64 {
    match reset_at_ms {
        Some(reset) if reset > now_ms && reset.saturating_sub(now_ms) <= MAX_QUOTA_COOLDOWN_MS => {
            reset
        }
        _ => now_ms.saturating_add(DEFAULT_QUOTA_COOLDOWN_MS),
    }
}
