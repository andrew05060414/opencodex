//! Codex pool health store, escalating soft-avoid windows (`30s`, `2m`, `10m`, `30m`),
//! hard-block/quota-avoid cooldown math (`15m` hard cap / `6h` avoid cap), and single-slot
//! RAII probe lease.
//!
//! Mirrors `src/codex/routing/{cooldown-math,probe-lease,upstream-outcome,health-store}.ts`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::cooldown::parse_retry_after_ms;

pub const CODEX_DEFAULT_QUOTA_COOLDOWN_MS: u64 = 60_000;
pub const CODEX_MAX_RESET_DERIVED_COOLDOWN_MS: u64 = 15 * 60_000;
pub const CODEX_MAX_QUOTA_AVOID_MS: u64 = 6 * 60 * 60_000;
pub const CODEX_MAX_QUOTA_COOLDOWN_MS: u64 = 24 * 60 * 60_000;
pub const CODEX_QUOTA_PROBE_INTERVAL_MS: u64 = 5 * 60_000;
pub const CODEX_FAILURE_WINDOW_MS: u64 = 5 * 60_000;
pub const DEFAULT_CODEX_FAILOVER_THRESHOLD: u32 = 3;

pub const CODEX_TRANSIENT_SOFT_AVOID_ESCALATION_MS: [u64; 4] =
    [30_000, 2 * 60_000, 10 * 60_000, 30 * 60_000];

static NEXT_LEASE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CodexQuotaScope {
    Account,
    Shared,
    Reserve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexCooldownSource {
    RetryAfter,
    ResetDerived,
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexUpstreamOutcome {
    HttpStatus(u16),
    ConnectError,
    Timeout,
    ConnectNeutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexForbiddenDenial {
    Workspace,
    Entitlement,
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexOutcomeClass {
    Success,
    Credential,
    Workspace,
    Quota,
    Transient,
    Caller,
    Neutral,
    Unknown,
}

pub fn classify_codex_upstream_outcome(
    outcome: CodexUpstreamOutcome,
    denial: Option<CodexForbiddenDenial>,
) -> CodexOutcomeClass {
    match outcome {
        CodexUpstreamOutcome::ConnectNeutral => CodexOutcomeClass::Neutral,
        CodexUpstreamOutcome::ConnectError | CodexUpstreamOutcome::Timeout => {
            CodexOutcomeClass::Transient
        }
        CodexUpstreamOutcome::HttpStatus(code) => match code {
            200..=299 => CodexOutcomeClass::Success,
            300..=399 => CodexOutcomeClass::Neutral,
            401 => CodexOutcomeClass::Credential,
            403 => match denial {
                Some(CodexForbiddenDenial::Workspace | CodexForbiddenDenial::Entitlement) => {
                    CodexOutcomeClass::Workspace
                }
                Some(CodexForbiddenDenial::Ambiguous) => CodexOutcomeClass::Caller,
                None => CodexOutcomeClass::Credential,
            },
            402 | 429 => CodexOutcomeClass::Quota,
            400..=499 => CodexOutcomeClass::Caller,
            500..=599 => CodexOutcomeClass::Transient,
            _ => CodexOutcomeClass::Unknown,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexQuotaCooldown {
    pub hard_block_until_ms: u64,
    pub avoid_until_ms: u64,
    pub source: CodexCooldownSource,
}

fn normalize_reset_timestamp_ms(raw: u64) -> Option<u64> {
    if raw == 0 {
        return None;
    }
    Some(if raw < 1_000_000_000_000 {
        raw.saturating_mul(1000)
    } else {
        raw
    })
}

/// Computes hard block (`<= 15m` for reset-derived, `<= 24h` for Retry-After) and
/// quota avoidance window (`<= 6h` for reset announcements, never shorter than hard block).
pub fn compute_codex_quota_cooldown(
    retry_after: Option<&str>,
    reset_at_candidates: &[u64],
    now_ms: u64,
) -> CodexQuotaCooldown {
    let parsed_retry = retry_after
        .and_then(|raw| parse_retry_after_ms(raw, now_ms, false))
        .filter(|&ms| ms > 0)
        .map(|ms| ms.min(CODEX_MAX_QUOTA_COOLDOWN_MS));

    let (hard_delay, source) = if let Some(ms) = parsed_retry {
        (ms, CodexCooldownSource::RetryAfter)
    } else if let Some(reset_ms) = reset_at_candidates
        .iter()
        .filter_map(|&raw| normalize_reset_timestamp_ms(raw))
        .filter_map(|ts| ts.checked_sub(now_ms).filter(|&d| d > 0))
        .map(|d| d.clamp(1, CODEX_MAX_RESET_DERIVED_COOLDOWN_MS))
        .min()
    {
        (reset_ms, CodexCooldownSource::ResetDerived)
    } else {
        (
            CODEX_DEFAULT_QUOTA_COOLDOWN_MS,
            CodexCooldownSource::Default,
        )
    };

    let hard_block_until_ms = now_ms.saturating_add(hard_delay);
    let announced_avoid = reset_at_candidates
        .iter()
        .filter_map(|&raw| normalize_reset_timestamp_ms(raw))
        .filter_map(|ts| ts.checked_sub(now_ms).filter(|&d| d > 0))
        .map(|d| now_ms.saturating_add(d.min(CODEX_MAX_QUOTA_AVOID_MS)))
        .min()
        .unwrap_or(0);

    CodexQuotaCooldown {
        hard_block_until_ms,
        avoid_until_ms: hard_block_until_ms.max(announced_avoid),
        source,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexAccountHealth {
    pub consecutive_failures: u32,
    pub consecutive_successes: u32,
    pub last_failure_at_ms: Option<u64>,
    pub cooldown_until_ms: Option<u64>,
    pub quota_avoid_until_ms: Option<u64>,
    pub cooldown_since_ms: Option<u64>,
    pub cooldown_source: Option<CodexCooldownSource>,
    pub cooldown_generation: u64,
    pub probe_lease_id: Option<u64>,
    pub probe_lease_generation: Option<u64>,
    pub last_probe_at_ms: Option<u64>,
    pub soft_avoid_until_ms: Option<u64>,
}

impl CodexAccountHealth {
    pub fn is_hard_cooled(&self, now_ms: u64) -> bool {
        self.cooldown_until_ms.is_some_and(|until| until > now_ms)
    }

    pub fn is_quota_avoided(&self, now_ms: u64) -> bool {
        self.quota_avoid_until_ms
            .is_some_and(|until| until > now_ms)
    }

    pub fn is_soft_avoided(&self, now_ms: u64) -> bool {
        self.soft_avoid_until_ms.is_some_and(|until| until > now_ms)
    }

    pub fn can_acquire_probe_lease(&self, now_ms: u64) -> bool {
        let Some(until) = self.cooldown_until_ms.filter(|&u| u > now_ms) else {
            return false;
        };
        if self.cooldown_source == Some(CodexCooldownSource::RetryAfter) {
            return false;
        }
        if self.probe_lease_id.is_some() {
            return false;
        }
        let origin = self
            .last_probe_at_ms
            .or(self.cooldown_since_ms)
            .unwrap_or(until);
        now_ms.saturating_sub(origin) >= CODEX_QUOTA_PROBE_INTERVAL_MS
    }
}

type ScopeKey = (String, CodexQuotaScope);

/// Shared Codex pool health registry with single-slot RAII probe leases.
#[derive(Debug, Clone, Default)]
pub struct CodexPoolHealthStore {
    inner: Arc<Mutex<BTreeMap<ScopeKey, CodexAccountHealth>>>,
}

impl CodexPoolHealthStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, account_id: &str, scope: CodexQuotaScope) -> Option<CodexAccountHealth> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&(account_id.to_owned(), scope)).cloned()
    }

    pub fn record_quota_refusal(
        &self,
        account_id: &str,
        scope: CodexQuotaScope,
        retry_after: Option<&str>,
        reset_at_candidates: &[u64],
        now_ms: u64,
    ) -> CodexQuotaCooldown {
        let cd = compute_codex_quota_cooldown(retry_after, reset_at_candidates, now_ms);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry((account_id.to_owned(), scope)).or_default();
        entry.consecutive_failures = 0;
        entry.consecutive_successes = 0;
        entry.last_failure_at_ms = Some(now_ms);
        entry.cooldown_until_ms = Some(cd.hard_block_until_ms);
        entry.quota_avoid_until_ms = Some(cd.avoid_until_ms);
        entry.cooldown_since_ms = Some(now_ms);
        entry.cooldown_source = Some(cd.source);
        entry.cooldown_generation = entry.cooldown_generation.saturating_add(1);
        cd
    }

    /// Record a transient upstream failure, escalating soft-avoid through `30s -> 2m -> 10m -> 30m`.
    pub fn record_transient_failure(
        &self,
        account_id: &str,
        failover_threshold: u32,
        now_ms: u64,
    ) -> Option<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry((account_id.to_owned(), CodexQuotaScope::Account))
            .or_default();
        let stale = entry
            .last_failure_at_ms
            .is_some_and(|at| now_ms.saturating_sub(at) > CODEX_FAILURE_WINDOW_MS);
        entry.consecutive_failures = if stale {
            1
        } else {
            entry.consecutive_failures.saturating_add(1)
        };
        entry.consecutive_successes = 0;
        entry.last_failure_at_ms = Some(now_ms);

        if failover_threshold > 0 && entry.consecutive_failures >= failover_threshold {
            let step = (entry.consecutive_failures - failover_threshold) as usize;
            let idx = step.min(CODEX_TRANSIENT_SOFT_AVOID_ESCALATION_MS.len() - 1);
            let avoid_until = now_ms.saturating_add(CODEX_TRANSIENT_SOFT_AVOID_ESCALATION_MS[idx]);
            let merged = entry
                .soft_avoid_until_ms
                .filter(|&prev| prev > now_ms)
                .map_or(avoid_until, |prev| prev.max(avoid_until));
            entry.soft_avoid_until_ms = Some(merged);
            return Some(merged);
        }
        None
    }

    pub fn record_success(&self, account_id: &str, failover_threshold: u32) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (account_id.to_owned(), CodexQuotaScope::Account);
        let Some(entry) = guard.get_mut(&key) else {
            return;
        };
        if failover_threshold > 0 && entry.consecutive_failures >= 2 {
            entry.consecutive_successes = entry.consecutive_successes.saturating_add(1);
            if entry.consecutive_successes < 2 {
                return;
            }
        }
        entry.consecutive_failures = 0;
        entry.consecutive_successes = 0;
        entry.soft_avoid_until_ms = None;
    }

    pub fn can_acquire_probe(&self, account_id: &str, scope: CodexQuotaScope, now_ms: u64) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(account_id.to_owned(), scope))
            .is_some_and(|h| h.can_acquire_probe_lease(now_ms))
    }

    /// Acquire the single probe lease slot for `(account_id, scope)`. Dropping the returned
    /// guard without settling releases the slot immediately (RAII cancel safety).
    pub fn try_acquire_probe_lease(
        &self,
        account_id: &str,
        scope: CodexQuotaScope,
        now_ms: u64,
    ) -> Option<CodexProbeLeaseGuard> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(&(account_id.to_owned(), scope))?;
        if !entry.can_acquire_probe_lease(now_ms) {
            return None;
        }
        let lease_id = NEXT_LEASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let generation = entry.cooldown_generation;
        entry.probe_lease_id = Some(lease_id);
        entry.probe_lease_generation = Some(generation);
        entry.last_probe_at_ms = Some(now_ms);
        Some(CodexProbeLeaseGuard {
            store: Arc::clone(&self.inner),
            account_id: account_id.to_owned(),
            scope,
            lease_id,
            cooldown_generation: generation,
            settled: false,
        })
    }
}

/// RAII probe lease guard: dropping without calling `settle_*` releases the single probe slot.
#[derive(Debug)]
pub struct CodexProbeLeaseGuard {
    store: Arc<Mutex<BTreeMap<ScopeKey, CodexAccountHealth>>>,
    account_id: String,
    scope: CodexQuotaScope,
    lease_id: u64,
    cooldown_generation: u64,
    settled: bool,
}

impl CodexProbeLeaseGuard {
    pub fn lease_id(&self) -> u64 {
        self.lease_id
    }

    pub fn cooldown_generation(&self) -> u64 {
        self.cooldown_generation
    }

    pub fn settle_recovered(mut self, now_ms: u64) -> bool {
        self.settled = true;
        let mut guard = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let key = (self.account_id.clone(), self.scope);
        let Some(entry) = guard.get_mut(&key) else {
            return false;
        };
        if entry.probe_lease_id != Some(self.lease_id) {
            return false;
        }
        entry.probe_lease_id = None;
        entry.probe_lease_generation = None;
        entry.last_probe_at_ms = Some(now_ms);
        if entry.cooldown_generation != self.cooldown_generation {
            return false;
        }
        entry.cooldown_until_ms = None;
        entry.quota_avoid_until_ms = None;
        entry.cooldown_since_ms = None;
        entry.cooldown_source = None;
        entry.cooldown_generation = entry.cooldown_generation.saturating_add(1);
        true
    }

    pub fn settle_failed(mut self, now_ms: u64) {
        self.settled = true;
        let mut guard = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&(self.account_id.clone(), self.scope))
            && entry.probe_lease_id == Some(self.lease_id)
        {
            entry.probe_lease_id = None;
            entry.probe_lease_generation = None;
            entry.last_probe_at_ms = Some(now_ms);
        }
    }
}

impl Drop for CodexProbeLeaseGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut guard = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&(self.account_id.clone(), self.scope))
            && entry.probe_lease_id == Some(self.lease_id)
        {
            entry.probe_lease_id = None;
            entry.probe_lease_generation = None;
        }
    }
}
