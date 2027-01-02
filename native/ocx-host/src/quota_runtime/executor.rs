//! Unified Quota Polling Executor (P15-15):
//! - Single-in-flight coalescing per account using `tokio::sync::watch` + RAII `LeaderGuard`
//!   (zero `tokio::spawn`, cancellation-safe when leader drops).
//! - Zero outbound requests when polling is disabled.
//! - Zero model inference turns during polling.
//! - Strict host-pinning and redirect refusal before any credential bytes leave the host.
//! - Response-header quota learning, reset detection, auto-pause/unpause transitions, and
//!   `/api/accounts/events`-compatible account-state event emission.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::watch;

use super::auto_pause::{AccountAutoPausePolicy, AccountAutoPauseTracker, AccountPauseTransition};
use super::headers::{
    QuotaResetEvent, QuotaWindowObservation, detect_quota_resets,
    parse_anthropic_ratelimit_headers, parse_codex_quota_headers, parse_generic_ratelimit_headers,
    quota_account_tag, snapshot_to_window_observations,
};
use super::vendors::{
    QuotaVendor, VendorCredential, VendorFetchOutcome, VendorQuotaRequest, fetch_vendor_quota,
};
use super::{
    AccountEventKind, AccountStateChange, AccountStateEvent, AccountStateEventBus, QuotaClock,
    QuotaHttpTransport, QuotaPollOutcome, QuotaSnapshot, QuotaUnavailableReason,
    credential_fingerprint,
};

#[derive(Debug, Clone)]
pub struct QuotaExecutorConfig {
    pub polling_enabled: bool,
    pub request_timeout_ms: u64,
    pub account_tag_salt: String,
    pub auto_pause_policy: AccountAutoPausePolicy,
}

impl Default for QuotaExecutorConfig {
    fn default() -> Self {
        Self {
            polling_enabled: true,
            request_timeout_ms: 8_000,
            account_tag_salt: "ocx-default-salt".to_owned(),
            auto_pause_policy: AccountAutoPausePolicy::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuotaAccountTarget {
    pub provider: String,
    pub account_id: String,
    pub event_kind: AccountEventKind,
    pub incarnation: String,
    pub base_url: Option<String>,
    pub credential: VendorCredential,
    pub force_refresh: bool,
    pub observed_headers: Option<BTreeMap<String, String>>,
    pub observed_sse_payload: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct UpstreamObservation<'a> {
    pub provider: &'a str,
    pub account_id: &'a str,
    pub event_kind: AccountEventKind,
    pub incarnation: &'a str,
    pub status: u16,
    pub headers: &'a BTreeMap<String, String>,
    pub body: Option<&'a Value>,
    pub model_id: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaExecutionReport {
    pub outcome: QuotaPollOutcome,
    pub resets: Vec<QuotaResetEvent>,
    pub pause_transition: AccountPauseTransition,
    pub emitted_events: Vec<AccountStateEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FlightKey {
    provider: String,
    account_id: String,
    credential_fp: String,
    epoch: u64,
}

#[derive(Clone)]
enum FlightState {
    Pending,
    Done(Box<QuotaExecutionReport>),
    Aborted,
}

struct InFlightSlot {
    tx: watch::Sender<FlightState>,
    rx: watch::Receiver<FlightState>,
}

struct LeaderGuard<'a> {
    map: &'a Mutex<HashMap<FlightKey, Arc<InFlightSlot>>>,
    key: FlightKey,
    slot: Arc<InFlightSlot>,
    completed: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
            {
                guard.remove(&self.key);
            }
            let _ = self.slot.tx.send(FlightState::Aborted);
        }
    }
}

pub struct QuotaPollingExecutor<T, C> {
    transport: T,
    clock: C,
    polling_enabled: AtomicBool,
    request_timeout_ms: u64,
    account_tag_salt: String,
    auto_pause_policy: AccountAutoPausePolicy,
    account_epochs: Mutex<HashMap<String, u64>>,
    inflight: Mutex<HashMap<FlightKey, Arc<InFlightSlot>>>,
    baselines: Mutex<HashMap<String, Vec<QuotaWindowObservation>>>,
    auto_pause: AccountAutoPauseTracker,
    event_bus: AccountStateEventBus,
}

impl<T: QuotaHttpTransport, C: QuotaClock> QuotaPollingExecutor<T, C> {
    pub fn new(transport: T, clock: C, config: QuotaExecutorConfig) -> Self {
        Self {
            transport,
            clock,
            polling_enabled: AtomicBool::new(config.polling_enabled),
            request_timeout_ms: config.request_timeout_ms,
            account_tag_salt: config.account_tag_salt,
            auto_pause_policy: config.auto_pause_policy,
            account_epochs: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
            baselines: Mutex::new(HashMap::new()),
            auto_pause: AccountAutoPauseTracker::new(),
            event_bus: AccountStateEventBus::new(),
        }
    }

    pub fn set_polling_enabled(&self, enabled: bool) {
        self.polling_enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn is_polling_enabled(&self) -> bool {
        self.polling_enabled.load(Ordering::SeqCst)
    }

    pub fn event_bus(&self) -> &AccountStateEventBus {
        &self.event_bus
    }

    pub fn auto_pause_tracker(&self) -> &AccountAutoPauseTracker {
        &self.auto_pause
    }

    /// Manually unpause an account (e.g., operator resume / credential rotation) and emit an
    /// `/api/accounts/events`-compatible invalidation event.
    pub fn unpause_account(
        &self,
        provider: &str,
        account_id: &str,
        event_kind: AccountEventKind,
        new_incarnation: &str,
    ) -> Option<AccountStateEvent> {
        let key = format!("{provider}\0{account_id}");
        if self.auto_pause.unpause(&key, new_incarnation) == AccountPauseTransition::Unpaused {
            let tag = quota_account_tag(&key, &self.account_tag_salt);
            Some(self.event_bus.publish(
                provider,
                event_kind,
                Some(AccountStateChange::Unpaused { account_tag: tag }),
            ))
        } else {
            None
        }
    }

    /// Learn quota and refusal state from an upstream inference/API response without polling.
    pub fn observe_upstream_response(&self, obs: UpstreamObservation<'_>) -> QuotaExecutionReport {
        let now = self.clock.now_ms();
        let account_key = format!("{}\0{}", obs.provider, obs.account_id);
        let account_tag = quota_account_tag(&account_key, &self.account_tag_salt);
        let mut emitted = Vec::new();

        let pause_transition = self.auto_pause.observe_response(
            &account_key,
            obs.incarnation,
            self.auto_pause_policy,
            obs.status,
            obs.body,
            now,
        );
        self.emit_pause_transition(
            obs.provider,
            obs.event_kind,
            &account_tag,
            &pause_transition,
            &mut emitted,
        );

        let learned = parse_codex_quota_headers(obs.headers, now, obs.model_id)
            .or_else(|| parse_anthropic_ratelimit_headers(obs.headers, now, Some(obs.status)))
            .or_else(|| parse_generic_ratelimit_headers(obs.headers, now));

        let Some(quota) = learned else {
            return QuotaExecutionReport {
                outcome: QuotaPollOutcome::Unavailable {
                    reason: QuotaUnavailableReason::PassiveNotObserved,
                    terminal: false,
                    coalesced: false,
                },
                resets: Vec::new(),
                pause_transition,
                emitted_events: emitted,
            };
        };

        let resets = self.record_snapshot_and_detect_resets(
            obs.provider,
            &account_key,
            &account_tag,
            obs.event_kind,
            &quota,
            now,
            &mut emitted,
        );

        QuotaExecutionReport {
            outcome: QuotaPollOutcome::Available {
                source: format!("{}:response-headers", obs.provider),
                quota: Box::new(quota),
                coalesced: false,
            },
            resets,
            pause_transition,
            emitted_events: emitted,
        }
    }

    /// Poll quota for one account with single-in-flight coalescing, zero requests when disabled,
    /// strict host-pinning, reset detection, auto-pause handling, and account-state event emission.
    pub async fn poll_account(&self, target: QuotaAccountTarget) -> QuotaExecutionReport {
        if !self.is_polling_enabled() {
            return QuotaExecutionReport {
                outcome: QuotaPollOutcome::Disabled,
                resets: Vec::new(),
                pause_transition: AccountPauseTransition::NoChange,
                emitted_events: Vec::new(),
            };
        }

        let account_key = format!("{}\0{}", target.provider, target.account_id);
        let epoch = {
            let mut epochs = self
                .account_epochs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = epochs.entry(account_key.clone()).or_insert(1);
            if target.force_refresh {
                *entry = entry.saturating_add(1);
            }
            *entry
        };
        let key = FlightKey {
            provider: target.provider.clone(),
            account_id: target.account_id.clone(),
            credential_fp: credential_fingerprint(&target.credential.access_token),
            epoch,
        };

        loop {
            if !self.is_polling_enabled() {
                return QuotaExecutionReport {
                    outcome: QuotaPollOutcome::Disabled,
                    resets: Vec::new(),
                    pause_transition: AccountPauseTransition::NoChange,
                    emitted_events: Vec::new(),
                };
            }
            if self.auto_pause.is_paused(&account_key) {
                return QuotaExecutionReport {
                    outcome: QuotaPollOutcome::Unavailable {
                        reason: QuotaUnavailableReason::AccountPaused,
                        terminal: false,
                        coalesced: false,
                    },
                    resets: Vec::new(),
                    pause_transition: AccountPauseTransition::NoChange,
                    emitted_events: Vec::new(),
                };
            }
            let acquired = {
                let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = map.get(&key) {
                    Err(existing.rx.clone())
                } else {
                    let (tx, rx) = watch::channel(FlightState::Pending);
                    let slot = Arc::new(InFlightSlot { tx, rx });
                    map.insert(key.clone(), Arc::clone(&slot));
                    Ok(slot)
                }
            };

            match acquired {
                Ok(slot) => {
                    let mut guard = LeaderGuard {
                        map: &self.inflight,
                        key: key.clone(),
                        slot: Arc::clone(&slot),
                        completed: false,
                    };
                    let report = self.execute_single_poll(&target, &account_key).await;
                    {
                        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                        if map
                            .get(&key)
                            .is_some_and(|existing| Arc::ptr_eq(existing, &slot))
                        {
                            map.remove(&key);
                        }
                    }
                    guard.completed = true;
                    let _ = slot.tx.send(FlightState::Done(Box::new(report.clone())));
                    return report;
                }
                Err(mut rx) => loop {
                    if let FlightState::Done(report) = rx.borrow().clone() {
                        return mark_coalesced(*report);
                    }
                    if matches!(*rx.borrow(), FlightState::Aborted) {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                },
            }
        }
    }

    async fn execute_single_poll(
        &self,
        target: &QuotaAccountTarget,
        account_key: &str,
    ) -> QuotaExecutionReport {
        let vendor = QuotaVendor::from_provider_id(&target.provider);
        let req = VendorQuotaRequest {
            provider: target.provider.clone(),
            account_id: target.account_id.clone(),
            vendor,
            base_url: target.base_url.clone(),
            credential: target.credential.clone(),
            timeout_ms: self.request_timeout_ms,
            observed_headers: target.observed_headers.clone(),
            observed_sse_payload: target.observed_sse_payload.clone(),
        };
        let fetched = fetch_vendor_quota(&self.transport, &self.clock, &req).await;
        let now = self.clock.now_ms();
        let account_tag = quota_account_tag(account_key, &self.account_tag_salt);
        let mut emitted = Vec::new();

        match fetched {
            VendorFetchOutcome::Available {
                source,
                quota,
                headers: _,
            } => {
                let pause_transition = self.auto_pause.observe_response(
                    account_key,
                    &target.incarnation,
                    self.auto_pause_policy,
                    200,
                    None,
                    now,
                );
                self.emit_pause_transition(
                    &target.provider,
                    target.event_kind,
                    &account_tag,
                    &pause_transition,
                    &mut emitted,
                );
                let resets = self.record_snapshot_and_detect_resets(
                    &target.provider,
                    account_key,
                    &account_tag,
                    target.event_kind,
                    &quota,
                    now,
                    &mut emitted,
                );
                QuotaExecutionReport {
                    outcome: QuotaPollOutcome::Available {
                        source,
                        quota,
                        coalesced: false,
                    },
                    resets,
                    pause_transition,
                    emitted_events: emitted,
                }
            }
            VendorFetchOutcome::AuthoritativeEmpty { source, .. } => QuotaExecutionReport {
                outcome: QuotaPollOutcome::AuthoritativeEmpty {
                    source,
                    coalesced: false,
                },
                resets: Vec::new(),
                pause_transition: AccountPauseTransition::NoChange,
                emitted_events: emitted,
            },
            VendorFetchOutcome::Unavailable {
                reason,
                terminal,
                status,
                error_body,
                ..
            } => {
                let pause_transition = match status {
                    Some(code) => self.auto_pause.observe_response(
                        account_key,
                        &target.incarnation,
                        self.auto_pause_policy,
                        code,
                        error_body.as_ref(),
                        now,
                    ),
                    None => AccountPauseTransition::NoChange,
                };
                self.emit_pause_transition(
                    &target.provider,
                    target.event_kind,
                    &account_tag,
                    &pause_transition,
                    &mut emitted,
                );
                QuotaExecutionReport {
                    outcome: QuotaPollOutcome::Unavailable {
                        reason,
                        terminal,
                        coalesced: false,
                    },
                    resets: Vec::new(),
                    pause_transition,
                    emitted_events: emitted,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_snapshot_and_detect_resets(
        &self,
        provider: &str,
        account_key: &str,
        account_tag: &str,
        event_kind: AccountEventKind,
        quota: &QuotaSnapshot,
        now_ms: u64,
        emitted: &mut Vec<AccountStateEvent>,
    ) -> Vec<QuotaResetEvent> {
        let next_windows = snapshot_to_window_observations(quota, now_ms);
        let previous = {
            let mut baselines = self.baselines.lock().unwrap_or_else(|e| e.into_inner());
            baselines.insert(account_key.to_owned(), next_windows.clone())
        };
        let resets = match previous {
            Some(prev) => detect_quota_resets(provider, account_tag, &prev, &next_windows, now_ms),
            None => Vec::new(),
        };
        for reset in &resets {
            emitted.push(self.event_bus.publish(
                provider,
                event_kind,
                Some(AccountStateChange::QuotaReset {
                    account_tag: account_tag.to_owned(),
                    window: reset.window.clone(),
                }),
            ));
        }
        emitted.push(self.event_bus.publish(
            provider,
            event_kind,
            Some(AccountStateChange::QuotaUpdated {
                account_tag: account_tag.to_owned(),
            }),
        ));
        resets
    }

    fn emit_pause_transition(
        &self,
        provider: &str,
        event_kind: AccountEventKind,
        account_tag: &str,
        transition: &AccountPauseTransition,
        emitted: &mut Vec<AccountStateEvent>,
    ) {
        match transition {
            AccountPauseTransition::Paused(details) => {
                emitted.push(self.event_bus.publish(
                    provider,
                    event_kind,
                    Some(AccountStateChange::AutoPaused {
                        account_tag: account_tag.to_owned(),
                        reason: details.reason,
                    }),
                ));
            }
            AccountPauseTransition::Unpaused => {
                emitted.push(self.event_bus.publish(
                    provider,
                    event_kind,
                    Some(AccountStateChange::Unpaused {
                        account_tag: account_tag.to_owned(),
                    }),
                ));
            }
            AccountPauseTransition::NoChange => {}
        }
    }
}

fn mark_coalesced(mut report: QuotaExecutionReport) -> QuotaExecutionReport {
    report.outcome = match report.outcome {
        QuotaPollOutcome::Available { source, quota, .. } => QuotaPollOutcome::Available {
            source,
            quota,
            coalesced: true,
        },
        QuotaPollOutcome::AuthoritativeEmpty { source, .. } => {
            QuotaPollOutcome::AuthoritativeEmpty {
                source,
                coalesced: true,
            }
        }
        QuotaPollOutcome::Unavailable {
            reason, terminal, ..
        } => QuotaPollOutcome::Unavailable {
            reason,
            terminal,
            coalesced: true,
        },
        QuotaPollOutcome::Disabled => QuotaPollOutcome::Disabled,
    };
    report
}
