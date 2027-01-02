//! Subagent fallback resolution, model health store, and cancel-safe single-flight
//! quota prefetch matching `src/codex/subagent-model-fallback.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use hyper::HeaderMap;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::combo::Clock;
use crate::slug_codec::encode_routed_model_id;

fn slugs_equivalent(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (a.split_once('/'), b.split_once('/')) {
        (Some((pa, ma)), Some((pb, mb))) if !pa.is_empty() && !pb.is_empty() => {
            pa == pb && encode_routed_model_id(ma) == encode_routed_model_id(mb)
        }
        _ => false,
    }
}

use super::collaboration::{ParentSessionAffinityStore, is_thread_spawn_request};
use super::policy::{
    FallbackEvent, FallbackEventRing, FallbackGuardResult, FallbackHop, FallbackPolicyConfig,
    FallbackSite, FallbackTarget, FallbackTrigger, guard_fallback_hop,
};

pub const DEFAULT_SUBAGENT_MODEL_FALLBACK_POLL_MS: u64 = 60_000;
const MIN_POLL_INTERVAL_MS: u64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct HealthEntry {
    unavailable_until_ms: u64,
    reason: String,
}

/// Per-(account, model) temporary unavailability cache for subagent fallback.
pub struct SubagentModelHealthStore {
    clock: Arc<dyn Clock>,
    entries: Mutex<HashMap<String, HealthEntry>>,
}

impl SubagentModelHealthStore {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn key(account_id: Option<&str>, model: &str) -> String {
        format!(
            "{}::{}",
            account_id.unwrap_or("none"),
            model.to_ascii_lowercase()
        )
    }

    pub fn note_failure(&self, account_id: Option<&str>, model: &str, ttl_ms: u64, reason: &str) {
        let now = self.clock.now_epoch_ms();
        let until = now.saturating_add(ttl_ms.max(MIN_POLL_INTERVAL_MS));
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| v.unavailable_until_ms > now);
        guard.insert(
            Self::key(account_id, model),
            HealthEntry {
                unavailable_until_ms: until,
                reason: reason.to_owned(),
            },
        );
    }

    pub fn is_blocked(&self, account_id: Option<&str>, model: &str) -> bool {
        let now = self.clock.now_epoch_ms();
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&Self::key(account_id, model))
            .is_some_and(|e| e.unavailable_until_ms > now)
    }

    pub fn sweep_expired(&self) -> usize {
        let now = self.clock.now_epoch_ms();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|_, v| v.unavailable_until_ms > now);
        before.saturating_sub(guard.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefetchStatus {
    FreshCache,
    CoalescedSuccess,
    LeaderSuccess,
    Skipped,
    Failed,
}

#[derive(Default)]
struct PrefetchState {
    primed_at_ms: Option<u64>,
    next_epoch: u64,
    in_flight: Option<(u64, watch::Receiver<Option<bool>>)>,
}

/// Cancel-safe, panic-safe single-flight quota prefetch without `tokio::spawn`.
/// N concurrent subagent spawns trigger at most 1 underlying quota lookup.
pub struct SingleFlightQuotaPrefetch {
    clock: Arc<dyn Clock>,
    poll_interval_ms: u64,
    state: Arc<AsyncMutex<PrefetchState>>,
}

struct LeaderGuard {
    state: Arc<AsyncMutex<PrefetchState>>,
    epoch: u64,
    tx: Option<watch::Sender<Option<bool>>>,
    disarmed: bool,
}

impl LeaderGuard {
    fn disarm(&mut self) -> Option<watch::Sender<Option<bool>>> {
        self.disarmed = true;
        self.tx.take()
    }
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        // Leader cancelled or panicked before explicit completion: wake waiters
        // with `Some(false)` and clear `in_flight` only if our epoch is still active.
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(false));
        }
        if let Ok(mut guard) = self.state.try_lock()
            && guard
                .in_flight
                .as_ref()
                .is_some_and(|(ep, _)| *ep == self.epoch)
        {
            guard.in_flight = None;
        }
    }
}

impl SingleFlightQuotaPrefetch {
    pub fn new(clock: Arc<dyn Clock>, poll_interval_ms: u64) -> Self {
        Self {
            clock,
            poll_interval_ms: poll_interval_ms.max(MIN_POLL_INTERVAL_MS),
            state: Arc::new(AsyncMutex::new(PrefetchState::default())),
        }
    }

    pub async fn maybe_prime<F, Fut>(
        &self,
        host_circuit_open: bool,
        native_main_reads_forbidden: bool,
        lookup: F,
    ) -> PrefetchStatus
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = bool>,
    {
        if native_main_reads_forbidden || host_circuit_open {
            return PrefetchStatus::Skipped;
        }

        let rx_or_leader = {
            let mut guard = self.state.lock().await;
            let now = self.clock.now_epoch_ms();
            let active_rx = guard.in_flight.as_ref().and_then(|(_, rx)| {
                (rx.borrow().is_none() && rx.has_changed().is_ok()).then(|| rx.clone())
            });
            if let Some(rx) = active_rx {
                Err(rx)
            } else {
                guard.in_flight = None;
                if guard
                    .primed_at_ms
                    .is_some_and(|t| now.saturating_sub(t) < self.poll_interval_ms)
                {
                    return PrefetchStatus::FreshCache;
                }
                guard.next_epoch = guard.next_epoch.wrapping_add(1);
                let epoch = guard.next_epoch;
                let (tx, rx) = watch::channel(None);
                guard.in_flight = Some((epoch, rx));
                Ok((epoch, tx))
            }
        };

        match rx_or_leader {
            Err(mut rx) => loop {
                if let Some(ok) = *rx.borrow() {
                    return if ok {
                        PrefetchStatus::CoalescedSuccess
                    } else {
                        PrefetchStatus::Failed
                    };
                }
                if rx.changed().await.is_err() {
                    return PrefetchStatus::Failed;
                }
            },
            Ok((epoch, tx)) => {
                let mut guard = LeaderGuard {
                    state: Arc::clone(&self.state),
                    epoch,
                    tx: Some(tx),
                    disarmed: false,
                };
                let ok = lookup().await;
                let completed_at = self.clock.now_epoch_ms();
                let tx = {
                    let mut st = self.state.lock().await;
                    if ok {
                        st.primed_at_ms = Some(completed_at);
                    }
                    if st.in_flight.as_ref().is_some_and(|(ep, _)| *ep == epoch) {
                        st.in_flight = None;
                    }
                    guard.disarm()
                };
                if let Some(tx) = tx {
                    let _ = tx.send(Some(ok));
                }
                if ok {
                    PrefetchStatus::LeaderSuccess
                } else {
                    PrefetchStatus::Failed
                }
            }
        }
    }
}

/// Build deduplicated fallback chain: primary -> extra -> global -> trailing.
pub fn build_subagent_model_chain(
    primary: &str,
    extra: &[String],
    global: &[String],
    trailing: &[String],
    account_namespaces: &BTreeSet<String>,
) -> Vec<String> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = chain_dedupe_key(trimmed, account_namespaces);
        if seen.insert(key) {
            chain.push(trimmed.to_owned());
        }
    };
    push(primary);
    for m in extra {
        push(m);
    }
    for m in global {
        push(m);
    }
    for m in trailing {
        push(m);
    }
    chain
}

fn chain_dedupe_key(model: &str, account_namespaces: &BTreeSet<String>) -> String {
    if let Some((prefix, rest)) = model.split_once('/')
        && account_namespaces.contains(prefix)
    {
        return format!("account:{prefix}:{}", rest.to_ascii_lowercase());
    }
    format!("model:{}", model.to_ascii_lowercase())
}

#[derive(Debug, Clone)]
pub struct SubagentCandidateState {
    pub selector: String,
    pub provider: String,
    pub model: String,
    pub disabled: bool,
    pub provider_disabled: bool,
    pub pool_scoped: bool,
    pub account_paused: bool,
    pub account_usable: bool,
    pub quota_exhausted: bool,
}

impl SubagentCandidateState {
    pub fn available_for(
        &self,
        account_id: Option<&str>,
        health: &SubagentModelHealthStore,
    ) -> bool {
        if self.disabled || self.provider_disabled {
            return false;
        }
        let scoped_account = if self.pool_scoped { account_id } else { None };
        if health.is_blocked(scoped_account, &self.selector) {
            return false;
        }
        if self.pool_scoped {
            if account_id.is_none() || self.account_paused || !self.account_usable {
                return false;
            }
            if self.quota_exhausted {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Default, Clone)]
pub struct SubagentFallbackConfig {
    pub global_chain: Vec<String>,
    pub by_model: BTreeMap<String, Vec<String>>,
    pub account_namespaces: BTreeSet<String>,
    pub fallback_policy: Option<FallbackPolicyConfig>,
}

pub struct SubagentRequestContext<'a> {
    pub headers: &'a HeaderMap,
    pub raw_body: &'a Bytes,
    pub primary_model: &'a str,
    pub device_ids: &'a [String],
    pub fallback_account_id: Option<&'a str>,
    pub candidates: &'a HashMap<String, SubagentCandidateState>,
    pub config: &'a SubagentFallbackConfig,
    pub health: &'a SubagentModelHealthStore,
    pub affinity: &'a ParentSessionAffinityStore,
    pub ring: Option<&'a FallbackEventRing>,
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubagentResolution {
    /// Normal (non-subagent-spawn) request: body bytes are guaranteed 100% untouched.
    PassThrough { raw_body: Bytes },
    /// Subagent spawn whose primary model is available (no rewrite).
    KeepPrimary {
        model: String,
        parent_account_id: Option<String>,
    },
    /// Subagent spawn rewritten to an available fallback candidate after policy approval.
    Rewritten {
        from: String,
        to: String,
        rewritten_body: Bytes,
        skipped: Vec<String>,
        parent_account_id: Option<String>,
        event: Option<FallbackEvent>,
    },
    /// Subagent fallback denied by policy: fail-closed HTTP 503 with zero upstream dispatch.
    PolicyDenied {
        status: u16,
        headers: Vec<(String, String)>,
        body: Value,
        event: FallbackEvent,
    },
}

/// Resolve a request through the subagent fallback boundary.
/// Non-spawn requests return `PassThrough` with original raw bytes untouched.
pub fn resolve_subagent_request(ctx: &SubagentRequestContext<'_>) -> SubagentResolution {
    if !is_thread_spawn_request(ctx.headers) {
        return SubagentResolution::PassThrough {
            raw_body: ctx.raw_body.clone(),
        };
    }

    let parent_account_id = ctx.affinity.resolve_parent_account(ctx.headers);
    let effective_account = parent_account_id.as_deref().or(ctx.fallback_account_id);

    let extra: Vec<String> = ctx
        .config
        .by_model
        .iter()
        .filter(|(k, _)| slugs_equivalent(k, ctx.primary_model))
        .flat_map(|(_, v)| v.iter().cloned())
        .collect();

    if extra.is_empty() && ctx.config.global_chain.is_empty() {
        return SubagentResolution::KeepPrimary {
            model: ctx.primary_model.to_owned(),
            parent_account_id,
        };
    }

    let chain = build_subagent_model_chain(
        ctx.primary_model,
        &extra,
        &ctx.config.global_chain,
        &[],
        &ctx.config.account_namespaces,
    );

    let mut skipped = Vec::new();
    let mut chosen: Option<&SubagentCandidateState> = None;
    for selector in &chain {
        match ctx.candidates.get(selector) {
            Some(cand) if cand.available_for(effective_account, ctx.health) => {
                chosen = Some(cand);
                break;
            }
            _ => skipped.push(selector.clone()),
        }
    }

    let Some(target) = chosen else {
        return SubagentResolution::KeepPrimary {
            model: ctx.primary_model.to_owned(),
            parent_account_id,
        };
    };

    if slugs_equivalent(&target.selector, ctx.primary_model) {
        return SubagentResolution::KeepPrimary {
            model: ctx.primary_model.to_owned(),
            parent_account_id,
        };
    }

    let from_target = target_of(ctx.candidates, ctx.primary_model);
    let to_target = FallbackTarget {
        provider: target.provider.clone(),
        model: target.model.clone(),
    };
    let hop = FallbackHop {
        site: FallbackSite::Subagent,
        route: ctx.primary_model.to_owned(),
        aliases: Vec::new(),
        from: from_target,
        to: to_target,
        trigger: FallbackTrigger::Unavailable,
        device_ids: ctx.device_ids.to_vec(),
        failure_status: None,
        retry_after: None,
        now_ms: ctx.now_ms,
    };

    match guard_fallback_hop(ctx.config.fallback_policy.as_ref(), &hop, ctx.ring) {
        FallbackGuardResult::Refused {
            status,
            headers,
            body,
            event,
            ..
        } => SubagentResolution::PolicyDenied {
            status,
            headers,
            body,
            event,
        },
        FallbackGuardResult::Allowed { event, .. } => {
            if let Some(ref e) = event
                && let Some(ring) = ctx.ring
            {
                ring.record(e.clone());
            }
            let rewritten_body = rewrite_model_bytes(ctx.raw_body, &target.selector);
            SubagentResolution::Rewritten {
                from: ctx.primary_model.to_owned(),
                to: target.selector.clone(),
                rewritten_body,
                skipped,
                parent_account_id,
                event,
            }
        }
    }
}

fn target_of(
    candidates: &HashMap<String, SubagentCandidateState>,
    selector: &str,
) -> FallbackTarget {
    if let Some(c) = candidates.get(selector) {
        return FallbackTarget {
            provider: c.provider.clone(),
            model: c.model.clone(),
        };
    }
    if let Some((p, m)) = selector.split_once('/') {
        FallbackTarget {
            provider: p.to_owned(),
            model: m.to_owned(),
        }
    } else {
        FallbackTarget {
            provider: "openai".to_owned(),
            model: selector.to_owned(),
        }
    }
}

fn rewrite_model_bytes(raw_body: &Bytes, new_model: &str) -> Bytes {
    let Ok(mut val) = serde_json::from_slice::<Value>(raw_body) else {
        return raw_body.clone();
    };
    if let Some(obj) = val.as_object_mut() {
        obj.insert("model".to_owned(), Value::String(new_model.to_owned()));
        if let Ok(encoded) = serde_json::to_vec(&val) {
            return Bytes::from(encoded);
        }
    }
    raw_body.clone()
}
