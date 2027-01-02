//! Smooth weighted round-robin pool kernel (`PoolKernel`).
//!
//! Mirrors `src/oauth/pool-kernel.ts`: read-only queries (`peek_round_robin`,
//! `has_remaining`) never mutate cursor weights; only actual selection advances state.

use std::collections::BTreeMap;

use super::policy::{is_generic_failover_provider, normalize_sticky_limit};
use super::select::{
    ExhaustedReason, PoolSelectionOutcome, PoolSelectionRequest, select_with_kernel,
};

#[derive(Debug, Clone, Default)]
struct SelectionCursorState {
    active_key: Option<String>,
    successes: u32,
    current_weights: BTreeMap<String, i64>,
    has_weighted_scores: bool,
}

/// Process-local pool rotation kernel supporting smooth weighted round-robin and sticky limits.
#[derive(Debug, Default)]
pub struct PoolKernel {
    states: BTreeMap<String, SelectionCursorState>,
}

impl PoolKernel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read-only preview: never advances the cursor or mutates weights.
    pub fn peek_round_robin(
        &self,
        pool_key: &str,
        eligible_ids: &[String],
        sticky_limit: u32,
        weights: Option<&[i64]>,
    ) -> Option<String> {
        let mut scratch = self.states.get(pool_key).cloned().unwrap_or_default();
        pick_round_robin_from_state(eligible_ids, sticky_limit, &mut scratch, false, weights)
    }

    /// Mutating selection: advances the round-robin cursor ONLY on actual selection.
    pub fn pick_round_robin(
        &mut self,
        pool_key: &str,
        eligible_ids: &[String],
        sticky_limit: u32,
        weights: Option<&[i64]>,
    ) -> Option<String> {
        let state = self.states.entry(pool_key.to_owned()).or_default();
        pick_round_robin_from_state(eligible_ids, sticky_limit, state, true, weights)
    }

    pub fn note_rotation_success(&mut self, pool_key: &str, account_id: &str, sticky_limit: u32) {
        let limit = normalize_sticky_limit(Some(i64::from(sticky_limit)));
        let Some(state) = self.states.get_mut(pool_key) else {
            return;
        };
        if state.active_key.as_deref() != Some(account_id) {
            state.active_key = Some(account_id.to_owned());
            state.successes = 0;
        }
        state.successes = state.successes.saturating_add(1);
        if state.successes >= limit {
            state.active_key = None;
            state.successes = 0;
        }
    }

    pub fn note_rotation_failure(&mut self, pool_key: &str, account_id: &str) {
        if let Some(state) = self.states.get_mut(pool_key)
            && state.active_key.as_deref() == Some(account_id)
        {
            state.active_key = None;
            state.successes = 0;
        }
    }

    pub fn seed_rotation_account(&mut self, pool_key: &str, account_id: &str) {
        let state = self.states.entry(pool_key.to_owned()).or_default();
        state.active_key = Some(account_id.to_owned());
        state.successes = 0;
        state.current_weights.clear();
        state.has_weighted_scores = false;
    }

    pub fn clear_pool_state(&mut self, pool_key: Option<&str>) {
        match pool_key {
            Some(key) => {
                self.states.remove(key);
            }
            None => self.states.clear(),
        }
    }

    /// Read-only check: returns whether a usable account remains without mutating cursor state.
    pub fn has_remaining(&self, pool_key: &str, request: &PoolSelectionRequest) -> bool {
        let mut scratch_kernel = Self {
            states: self
                .states
                .get(pool_key)
                .map(|s| [(pool_key.to_owned(), s.clone())].into_iter().collect())
                .unwrap_or_default(),
        };
        matches!(
            scratch_kernel.select(pool_key, request),
            PoolSelectionOutcome::Selected { .. }
        )
    }

    /// Generic OAuth entry point enforcing strict exclusion of `anthropic2`, `anthropic`,
    /// `openai`, and `codex-app-server` (SIWC).
    pub fn select_generic_oauth(
        &mut self,
        provider_name: &str,
        auth_mode: Option<&str>,
        is_builtin_anthropic_instance: bool,
        pool_key: &str,
        request: &PoolSelectionRequest,
    ) -> PoolSelectionOutcome {
        if !is_generic_failover_provider(provider_name, auth_mode, is_builtin_anthropic_instance) {
            return PoolSelectionOutcome::Exhausted {
                reason: ExhaustedReason::ProviderExcluded,
                retry_at_ms: None,
            };
        }
        self.select(pool_key, request)
    }

    /// Select the next account in storage order, advancing RR state only when RR picks an account.
    pub fn select(
        &mut self,
        pool_key: &str,
        request: &PoolSelectionRequest,
    ) -> PoolSelectionOutcome {
        select_with_kernel(self, pool_key, request)
    }
}

fn smooth_weighted_index(
    ids: &[String],
    state: &mut SelectionCursorState,
    weights: Option<&[i64]>,
) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut best_score = i64::MIN;
    let mut total: i64 = 0;
    for (idx, id) in ids.iter().enumerate() {
        let weight = weights.and_then(|w| w.get(idx).copied()).unwrap_or(1);
        let current = state.current_weights.get(id).copied().unwrap_or(0);
        let score = current.saturating_add(weight);
        state.current_weights.insert(id.clone(), score);
        total = total.saturating_add(weight);
        if best.is_none() || score > best_score {
            best = Some(idx);
            best_score = score;
        }
    }
    if let Some(best_idx) = best {
        let key = &ids[best_idx];
        let prev = state.current_weights.get(key).copied().unwrap_or(0);
        state
            .current_weights
            .insert(key.clone(), prev.saturating_sub(total));
    }
    best
}

fn pick_round_robin_from_state(
    eligible_ids: &[String],
    sticky_limit: u32,
    state: &mut SelectionCursorState,
    commit_sticky: bool,
    weights: Option<&[i64]>,
) -> Option<String> {
    if eligible_ids.is_empty() {
        return None;
    }
    let limit = normalize_sticky_limit(Some(i64::from(sticky_limit)));
    let weighted =
        weights.is_some_and(|w| w.first().is_some_and(|first| w.iter().any(|x| x != first)));
    if state.has_weighted_scores && !weighted {
        state.current_weights.clear();
        state.has_weighted_scores = false;
    }
    if let Some(active) = state.active_key.as_ref()
        && eligible_ids.iter().any(|id| id == active)
    {
        return Some(active.clone());
    }
    if state.active_key.is_some() {
        state.active_key = None;
        state.successes = 0;
    }
    let active_weights = if weighted { weights } else { None };
    let best_idx = smooth_weighted_index(eligible_ids, state, active_weights)?;
    state.has_weighted_scores = weighted;
    let picked = eligible_ids[best_idx].clone();
    if commit_sticky && limit > 1 {
        state.active_key = Some(picked.clone());
        state.successes = 0;
    }
    Some(picked)
}
