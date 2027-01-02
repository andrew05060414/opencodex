//! Per-provider TTL/stale model cache and discovery status tracking
//! (`src/codex/model-cache.ts`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::catalog::{CatalogDiscoveryStatus, CatalogModel};

pub const DEFAULT_MODEL_CACHE_TTL_MS: u64 = 5 * 60 * 1_000;
pub const MODELS_FETCH_FAILURE_COOLDOWN_MS: u64 = 30_000;

#[derive(Debug, Clone)]
struct CacheEntry {
    models: Vec<CatalogModel>,
    fetched_at_ms: u64,
    expired: bool,
    authority: Option<String>,
}

#[derive(Debug, Clone)]
struct FailureEntry {
    at_ms: u64,
    authority: Option<String>,
}

#[derive(Debug, Default)]
struct CacheInner {
    entries: HashMap<String, CacheEntry>,
    failures: HashMap<String, FailureEntry>,
    statuses: HashMap<String, CatalogDiscoveryStatus>,
    live_counts: HashMap<String, usize>,
    revisions: HashMap<String, u64>,
    global_clear_gen: u64,
    provider_generations: HashMap<String, u64>,
    provider_authorities: HashMap<String, String>,
    in_flight_providers: HashMap<String, usize>,
}

/// Thread-safe per-provider model cache mirroring `src/codex/model-cache.ts`.
pub struct ModelCache {
    inner: Mutex<CacheInner>,
    generation: AtomicU64,
}

impl Default for ModelCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CacheInner::default()),
            generation: AtomicU64::new(1),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.global_clear_gen = guard.global_clear_gen.wrapping_add(1);
        guard.entries.clear();
        guard.failures.clear();
        guard.provider_generations.clear();
        guard.provider_authorities.clear();
    }

    pub fn clear_provider(&self, provider: &str) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.remove(provider);
        guard.failures.remove(provider);
        guard.provider_authorities.remove(provider);
        let prov_gen = guard
            .provider_generations
            .entry(provider.to_owned())
            .or_insert(0);
        *prov_gen = prov_gen.wrapping_add(1);
        let rev = guard.revisions.entry(provider.to_owned()).or_insert(0);
        *rev += 1;
    }

    /// Binds `provider` to `authority` (URL + credential digest). If the provider previously
    /// observed a different authority, invalidates cached models, cooldowns, statuses, and
    /// advances this provider's fence so stale in-flight probes cannot publish under the new
    /// authority. Returns `true` when an authority change invalidated prior state.
    pub fn reconcile_provider_authority(&self, provider: &str, authority: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev_matches = guard
            .provider_authorities
            .get(provider)
            .is_some_and(|existing| existing == authority);
        let entry_mismatched = guard
            .entries
            .get(provider)
            .is_some_and(|entry| entry.authority.as_deref() != Some(authority));
        let failure_mismatched = guard
            .failures
            .get(provider)
            .is_some_and(|failure| failure.authority.as_deref() != Some(authority));
        if prev_matches && !entry_mismatched && !failure_mismatched {
            return false;
        }
        let had_prior = guard.provider_authorities.contains_key(provider)
            || entry_mismatched
            || failure_mismatched;
        guard
            .provider_authorities
            .insert(provider.to_owned(), authority.to_owned());
        if !had_prior {
            return false;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.entries.remove(provider);
        guard.failures.remove(provider);
        guard.statuses.remove(provider);
        guard.live_counts.remove(provider);
        let prov_gen = guard
            .provider_generations
            .entry(provider.to_owned())
            .or_insert(0);
        *prov_gen = prov_gen.wrapping_add(1);
        let rev = guard.revisions.entry(provider.to_owned()).or_insert(0);
        *rev += 1;
        true
    }

    /// Marks the cached entry expired while retaining its models for stale fallback
    /// if a forced refresh fails, and advances ONLY this provider's generation fence.
    pub fn expire_provider(&self, provider: &str) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.get_mut(provider) {
            entry.expired = true;
        }
        guard.failures.remove(provider);
        let prov_gen = guard
            .provider_generations
            .entry(provider.to_owned())
            .or_insert(0);
        *prov_gen = prov_gen.wrapping_add(1);
    }

    /// Captures `(global_clear_gen, provider_gen)` for fencing writes to `provider`
    /// without cross-talk from concurrent probes of other providers.
    pub fn capture_fence(&self, provider: &str) -> (u64, u64) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.global_clear_gen,
            guard
                .provider_generations
                .get(provider)
                .copied()
                .unwrap_or(0),
        )
    }

    pub fn get_fresh(&self, provider: &str, ttl_ms: u64, now_ms: u64) -> Option<Vec<CatalogModel>> {
        self.get_fresh_for_authority(provider, ttl_ms, now_ms, None)
    }

    pub fn get_fresh_for_authority(
        &self,
        provider: &str,
        ttl_ms: u64,
        now_ms: u64,
        authority: Option<&str>,
    ) -> Option<Vec<CatalogModel>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entries.get(provider)?;
        if entry.expired {
            return None;
        }
        if let Some(auth) = authority
            && entry.authority.as_deref() != Some(auth)
        {
            return None;
        }
        (now_ms.saturating_sub(entry.fetched_at_ms) < ttl_ms).then(|| entry.models.clone())
    }

    pub fn get_stale(&self, provider: &str) -> Option<Vec<CatalogModel>> {
        self.get_stale_for_authority(provider, None)
    }

    pub fn get_stale_for_authority(
        &self,
        provider: &str,
        authority: Option<&str>,
    ) -> Option<Vec<CatalogModel>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entries.get(provider)?;
        if let Some(auth) = authority
            && entry.authority.as_deref() != Some(auth)
        {
            return None;
        }
        Some(entry.models.clone())
    }

    pub fn is_cooling_down(&self, provider: &str, cooldown_ms: u64, now_ms: u64) -> bool {
        self.is_cooling_down_for_authority(provider, cooldown_ms, now_ms, None)
    }

    pub fn is_cooling_down_for_authority(
        &self,
        provider: &str,
        cooldown_ms: u64,
        now_ms: u64,
        authority: Option<&str>,
    ) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(failure) = guard.failures.get(provider) else {
            return false;
        };
        if now_ms.saturating_sub(failure.at_ms) >= cooldown_ms {
            return false;
        }
        if let Some(auth) = authority
            && let Some(recorded_auth) = failure.authority.as_deref()
        {
            return recorded_auth == auth;
        }
        true
    }

    pub fn publish_ok(
        &self,
        provider: &str,
        models: Vec<CatalogModel>,
        live_count: usize,
        now_ms: u64,
    ) -> String {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::commit_ok_locked(
            &mut guard,
            &self.generation,
            provider,
            models,
            live_count,
            now_ms,
            None,
        )
    }

    /// Publishes discovered models only if no `clear()`, `clear_provider(provider)`,
    /// `expire_provider(provider)`, or newer commit for `provider` occurred since
    /// `expected_fence` was captured. Returns `(revision, committed)`.
    pub fn publish_ok_if_current(
        &self,
        provider: &str,
        models: Vec<CatalogModel>,
        live_count: usize,
        now_ms: u64,
        expected_fence: (u64, u64),
    ) -> (String, bool) {
        self.publish_ok_if_current_inner(provider, models, live_count, now_ms, expected_fence, None)
    }

    /// Authority-bound variant of `publish_ok_if_current`: rejects stale in-flight probes
    /// whenever the provider's active authority or fence has advanced.
    pub fn publish_ok_if_current_for_authority(
        &self,
        provider: &str,
        models: Vec<CatalogModel>,
        live_count: usize,
        now_ms: u64,
        expected_fence: (u64, u64),
        authority: &str,
    ) -> (String, bool) {
        self.publish_ok_if_current_inner(
            provider,
            models,
            live_count,
            now_ms,
            expected_fence,
            Some(authority),
        )
    }

    fn publish_ok_if_current_inner(
        &self,
        provider: &str,
        models: Vec<CatalogModel>,
        live_count: usize,
        now_ms: u64,
        expected_fence: (u64, u64),
        authority: Option<&str>,
    ) -> (String, bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current_fence = (
            guard.global_clear_gen,
            guard
                .provider_generations
                .get(provider)
                .copied()
                .unwrap_or(0),
        );
        let authority_ok = authority.is_none_or(|auth| {
            guard.provider_authorities.get(provider).map(String::as_str) == Some(auth)
        });
        if current_fence != expected_fence || !authority_ok {
            let rev = *guard.revisions.get(provider).unwrap_or(&0);
            return (
                format!("rev-{}-{rev}", self.generation.load(Ordering::Acquire)),
                false,
            );
        }
        let rev = Self::commit_ok_locked(
            &mut guard,
            &self.generation,
            provider,
            models,
            live_count,
            now_ms,
            authority.map(ToOwned::to_owned),
        );
        (rev, true)
    }

    fn commit_ok_locked(
        guard: &mut CacheInner,
        generation: &AtomicU64,
        provider: &str,
        models: Vec<CatalogModel>,
        live_count: usize,
        now_ms: u64,
        authority: Option<String>,
    ) -> String {
        let next_gen = generation.fetch_add(1, Ordering::AcqRel) + 1;
        guard.entries.insert(
            provider.to_owned(),
            CacheEntry {
                models,
                fetched_at_ms: now_ms,
                expired: false,
                authority,
            },
        );
        guard.failures.remove(provider);
        guard
            .statuses
            .insert(provider.to_owned(), CatalogDiscoveryStatus::Ok);
        guard.live_counts.insert(provider.to_owned(), live_count);
        let prov_gen = guard
            .provider_generations
            .entry(provider.to_owned())
            .or_insert(0);
        *prov_gen = prov_gen.wrapping_add(1);
        let rev = guard.revisions.entry(provider.to_owned()).or_insert(0);
        *rev += 1;
        format!("rev-{next_gen}-{rev}")
    }

    pub fn record_failure(
        &self,
        provider: &str,
        status: CatalogDiscoveryStatus,
        now_ms: u64,
    ) -> String {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.failures.insert(
            provider.to_owned(),
            FailureEntry {
                at_ms: now_ms,
                authority: None,
            },
        );
        guard.statuses.insert(provider.to_owned(), status);
        let rev = *guard.revisions.get(provider).unwrap_or(&0);
        format!("rev-{}-{rev}", self.generation())
    }

    /// Records a failure only if `expected_fence` is still current for `provider`.
    /// Returns `(revision, recorded)`.
    pub fn record_failure_if_current(
        &self,
        provider: &str,
        status: CatalogDiscoveryStatus,
        now_ms: u64,
        expected_fence: (u64, u64),
    ) -> (String, bool) {
        self.record_failure_if_current_inner(provider, status, now_ms, expected_fence, None)
    }

    /// Authority-bound variant of `record_failure_if_current`: prevents stale in-flight
    /// failures from cooling down or poisoning status under a newer provider authority.
    pub fn record_failure_if_current_for_authority(
        &self,
        provider: &str,
        status: CatalogDiscoveryStatus,
        now_ms: u64,
        expected_fence: (u64, u64),
        authority: &str,
    ) -> (String, bool) {
        self.record_failure_if_current_inner(
            provider,
            status,
            now_ms,
            expected_fence,
            Some(authority),
        )
    }

    fn record_failure_if_current_inner(
        &self,
        provider: &str,
        status: CatalogDiscoveryStatus,
        now_ms: u64,
        expected_fence: (u64, u64),
        authority: Option<&str>,
    ) -> (String, bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current_fence = (
            guard.global_clear_gen,
            guard
                .provider_generations
                .get(provider)
                .copied()
                .unwrap_or(0),
        );
        let authority_ok = authority.is_none_or(|auth| {
            guard.provider_authorities.get(provider).map(String::as_str) == Some(auth)
        });
        if current_fence != expected_fence || !authority_ok {
            let rev = *guard.revisions.get(provider).unwrap_or(&0);
            return (
                format!("rev-{}-{rev}", self.generation.load(Ordering::Acquire)),
                false,
            );
        }
        guard.failures.insert(
            provider.to_owned(),
            FailureEntry {
                at_ms: now_ms,
                authority: authority.map(ToOwned::to_owned),
            },
        );
        guard.statuses.insert(provider.to_owned(), status);
        let rev = *guard.revisions.get(provider).unwrap_or(&0);
        (
            format!("rev-{}-{rev}", self.generation.load(Ordering::Acquire)),
            true,
        )
    }

    pub fn clear_status(&self, provider: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.statuses.remove(provider);
        guard.live_counts.remove(provider);
    }

    pub fn discovery_status(&self, provider: &str) -> Option<CatalogDiscoveryStatus> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .statuses
            .get(provider)
            .cloned()
    }

    pub fn live_model_count(&self, provider: &str) -> Option<usize> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_counts
            .get(provider)
            .copied()
    }

    pub fn observe_revision(&self, provider: &str) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rev = *guard.revisions.get(provider).unwrap_or(&0);
        format!("rev-{}-{rev}", self.generation())
    }

    pub fn is_provider_in_flight(&self, provider: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight_providers
            .get(provider)
            .is_some_and(|&c| c > 0)
    }

    pub(crate) fn try_enter_provider_in_flight(
        self: &Arc<Self>,
        provider: &str,
    ) -> Option<ProviderInFlightGuard> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let count = guard
            .in_flight_providers
            .entry(provider.to_owned())
            .or_insert(0);
        if *count > 0 {
            return None;
        }
        *count = 1;
        Some(ProviderInFlightGuard {
            cache: Arc::clone(self),
            provider: provider.to_owned(),
        })
    }

    pub(crate) fn enter_provider_in_flight(
        self: &Arc<Self>,
        provider: &str,
    ) -> ProviderInFlightGuard {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard
            .in_flight_providers
            .entry(provider.to_owned())
            .or_insert(0) += 1;
        ProviderInFlightGuard {
            cache: Arc::clone(self),
            provider: provider.to_owned(),
        }
    }
}

pub(crate) struct ProviderInFlightGuard {
    cache: Arc<ModelCache>,
    provider: String,
}

impl Drop for ProviderInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.cache.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = guard.in_flight_providers.get_mut(&self.provider) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                guard.in_flight_providers.remove(&self.provider);
            }
        }
    }
}
