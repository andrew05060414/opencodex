//! Account-scoped upstream WebSocket session pool and RAII lease lifecycle (`P15-39`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub use super::ws_destination::{
    BoxFuture, CODEX_RESPONSES_HTTP_URL, CODEX_RESPONSES_WS_URL, DEFAULT_IDLE_TTL, DEFAULT_MAX_AGE,
    DEFAULT_WAIT_TIMEOUT, MAX_EXCHANGES_PER_SESSION, MAX_POOL_SESSIONS, MAX_SESSIONS_PER_SCOPE,
    MAX_WAITERS_PER_KEY, OPENAI_API_RESPONSES_HTTP_URL, OPENAI_API_RESPONSES_WS_URL,
    WsAccountBindingKey, WsAccountPoolConfig, WsBindingError, WsBindingRequest, WsDestination,
    WsDialError, WsDialRequest, WsInboundFrame, WsRecvError, WsSendError, WsSessionDialer,
    WsSessionHandle,
};
use super::ws_lease::ClaimedSession;
pub use super::ws_lease::WsSessionLease;

pub(super) struct PoolEntry {
    pub(super) entry_id: u64,
    pub(super) binding: WsAccountBindingKey,
    pub(super) handle: Arc<dyn WsSessionHandle>,
    pub(super) busy: bool,
    pub(super) retired: bool,
    pub(super) completed_exchanges: usize,
    pub(super) created_at: Instant,
    pub(super) idle_since: Instant,
    pub(super) cancel: CancellationToken,
    pub(super) completed_response_ids: HashSet<String>,
}

pub(super) struct Waiter {
    pub(super) waiter_id: u64,
    pub(super) key: WsAccountBindingKey,
    pub(super) tx: oneshot::Sender<Option<WsSessionLease>>,
}

pub(super) struct OneShotEntry {
    pub(super) account_id: String,
    pub(super) handle: Arc<dyn WsSessionHandle>,
    pub(super) cancel: CancellationToken,
}

pub(super) struct PoolState {
    account_epochs: HashMap<String, u64>,
    logged_out_accounts: HashSet<String>,
    pub(super) entries: HashMap<u64, PoolEntry>,
    pub(super) one_shots: HashMap<u64, OneShotEntry>,
    pub(super) waiters: VecDeque<Waiter>,
    pub(super) shutdown: bool,
}

impl PoolState {
    fn new() -> Self {
        Self {
            account_epochs: HashMap::new(),
            logged_out_accounts: HashSet::new(),
            entries: HashMap::new(),
            one_shots: HashMap::new(),
            waiters: VecDeque::new(),
            shutdown: false,
        }
    }

    fn current_epoch(&mut self, account_id: &str) -> u64 {
        *self
            .account_epochs
            .entry(account_id.to_owned())
            .or_insert(1)
    }

    pub(super) fn validate_account_epoch(
        &mut self,
        account_id: &str,
        epoch: u64,
    ) -> Result<(), WsBindingError> {
        if self.logged_out_accounts.contains(account_id) {
            return Err(WsBindingError::AccountLoggedOut {
                account_id: account_id.to_owned(),
            });
        }
        let current = self.current_epoch(account_id);
        if epoch != current {
            return Err(WsBindingError::StaleAuthEpoch {
                account_id: account_id.to_owned(),
                requested: epoch,
                current,
            });
        }
        Ok(())
    }

    fn sweep(
        &mut self,
        config: &WsAccountPoolConfig,
        now: Instant,
    ) -> Vec<Arc<dyn WsSessionHandle>> {
        let expired_ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let expired = !entry.busy
                    && (entry.retired
                        || !entry.handle.is_open()
                        || now.saturating_duration_since(entry.idle_since) >= config.idle_ttl
                        || now.saturating_duration_since(entry.created_at) >= config.max_age);
                expired.then_some(*id)
            })
            .collect();
        let mut to_close = Vec::with_capacity(expired_ids.len());
        for id in expired_ids {
            if let Some(entry) = self.entries.remove(&id) {
                entry.cancel.cancel();
                to_close.push(entry.handle);
            }
        }
        to_close
    }

    pub(super) fn wake_waiters_matching<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&WsAccountBindingKey) -> bool,
    {
        let mut remaining = VecDeque::with_capacity(self.waiters.len());
        while let Some(waiter) = self.waiters.pop_front() {
            if predicate(&waiter.key) {
                let _ = waiter.tx.send(None);
            } else {
                remaining.push_back(waiter);
            }
        }
        self.waiters = remaining;
    }
}

pub struct WsAccountSessionPool {
    config: WsAccountPoolConfig,
    dialer: Arc<dyn WsSessionDialer>,
    state: Arc<Mutex<PoolState>>,
    next_id: AtomicU64,
}

impl WsAccountSessionPool {
    pub fn new(dialer: Arc<dyn WsSessionDialer>, config: WsAccountPoolConfig) -> Self {
        Self {
            config,
            dialer,
            state: Arc::new(Mutex::new(PoolState::new())),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn current_auth_epoch(&self, account_id: &str) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.current_epoch(account_id)
    }

    pub fn login_account(&self, account_id: &str) -> u64 {
        let (new_epoch, to_close) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.logged_out_accounts.remove(account_id);
            let entry = state
                .account_epochs
                .entry(account_id.to_owned())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            let new_epoch = *entry;
            let to_close = Self::invalidate_locked(&mut state, account_id);
            (new_epoch, to_close)
        };
        for handle in to_close {
            handle.close_immediately();
        }
        new_epoch
    }

    pub fn rotate_account_token(&self, account_id: &str) -> u64 {
        let (new_epoch, to_close) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next = state
                .account_epochs
                .entry(account_id.to_owned())
                .or_insert(1);
            *next = next.saturating_add(1);
            let new_epoch = *next;
            let to_close = Self::invalidate_locked(&mut state, account_id);
            (new_epoch, to_close)
        };
        for handle in to_close {
            handle.close_immediately();
        }
        new_epoch
    }

    pub fn logout_account(&self, account_id: &str) {
        let to_close = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.logged_out_accounts.insert(account_id.to_owned());
            let next = state
                .account_epochs
                .entry(account_id.to_owned())
                .or_insert(1);
            *next = next.saturating_add(1);
            Self::invalidate_locked(&mut state, account_id)
        };
        for handle in to_close {
            handle.close_immediately();
        }
    }

    fn invalidate_locked(state: &mut PoolState, account_id: &str) -> Vec<Arc<dyn WsSessionHandle>> {
        let mut to_close = Vec::new();
        let mut idle_remove = Vec::new();
        for (id, entry) in &mut state.entries {
            if entry.binding.account_id != account_id {
                continue;
            }
            entry.retired = true;
            entry.cancel.cancel();
            to_close.push(Arc::clone(&entry.handle));
            if !entry.busy {
                idle_remove.push(*id);
            }
        }
        for id in idle_remove {
            state.entries.remove(&id);
        }
        let one_shot_ids: Vec<u64> = state
            .one_shots
            .iter()
            .filter_map(|(id, e)| (e.account_id == account_id).then_some(*id))
            .collect();
        for id in one_shot_ids {
            if let Some(entry) = state.one_shots.remove(&id) {
                entry.cancel.cancel();
                to_close.push(entry.handle);
            }
        }
        state.wake_waiters_matching(|k| k.account_id == account_id);
        to_close
    }

    pub async fn acquire(
        &self,
        request: &WsBindingRequest,
        cancel: CancellationToken,
    ) -> Result<WsSessionLease, WsBindingError> {
        if cancel.is_cancelled() {
            return Err(WsBindingError::Cancelled);
        }
        let binding = request.build_binding_key()?;
        let mut waiter_rx = None;
        let to_close = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return Err(WsBindingError::Cancelled);
            }
            state.validate_account_epoch(&binding.account_id, binding.auth_epoch)?;
            let closed = state.sweep(&self.config, Instant::now());

            if request.reuse_eligible {
                if let Some(claimed) = Self::claim_idle_exact(&mut state, &binding) {
                    drop(state);
                    for h in closed {
                        h.close_immediately();
                    }
                    return Ok(WsSessionLease::pooled(
                        claimed,
                        Arc::clone(&self.state),
                        self.config.clone(),
                    ));
                }

                let has_busy_match = state
                    .entries
                    .values()
                    .any(|e| !e.retired && e.busy && e.binding == binding && e.handle.is_open());
                state.waiters.retain(|w| !w.tx.is_closed());
                let queued = state.waiters.iter().filter(|w| w.key == binding).count();
                if has_busy_match && queued < MAX_WAITERS_PER_KEY {
                    let (tx, rx) = oneshot::channel();
                    let waiter_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    state.waiters.push_back(Waiter {
                        waiter_id,
                        key: binding.clone(),
                        tx,
                    });
                    waiter_rx = Some((waiter_id, rx));
                }
            }
            closed
        };
        for h in to_close {
            h.close_immediately();
        }

        if let Some((waiter_id, rx)) = waiter_rx {
            let _waiter_guard = WaiterGuard {
                state: Arc::clone(&self.state),
                waiter_id,
            };
            let received = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(WsBindingError::Cancelled);
                }
                res = tokio::time::timeout(self.config.wait_timeout, rx) => {
                    res.ok().and_then(Result::ok).flatten()
                }
            };
            drop(_waiter_guard);
            if let Some(lease) = received {
                return Ok(lease);
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return Err(WsBindingError::Cancelled);
            }
            state.validate_account_epoch(&binding.account_id, binding.auth_epoch)?;
        }

        let dial_req = WsDialRequest {
            ws_url: request.destination.ws_url.clone(),
            destination_host: request.destination.destination_host.clone(),
            proxy_route: request.destination.proxy_route.clone(),
            account_id: request.account_id.clone(),
            auth_epoch: request.auth_epoch,
            bearer: request.bearer.clone(),
            headers: request.headers.clone(),
        };
        let handle = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(WsBindingError::Cancelled),
            res = self.dialer.dial(&dial_req, cancel.clone()) => {
                res.map_err(WsBindingError::DialFailed)?
            }
        };

        let (lease_result, evicted) =
            self.register_dialed(request.reuse_eligible, binding, handle, &cancel);
        for h in evicted {
            h.close_immediately();
        }
        lease_result
    }

    fn register_dialed(
        &self,
        reuse_eligible: bool,
        binding: WsAccountBindingKey,
        handle: Arc<dyn WsSessionHandle>,
        cancel: &CancellationToken,
    ) -> (
        Result<WsSessionLease, WsBindingError>,
        Vec<Arc<dyn WsSessionHandle>>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown || cancel.is_cancelled() {
            return (Err(WsBindingError::Cancelled), vec![handle]);
        }
        if let Err(err) = state.validate_account_epoch(&binding.account_id, binding.auth_epoch) {
            return (Err(err), vec![handle]);
        }
        let mut evicted = state.sweep(&self.config, Instant::now());
        let retainable = reuse_eligible
            && Self::ensure_capacity(&mut state, &binding, &self.config, &mut evicted);
        if !retainable {
            let one_shot_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let one_shot_cancel = CancellationToken::new();
            state.one_shots.insert(
                one_shot_id,
                OneShotEntry {
                    account_id: binding.account_id.clone(),
                    handle: Arc::clone(&handle),
                    cancel: one_shot_cancel.clone(),
                },
            );
            return (
                Ok(WsSessionLease::one_shot(
                    one_shot_id,
                    binding,
                    handle,
                    one_shot_cancel,
                    Arc::clone(&self.state),
                )),
                evicted,
            );
        }
        let entry_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let entry_cancel = CancellationToken::new();
        let now = Instant::now();
        state.entries.insert(
            entry_id,
            PoolEntry {
                entry_id,
                binding: binding.clone(),
                handle: Arc::clone(&handle),
                busy: true,
                retired: false,
                completed_exchanges: 0,
                created_at: now,
                idle_since: now,
                cancel: entry_cancel.clone(),
                completed_response_ids: HashSet::new(),
            },
        );
        (
            Ok(WsSessionLease::pooled(
                ClaimedSession {
                    entry_id,
                    binding,
                    handle,
                    cancel: entry_cancel,
                    reused: false,
                    completed_response_ids: HashSet::new(),
                },
                Arc::clone(&self.state),
                self.config.clone(),
            )),
            evicted,
        )
    }

    fn claim_idle_exact(
        state: &mut PoolState,
        binding: &WsAccountBindingKey,
    ) -> Option<ClaimedSession> {
        let id = state
            .entries
            .values()
            .find(|e| !e.busy && !e.retired && e.binding == *binding && e.handle.is_open())
            .map(|e| e.entry_id)?;
        let entry = state.entries.get_mut(&id)?;
        entry.busy = true;
        Some(ClaimedSession {
            entry_id: entry.entry_id,
            binding: entry.binding.clone(),
            handle: Arc::clone(&entry.handle),
            cancel: entry.cancel.clone(),
            reused: entry.completed_exchanges > 0,
            completed_response_ids: entry.completed_response_ids.clone(),
        })
    }

    fn evict_oldest_idle(
        state: &mut PoolState,
        scope_filter: Option<[u8; 32]>,
        evicted: &mut Vec<Arc<dyn WsSessionHandle>>,
    ) -> bool {
        let oldest = state
            .entries
            .values()
            .filter(|e| !e.busy && scope_filter.is_none_or(|s| e.binding.scope_digest == s))
            .min_by_key(|e| e.idle_since)
            .map(|e| e.entry_id);
        let Some(id) = oldest else { return false };
        if let Some(entry) = state.entries.remove(&id) {
            entry.cancel.cancel();
            evicted.push(entry.handle);
        }
        true
    }

    fn ensure_capacity(
        state: &mut PoolState,
        binding: &WsAccountBindingKey,
        config: &WsAccountPoolConfig,
        evicted: &mut Vec<Arc<dyn WsSessionHandle>>,
    ) -> bool {
        let scope_count = state
            .entries
            .values()
            .filter(|e| !e.retired && e.binding.scope_digest == binding.scope_digest)
            .count();
        if scope_count >= config.max_sessions_per_scope
            && !Self::evict_oldest_idle(state, Some(binding.scope_digest), evicted)
        {
            return false;
        }
        if state.entries.len() >= config.max_sessions
            && !Self::evict_oldest_idle(state, None, evicted)
        {
            return false;
        }
        true
    }

    pub fn shutdown(&self) {
        let to_close = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.wake_waiters_matching(|_| true);
            let mut handles: Vec<Arc<dyn WsSessionHandle>> = state
                .entries
                .drain()
                .map(|(_, entry)| {
                    entry.cancel.cancel();
                    entry.handle
                })
                .collect();
            for (_, entry) in state.one_shots.drain() {
                entry.cancel.cancel();
                handles.push(entry.handle);
            }
            handles
        };
        for handle in to_close {
            handle.close_immediately();
        }
    }

    pub fn snapshot(&self) -> (usize, usize, usize) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active_pooled = state.entries.values().filter(|e| e.busy).count();
        let idle = state.entries.len().saturating_sub(active_pooled);
        (
            active_pooled + state.one_shots.len(),
            idle,
            state.waiters.len(),
        )
    }
}

struct WaiterGuard {
    state: Arc<Mutex<PoolState>>,
    waiter_id: u64,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.waiters.retain(|w| w.waiter_id != self.waiter_id);
    }
}
