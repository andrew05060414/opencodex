//! Caller-driven single-flight deduplication and bounded admission gate
//! (`src/codex/catalog/routed-gather.ts`).
//!
//! Zero `tokio::spawn` calls: the leader executes inline while concurrent callers
//! with identical flight keys wait on a `tokio::sync::watch` channel. If the leader
//! is dropped/cancelled before finishing, its RAII guard evicts the map entry before
//! dropping the channel sender so followers cleanly re-elect a new leader.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Mirrors `MAX_CONCURRENT_CATALOG_GATHERS` in `src/codex/catalog/routed-gather.ts`.
pub const MAX_CONCURRENT_CATALOG_GATHERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SingleFlightError {
    Busy(CatalogGatherBusyError),
    Cancelled,
}

impl From<CatalogGatherBusyError> for SingleFlightError {
    fn from(err: CatalogGatherBusyError) -> Self {
        Self::Busy(err)
    }
}

/// Returned when all catalog gather admission slots are occupied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogGatherBusyError {
    pub limit: usize,
    pub retry_after_secs: u64,
}

impl CatalogGatherBusyError {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            retry_after_secs: 1,
        }
    }

    pub fn code(&self) -> &'static str {
        "catalog_busy"
    }
}

impl fmt::Display for CatalogGatherBusyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "catalog_gathers admission limit ({}) reached; retry after {}s",
            self.limit, self.retry_after_secs
        )
    }
}

impl std::error::Error for CatalogGatherBusyError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionMetrics {
    pub in_flight: usize,
    pub limit: usize,
    pub admitted: u64,
    pub rejected: u64,
}

/// Non-blocking bounded concurrency gate mirroring `createAdmissionGate("catalog_gathers", 8)`.
pub struct AdmissionGate {
    limit: usize,
    in_flight: AtomicUsize,
    admitted: AtomicU64,
    rejected: AtomicU64,
}

impl AdmissionGate {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            in_flight: AtomicUsize::new(0),
            admitted: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
        }
    }

    pub fn try_acquire(self: &Arc<Self>) -> Result<AdmissionLease, CatalogGatherBusyError> {
        loop {
            let current = self.in_flight.load(Ordering::Acquire);
            if current >= self.limit {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                return Err(CatalogGatherBusyError::new(self.limit));
            }
            if self
                .in_flight
                .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.admitted.fetch_add(1, Ordering::Relaxed);
                return Ok(AdmissionLease {
                    gate: Arc::clone(self),
                });
            }
        }
    }

    pub fn metrics(&self) -> AdmissionMetrics {
        AdmissionMetrics {
            in_flight: self.in_flight.load(Ordering::Acquire),
            limit: self.limit,
            admitted: self.admitted.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
        }
    }
}

impl Default for AdmissionGate {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT_CATALOG_GATHERS)
    }
}

pub struct AdmissionLease {
    gate: Arc<AdmissionGate>,
}

impl Drop for AdmissionLease {
    fn drop(&mut self) {
        self.gate.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SingleFlightMetrics {
    pub active_flights: usize,
    pub leader_executions: u64,
    pub coalesced_waiters: u64,
    pub leader_failovers: u64,
}

struct FlightSlot<V> {
    id: u64,
    rx: watch::Receiver<Option<V>>,
}

struct LeaderGuard<K: Eq + Hash + Clone, V> {
    flights: Arc<Mutex<HashMap<K, FlightSlot<V>>>>,
    key: K,
    id: u64,
    tx: Option<watch::Sender<Option<V>>>,
}

impl<K: Eq + Hash + Clone, V> LeaderGuard<K, V> {
    fn complete(mut self, value: V) {
        self.evict_self();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(value));
        }
    }

    fn evict_self(&self) {
        let mut map = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&self.key).is_some_and(|slot| slot.id == self.id) {
            map.remove(&self.key);
        }
    }
}

impl<K: Eq + Hash + Clone, V> Drop for LeaderGuard<K, V> {
    fn drop(&mut self) {
        if self.tx.is_some() {
            // Evict before dropping `tx` so woken followers re-elect a fresh slot.
            self.evict_self();
            drop(self.tx.take());
        }
    }
}

/// Deduplicates concurrent async operations keyed by `K`.
pub struct SingleFlight<K: Eq + Hash + Clone, V: Clone> {
    flights: Arc<Mutex<HashMap<K, FlightSlot<V>>>>,
    gate: Arc<AdmissionGate>,
    next_id: AtomicU64,
    leader_executions: AtomicU64,
    coalesced_waiters: AtomicU64,
    leader_failovers: AtomicU64,
}

impl<K: Eq + Hash + Clone, V: Clone> SingleFlight<K, V> {
    pub fn new(max_concurrent_leaders: usize) -> Self {
        Self {
            flights: Arc::new(Mutex::new(HashMap::new())),
            gate: Arc::new(AdmissionGate::new(max_concurrent_leaders)),
            next_id: AtomicU64::new(1),
            leader_executions: AtomicU64::new(0),
            coalesced_waiters: AtomicU64::new(0),
            leader_failovers: AtomicU64::new(0),
        }
    }

    /// Runs `make_work` once per active key `K` while concurrent callers with the
    /// same key await the leader's result. Returns `(value, was_shared)`.
    pub async fn run<F, Fut>(
        &self,
        key: K,
        mut make_work: F,
    ) -> Result<(V, bool), CatalogGatherBusyError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = V>,
    {
        let never_cancel = CancellationToken::new();
        match self
            .run_cancellable(key, &never_cancel, |_| make_work())
            .await
        {
            Ok(pair) => Ok(pair),
            Err(SingleFlightError::Busy(err)) => Err(err),
            Err(SingleFlightError::Cancelled) => unreachable!("uncancellable token"),
        }
    }

    /// Runs `make_work` with cancellation isolation:
    /// - Cancelling a follower exits immediately without affecting the leader or other followers.
    /// - Cancelling the leader cancels its flight-scoped token and drops the slot without publishing
    ///   a result, waking any healthy followers to re-elect a fresh leader.
    pub async fn run_cancellable<F, Fut>(
        &self,
        key: K,
        cancel: &CancellationToken,
        mut make_work: F,
    ) -> Result<(V, bool), SingleFlightError>
    where
        F: FnMut(CancellationToken) -> Fut,
        Fut: Future<Output = V>,
    {
        loop {
            if cancel.is_cancelled() {
                return Err(SingleFlightError::Cancelled);
            }

            enum Role<K: Eq + Hash + Clone, V> {
                Leader(LeaderGuard<K, V>, AdmissionLease),
                Follower(watch::Receiver<Option<V>>),
            }

            let role = {
                let mut map = self.flights.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = map.get(&key) {
                    self.coalesced_waiters.fetch_add(1, Ordering::Relaxed);
                    Role::Follower(existing.rx.clone())
                } else {
                    let lease = self.gate.try_acquire()?;
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let (tx, rx) = watch::channel(None);
                    map.insert(key.clone(), FlightSlot { id, rx });
                    self.leader_executions.fetch_add(1, Ordering::Relaxed);
                    Role::Leader(
                        LeaderGuard {
                            flights: Arc::clone(&self.flights),
                            key: key.clone(),
                            id,
                            tx: Some(tx),
                        },
                        lease,
                    )
                }
            };

            match role {
                Role::Leader(guard, _lease) => {
                    let flight_cancel = CancellationToken::new();
                    let value = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            flight_cancel.cancel();
                            return Err(SingleFlightError::Cancelled);
                        }
                        val = make_work(flight_cancel.clone()) => val,
                    };
                    guard.complete(value.clone());
                    return Ok((value, false));
                }
                Role::Follower(mut rx) => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(SingleFlightError::Cancelled),
                        res = rx.wait_for(Option::is_some) => match res {
                            Ok(guard) => {
                                if let Some(value) = guard.as_ref() {
                                    return Ok((value.clone(), true));
                                }
                            }
                            Err(_) => {
                                self.leader_failovers.fetch_add(1, Ordering::Relaxed);
                            }
                        },
                    }
                }
            }
        }
    }

    pub fn clear(&self) {
        self.flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn is_in_flight(&self, key: &K) -> bool {
        self.flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }

    pub fn metrics(&self) -> SingleFlightMetrics {
        let active_flights = self.flights.lock().unwrap_or_else(|e| e.into_inner()).len();
        SingleFlightMetrics {
            active_flights,
            leader_executions: self.leader_executions.load(Ordering::Relaxed),
            coalesced_waiters: self.coalesced_waiters.load(Ordering::Relaxed),
            leader_failovers: self.leader_failovers.load(Ordering::Relaxed),
        }
    }

    pub fn admission_metrics(&self) -> AdmissionMetrics {
        self.gate.metrics()
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT_CATALOG_GATHERS)
    }
}
