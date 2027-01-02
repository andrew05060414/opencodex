//! Multi-provider live model gathering with partial-failure resilience,
//! single-flight deduplication, TTL/stale caching, and selection preservation
//! (`src/codex/catalog/routed-gather.ts`, `src/codex/catalog/provider-models.ts`).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

pub use crate::catalog::model_cache::{
    DEFAULT_MODEL_CACHE_TTL_MS, MODELS_FETCH_FAILURE_COOLDOWN_MS, ModelCache,
};
use crate::catalog::provider_fetch::{
    DEFAULT_FETCH_TIMEOUT_MS, HttpProviderFetcher, MAX_DISCOVERY_MODELS,
    MAX_DISCOVERY_RESPONSE_BYTES, ProviderFetchError, ProviderFetchRequest, ProviderFetcher,
};
use crate::catalog::singleflight::{
    AdmissionMetrics, CatalogGatherBusyError, MAX_CONCURRENT_CATALOG_GATHERS, SingleFlight,
    SingleFlightError, SingleFlightMetrics,
};
use crate::catalog::{CatalogDiscoveryStatus, CatalogModel, ProviderAuthMode};
use crate::secret::SecretString;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderOutcomeState {
    Authoritative,
    Degraded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModelOutcome {
    pub provider: String,
    pub state: ProviderOutcomeState,
    pub content_revision: String,
    /// `true` iff this call completed an upstream probe and recorded a fresh observation.
    pub observed_fresh: bool,
}

#[derive(Debug, Clone)]
pub struct ProviderGatherInput {
    pub name: String,
    pub adapter: String,
    pub base_url: String,
    pub auth_mode: ProviderAuthMode,
    pub api_key: Option<SecretString>,
    pub disabled: bool,
    pub live_models: bool,
    pub configured_models: Vec<String>,
    pub selected_models: Vec<String>,
    pub allow_private_network: bool,
    pub timeout_ms: u64,
    pub prefer_order: bool,
    pub skip_invalid_rows: bool,
    pub context_cap: Option<u64>,
    pub custom_headers: Vec<(String, String)>,
}

impl ProviderGatherInput {
    pub fn new(
        name: impl Into<String>,
        adapter: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            adapter: adapter.into(),
            base_url: base_url.into(),
            auth_mode: ProviderAuthMode::ApiKey,
            api_key: None,
            disabled: false,
            live_models: true,
            configured_models: Vec::new(),
            selected_models: Vec::new(),
            allow_private_network: false,
            timeout_ms: DEFAULT_FETCH_TIMEOUT_MS,
            prefer_order: false,
            skip_invalid_rows: false,
            context_cap: None,
            custom_headers: Vec::new(),
        }
    }

    /// Configured + user-selected fallback rows preserved when upstream probes fail.
    pub fn fallback_models(&self) -> Vec<CatalogModel> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for id in self
            .configured_models
            .iter()
            .chain(self.selected_models.iter())
        {
            let trimmed = id.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
                continue;
            }
            let mut m = CatalogModel::minimal(&self.name, trimmed);
            if let Some(cap) = self.context_cap {
                m.context_window = Some(cap);
            }
            out.push(m);
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatherResult {
    pub models: Vec<CatalogModel>,
    pub provider_outcomes: Vec<ProviderModelOutcome>,
    pub provider_revisions: BTreeMap<String, String>,
    pub all_providers_degraded: bool,
    pub coalesced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GatherFlightKey {
    graph_digest: String,
    ttl_ms: u64,
    cache_generation: u64,
}

/// Multi-provider live catalog gatherer with single-flight deduplication and
/// partial-failure resilience.
pub struct CatalogGatherer {
    fetcher: Arc<dyn ProviderFetcher>,
    cache: Arc<ModelCache>,
    flights: SingleFlight<GatherFlightKey, GatherResult>,
    ttl_ms: u64,
    cooldown_ms: u64,
}

impl CatalogGatherer {
    pub fn with_http_fetcher() -> Self {
        Self::new(Arc::new(HttpProviderFetcher::new()))
    }

    pub fn new(fetcher: Arc<dyn ProviderFetcher>) -> Self {
        Self {
            fetcher,
            cache: Arc::new(ModelCache::new()),
            flights: SingleFlight::new(MAX_CONCURRENT_CATALOG_GATHERS),
            ttl_ms: DEFAULT_MODEL_CACHE_TTL_MS,
            cooldown_ms: MODELS_FETCH_FAILURE_COOLDOWN_MS,
        }
    }

    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }

    pub fn with_cooldown_ms(mut self, cooldown_ms: u64) -> Self {
        self.cooldown_ms = cooldown_ms;
        self
    }

    pub fn cache(&self) -> &Arc<ModelCache> {
        &self.cache
    }

    pub fn single_flight_metrics(&self) -> SingleFlightMetrics {
        self.flights.metrics()
    }

    pub fn admission_metrics(&self) -> AdmissionMetrics {
        self.flights.admission_metrics()
    }

    /// Gathers models across all enabled providers concurrently, coalescing identical
    /// concurrent requests onto a single upstream probe per provider.
    pub async fn gather_routed_models(
        &self,
        providers: &[ProviderGatherInput],
        cancel: &CancellationToken,
    ) -> Result<GatherResult, CatalogGatherBusyError> {
        let active: Vec<ProviderGatherInput> =
            providers.iter().filter(|p| !p.disabled).cloned().collect();
        let key = GatherFlightKey {
            graph_digest: compute_provider_graph_digest(&active),
            ttl_ms: self.ttl_ms,
            cache_generation: self.cache.generation(),
        };
        match self
            .flights
            .run_cancellable(key, cancel, |flight_cancel| {
                let active_ref = &active;
                async move {
                    self.gather_uncached(active_ref, false, &flight_cancel)
                        .await
                }
            })
            .await
        {
            Ok((mut result, shared)) => {
                result.coalesced = shared;
                Ok(result)
            }
            Err(SingleFlightError::Busy(err)) => Err(err),
            Err(SingleFlightError::Cancelled) => Ok(self.cancelled_fallback_result(&active)),
        }
    }

    fn cancelled_fallback_result(&self, providers: &[ProviderGatherInput]) -> GatherResult {
        let mut all_models = Vec::new();
        let mut outcomes = Vec::with_capacity(providers.len());
        let mut revisions = BTreeMap::new();
        for prov in providers {
            let rev = self.cache.observe_revision(&prov.name);
            revisions.insert(prov.name.clone(), rev.clone());
            outcomes.push(ProviderModelOutcome {
                provider: prov.name.clone(),
                state: ProviderOutcomeState::Degraded,
                content_revision: rev,
                observed_fresh: false,
            });
            let authority = provider_authority_digest(prov);
            all_models.extend(self.degraded_fallback(prov, &authority));
        }
        GatherResult {
            models: all_models,
            provider_outcomes: outcomes,
            provider_revisions: revisions,
            all_providers_degraded: !providers.is_empty(),
            coalesced: false,
        }
    }

    /// Forces a fresh discovery probe for one provider (bypassing TTL and cooldown)
    /// while preserving stale cached models as fallback if the forced probe fails.
    pub async fn refresh_single_provider(
        &self,
        provider: &ProviderGatherInput,
        cancel: &CancellationToken,
    ) -> (Vec<CatalogModel>, ProviderModelOutcome) {
        let authority = provider_authority_digest(provider);
        self.cache
            .reconcile_provider_authority(&provider.name, &authority);
        self.cache.expire_provider(&provider.name);
        self.fetch_one_provider(provider, true, cancel).await
    }

    async fn gather_uncached(
        &self,
        providers: &[ProviderGatherInput],
        bypass_cache: bool,
        cancel: &CancellationToken,
    ) -> GatherResult {
        type BoxRowFut<'a> =
            Pin<Box<dyn Future<Output = (Vec<CatalogModel>, ProviderModelOutcome)> + Send + 'a>>;
        let futs: Vec<BoxRowFut<'_>> = providers
            .iter()
            .map(|prov| {
                Box::pin(self.fetch_one_provider(prov, bypass_cache, cancel)) as BoxRowFut<'_>
            })
            .collect();
        let results = join_all_boxed(futs).await;

        let ordered_providers: HashSet<&str> = providers
            .iter()
            .filter(|p| p.prefer_order)
            .map(|p| p.name.as_str())
            .collect();

        let mut all_models = Vec::new();
        let mut outcomes = Vec::with_capacity(results.len());
        let mut revisions = BTreeMap::new();
        for (models, outcome) in results {
            revisions.insert(outcome.provider.clone(), outcome.content_revision.clone());
            outcomes.push(outcome);
            all_models.extend(models);
        }

        all_models.sort_by(|a, b| {
            if a.provider == b.provider {
                if ordered_providers.contains(a.provider.as_str()) {
                    std::cmp::Ordering::Equal
                } else {
                    a.id.cmp(&b.id)
                }
            } else {
                a.provider.cmp(&b.provider)
            }
        });

        let all_degraded = !outcomes.is_empty()
            && outcomes
                .iter()
                .all(|o| o.state == ProviderOutcomeState::Degraded);

        GatherResult {
            models: all_models,
            provider_outcomes: outcomes,
            provider_revisions: revisions,
            all_providers_degraded: all_degraded,
            coalesced: false,
        }
    }

    async fn fetch_one_provider(
        &self,
        prov: &ProviderGatherInput,
        bypass_cache: bool,
        cancel: &CancellationToken,
    ) -> (Vec<CatalogModel>, ProviderModelOutcome) {
        let now_ms = unix_now_ms();
        let authority = provider_authority_digest(prov);
        self.cache
            .reconcile_provider_authority(&prov.name, &authority);
        if prov.auth_mode == ProviderAuthMode::Forward {
            return (
                Vec::new(),
                ProviderModelOutcome {
                    provider: prov.name.clone(),
                    state: ProviderOutcomeState::Authoritative,
                    content_revision: self.cache.observe_revision(&prov.name),
                    observed_fresh: false,
                },
            );
        }
        if !prov.live_models {
            self.cache.clear_status(&prov.name);
            return (
                prov.fallback_models(),
                ProviderModelOutcome {
                    provider: prov.name.clone(),
                    state: ProviderOutcomeState::Authoritative,
                    content_revision: self.cache.observe_revision(&prov.name),
                    observed_fresh: false,
                },
            );
        }

        if !bypass_cache {
            if let Some(fresh) = self.cache.get_fresh_for_authority(
                &prov.name,
                self.ttl_ms,
                now_ms,
                Some(&authority),
            ) {
                return (
                    merge_with_selected_retention(fresh, prov),
                    ProviderModelOutcome {
                        provider: prov.name.clone(),
                        state: ProviderOutcomeState::Authoritative,
                        content_revision: self.cache.observe_revision(&prov.name),
                        observed_fresh: false,
                    },
                );
            }
            if self.cache.is_cooling_down_for_authority(
                &prov.name,
                self.cooldown_ms,
                now_ms,
                Some(&authority),
            ) {
                return (
                    self.degraded_fallback(prov, &authority),
                    ProviderModelOutcome {
                        provider: prov.name.clone(),
                        state: ProviderOutcomeState::Degraded,
                        content_revision: self.cache.observe_revision(&prov.name),
                        observed_fresh: false,
                    },
                );
            }
        }

        let _in_flight = self.cache.enter_provider_in_flight(&prov.name);
        let expected_fence = self.cache.capture_fence(&prov.name);
        let req = ProviderFetchRequest {
            provider_name: prov.name.clone(),
            adapter: prov.adapter.clone(),
            base_url: prov.base_url.clone(),
            auth_mode: prov.auth_mode,
            api_key: prov.api_key.clone(),
            allow_private_network: prov.allow_private_network,
            timeout_ms: prov.timeout_ms,
            max_response_bytes: MAX_DISCOVERY_RESPONSE_BYTES,
            max_models: MAX_DISCOVERY_MODELS,
            skip_invalid_rows: prov.skip_invalid_rows,
            custom_headers: prov.custom_headers.clone(),
        };

        match self.fetcher.fetch_models(&req, cancel).await {
            Ok(mut fetched) => {
                if let Some(cap) = prov.context_cap {
                    for m in &mut fetched.models {
                        m.context_window = Some(m.context_window.map_or(cap, |w| w.min(cap)));
                    }
                }
                let live_count = fetched.models.len();
                let (rev, committed) = self.cache.publish_ok_if_current_for_authority(
                    &prov.name,
                    fetched.models.clone(),
                    live_count,
                    unix_now_ms(),
                    expected_fence,
                    &authority,
                );
                (
                    merge_with_selected_retention(fetched.models, prov),
                    ProviderModelOutcome {
                        provider: prov.name.clone(),
                        state: if committed {
                            ProviderOutcomeState::Authoritative
                        } else {
                            ProviderOutcomeState::Degraded
                        },
                        content_revision: rev,
                        observed_fresh: committed,
                    },
                )
            }
            Err(ProviderFetchError::Cancelled) => {
                let rev = self.cache.observe_revision(&prov.name);
                (
                    self.degraded_fallback(prov, &authority),
                    ProviderModelOutcome {
                        provider: prov.name.clone(),
                        state: ProviderOutcomeState::Degraded,
                        content_revision: rev,
                        observed_fresh: false,
                    },
                )
            }
            Err(err) => {
                let (reason, http_status) = err.failure_reason();
                let (rev, recorded) = self.cache.record_failure_if_current_for_authority(
                    &prov.name,
                    CatalogDiscoveryStatus::Failed {
                        reason,
                        http_status,
                    },
                    unix_now_ms(),
                    expected_fence,
                    &authority,
                );
                (
                    self.degraded_fallback(prov, &authority),
                    ProviderModelOutcome {
                        provider: prov.name.clone(),
                        state: ProviderOutcomeState::Degraded,
                        content_revision: rev,
                        observed_fresh: recorded,
                    },
                )
            }
        }
    }

    /// Never clobbers user-selected or configured models when upstream fails.
    fn degraded_fallback(&self, prov: &ProviderGatherInput, authority: &str) -> Vec<CatalogModel> {
        if let Some(stale) = self
            .cache
            .get_stale_for_authority(&prov.name, Some(authority))
            && !stale.is_empty()
        {
            return merge_with_selected_retention(stale, prov);
        }
        prov.fallback_models()
    }
}

fn merge_with_selected_retention(
    mut rows: Vec<CatalogModel>,
    prov: &ProviderGatherInput,
) -> Vec<CatalogModel> {
    let mut existing: HashSet<String> = rows.iter().map(|m| m.id.clone()).collect();
    for id in prov
        .selected_models
        .iter()
        .chain(prov.configured_models.iter())
    {
        let trimmed = id.trim();
        if !trimmed.is_empty() && existing.insert(trimmed.to_owned()) {
            let mut m = CatalogModel::minimal(&prov.name, trimmed);
            if let Some(cap) = prov.context_cap {
                m.context_window = Some(cap);
            }
            rows.push(m);
        }
    }
    rows
}

/// Polls a vector of boxed futures concurrently in-task with zero `tokio::spawn` calls.
async fn join_all_boxed<T>(mut futs: Vec<Pin<Box<dyn Future<Output = T> + Send + '_>>>) -> Vec<T> {
    let len = futs.len();
    let mut results: Vec<Option<T>> = (0..len).map(|_| None).collect();
    let mut remaining = len;
    poll_fn(|cx| {
        for idx in 0..len {
            if results[idx].is_some() {
                continue;
            }
            if let Poll::Ready(val) = futs[idx].as_mut().poll(cx) {
                results[idx] = Some(val);
                remaining -= 1;
            }
        }
        if remaining == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    results
        .into_iter()
        .map(|item| item.expect("all completed"))
        .collect()
}

fn hash_provider_authority(hasher: &mut Sha256, prov: &ProviderGatherInput) {
    hasher.update(prov.name.as_bytes());
    hasher.update(b"\0");
    hasher.update(prov.adapter.as_bytes());
    hasher.update(b"\0");
    hasher.update(prov.base_url.trim().trim_end_matches('/').as_bytes());
    hasher.update(b"\0");
    let auth_tag: u8 = match prov.auth_mode {
        ProviderAuthMode::ApiKey => 1,
        ProviderAuthMode::Oauth => 2,
        ProviderAuthMode::Forward => 3,
    };
    hasher.update([
        auth_tag,
        u8::from(prov.live_models),
        u8::from(prov.allow_private_network),
        u8::from(prov.skip_invalid_rows),
    ]);
    if let Some(cap) = prov.context_cap {
        hasher.update([1u8]);
        hasher.update(cap.to_le_bytes());
    } else {
        hasher.update([0u8]);
    }
    if let Some(secret) = &prov.api_key {
        hasher.update([1u8]);
        hasher.update(Sha256::digest(secret.expose_secret().as_bytes()));
    } else {
        hasher.update([0u8]);
    }
    hasher.update((prov.custom_headers.len() as u64).to_le_bytes());
    for (hk, hv) in &prov.custom_headers {
        hasher.update((hk.len() as u64).to_le_bytes());
        hasher.update(hk.as_bytes());
        hasher.update((hv.len() as u64).to_le_bytes());
        hasher.update(hv.as_bytes());
    }
}

pub(crate) fn provider_authority_digest(prov: &ProviderGatherInput) -> String {
    let mut hasher = Sha256::new();
    hash_provider_authority(&mut hasher, prov);
    hex_digest(hasher.finalize())
}

fn compute_provider_graph_digest(providers: &[ProviderGatherInput]) -> String {
    let mut hasher = Sha256::new();
    for prov in providers {
        hash_provider_authority(&mut hasher, prov);
        hasher.update([u8::from(prov.prefer_order)]);
        hasher.update(prov.timeout_ms.to_le_bytes());
        for id in &prov.configured_models {
            hasher.update(id.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b";");
        for id in &prov.selected_models {
            hasher.update(id.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b"\n");
    }
    hex_digest(hasher.finalize())
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
