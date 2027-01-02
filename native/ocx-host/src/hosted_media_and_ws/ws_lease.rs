//! RAII WebSocket session lease with clean pool return or fail-closed disposal (`P15-39`).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio_util::sync::CancellationToken;

use super::ws_account_binding::PoolState;
use super::ws_destination::{WsAccountBindingKey, WsAccountPoolConfig, WsSessionHandle};

pub(super) struct ClaimedSession {
    pub(super) entry_id: u64,
    pub(super) binding: WsAccountBindingKey,
    pub(super) handle: Arc<dyn WsSessionHandle>,
    pub(super) cancel: CancellationToken,
    pub(super) reused: bool,
    pub(super) completed_response_ids: HashSet<String>,
}

pub struct WsSessionLease {
    entry_id: Option<u64>,
    one_shot_id: Option<u64>,
    binding: WsAccountBindingKey,
    handle: Arc<dyn WsSessionHandle>,
    cancel: CancellationToken,
    reused: bool,
    completed_response_ids: HashSet<String>,
    pool_state: Arc<Mutex<PoolState>>,
    pool_config: Option<WsAccountPoolConfig>,
    released: AtomicBool,
}

impl WsSessionLease {
    pub(super) fn pooled(
        claimed: ClaimedSession,
        pool_state: Arc<Mutex<PoolState>>,
        pool_config: WsAccountPoolConfig,
    ) -> Self {
        Self {
            entry_id: Some(claimed.entry_id),
            one_shot_id: None,
            binding: claimed.binding,
            handle: claimed.handle,
            cancel: claimed.cancel,
            reused: claimed.reused,
            completed_response_ids: claimed.completed_response_ids,
            pool_state,
            pool_config: Some(pool_config),
            released: AtomicBool::new(false),
        }
    }

    pub(super) fn one_shot(
        one_shot_id: u64,
        binding: WsAccountBindingKey,
        handle: Arc<dyn WsSessionHandle>,
        cancel: CancellationToken,
        pool_state: Arc<Mutex<PoolState>>,
    ) -> Self {
        Self {
            entry_id: None,
            one_shot_id: Some(one_shot_id),
            binding,
            handle,
            cancel,
            reused: false,
            completed_response_ids: HashSet::new(),
            pool_state,
            pool_config: None,
            released: AtomicBool::new(false),
        }
    }

    pub fn binding(&self) -> &WsAccountBindingKey {
        &self.binding
    }

    pub fn handle(&self) -> &Arc<dyn WsSessionHandle> {
        &self.handle
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn is_reused(&self) -> bool {
        self.reused
    }

    pub fn has_completed_response(&self, response_id: &str) -> bool {
        self.completed_response_ids.contains(response_id)
    }

    pub fn release_clean(self, completed_response_id: Option<String>) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let (Some(entry_id), Some(pool_config)) = (self.entry_id, &self.pool_config) else {
            self.dispose_one_shot();
            return;
        };
        let Some(completed_id) = completed_response_id.filter(|id| !id.is_empty()) else {
            self.dispose_pooled(entry_id);
            return;
        };

        let mut close_now = false;
        {
            let mut state = self.pool_state.lock().unwrap_or_else(|e| e.into_inner());
            let epoch_ok = !state.shutdown
                && state
                    .validate_account_epoch(&self.binding.account_id, self.binding.auth_epoch)
                    .is_ok();
            let now = Instant::now();
            if let Some(entry) = state.entries.get_mut(&entry_id) {
                entry.completed_exchanges += 1;
                entry.completed_response_ids.insert(completed_id);
                let retain = epoch_ok
                    && !entry.retired
                    && entry.handle.is_open()
                    && entry.completed_exchanges < pool_config.max_exchanges_per_session
                    && now.saturating_duration_since(entry.created_at) < pool_config.max_age;
                if retain {
                    let binding = entry.binding.clone();
                    let handle = Arc::clone(&entry.handle);
                    let entry_cancel = entry.cancel.clone();
                    let completed = entry.completed_response_ids.clone();
                    // Skip closed waiters and disarm any rejected handoff before Drop
                    // so Drop never re-locks `self.pool_state` on the same thread.
                    while let Some(pos) = state.waiters.iter().position(|w| w.key == binding) {
                        let Some(waiter) = state.waiters.remove(pos) else {
                            break;
                        };
                        if waiter.tx.is_closed() {
                            continue;
                        }
                        let handoff = WsSessionLease::pooled(
                            ClaimedSession {
                                entry_id,
                                binding: binding.clone(),
                                handle: Arc::clone(&handle),
                                cancel: entry_cancel.clone(),
                                reused: true,
                                completed_response_ids: completed.clone(),
                            },
                            Arc::clone(&self.pool_state),
                            pool_config.clone(),
                        );
                        match waiter.tx.send(Some(handoff)) {
                            Ok(()) => return,
                            Err(Some(returned)) => {
                                returned.released.store(true, Ordering::Release);
                            }
                            Err(None) => {}
                        }
                    }
                    if let Some(entry) = state.entries.get_mut(&entry_id) {
                        entry.busy = false;
                        entry.idle_since = now;
                    }
                    return;
                }
                state.entries.remove(&entry_id);
                state.wake_waiters_matching(|k| *k == self.binding);
                close_now = true;
            }
        }
        if close_now {
            self.handle.close_immediately();
        }
    }

    pub fn dispose(self) {
        self.dispose_inner();
    }

    fn dispose_inner(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(entry_id) = self.entry_id {
            self.dispose_pooled(entry_id);
        } else {
            self.dispose_one_shot();
        }
    }

    fn dispose_one_shot(&self) {
        if let Some(id) = self.one_shot_id {
            let mut state = self.pool_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = state.one_shots.remove(&id) {
                entry.cancel.cancel();
            }
        }
        self.handle.close_immediately();
    }

    fn dispose_pooled(&self, entry_id: u64) {
        {
            let mut state = self.pool_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = state.entries.remove(&entry_id) {
                entry.cancel.cancel();
            }
            state.wake_waiters_matching(|k| *k == self.binding);
        }
        self.handle.close_immediately();
    }
}

impl Drop for WsSessionLease {
    fn drop(&mut self) {
        self.dispose_inner();
    }
}
