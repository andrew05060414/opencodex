pub mod executor;
pub mod jev;
pub mod jev_pin;
pub mod jev_pure;
pub mod jev_quota;
pub mod jev_state;
pub mod pin;
pub mod preflight;
mod preflight_classify;
pub mod required_tool;
pub mod store;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Clock source for deterministic preflight hold timers, cooldowns, and pins.
pub trait Clock: Send + Sync {
    /// Wall-clock milliseconds since UNIX_EPOCH.
    fn now_epoch_ms(&self) -> u64;
    /// Monotonic milliseconds for elapsed-duration windows.
    fn now_mono_ms(&self) -> u64;
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_epoch_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0)
    }

    fn now_mono_ms(&self) -> u64 {
        self.now_epoch_ms()
    }
}

/// Thread-safe injectable deterministic clock for testing boundary timings.
#[derive(Debug)]
pub struct ManualClock {
    epoch_ms: AtomicU64,
    mono_ms: AtomicU64,
}

impl ManualClock {
    pub fn new(initial_epoch_ms: u64) -> Self {
        Self {
            epoch_ms: AtomicU64::new(initial_epoch_ms),
            mono_ms: AtomicU64::new(0),
        }
    }

    pub fn advance_ms(&self, delta_ms: u64) {
        self.epoch_ms.fetch_add(delta_ms, Ordering::SeqCst);
        self.mono_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    pub fn set_epoch_ms(&self, epoch_ms: u64) {
        self.epoch_ms.store(epoch_ms, Ordering::SeqCst);
    }

    pub fn set_mono_ms(&self, mono_ms: u64) {
        self.mono_ms.store(mono_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_epoch_ms(&self) -> u64 {
        self.epoch_ms.load(Ordering::SeqCst)
    }

    fn now_mono_ms(&self) -> u64 {
        self.mono_ms.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderBilling {
    Local,
    Subscription,
    Consent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboTargetSpec {
    pub provider: String,
    pub model: String,
    pub billing: ProviderBilling,
    pub metered: bool,
    pub disabled: bool,
    pub reasoning_efforts: Vec<String>,
    pub model_profile: Option<String>,
    pub cost_tier: Option<jev_pure::JevCostTier>,
    pub route_identity: Option<String>,
}

impl ComboTargetSpec {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            billing: ProviderBilling::Subscription,
            metered: false,
            disabled: false,
            reasoning_efforts: Vec::new(),
            model_profile: None,
            cost_tier: None,
            route_identity: None,
        }
    }

    pub fn with_route_identity(mut self, identity: impl Into<String>) -> Self {
        self.route_identity = Some(identity.into());
        self
    }

    pub fn target_key(&self) -> String {
        target_key(&self.provider, &self.model)
    }

    pub fn requires_paid_consent(&self) -> bool {
        self.metered || matches!(self.billing, ProviderBilling::Consent)
    }
}

pub fn target_key(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRecord {
    pub ordinal: usize,
    pub target_key: String,
    pub send_class: ocx_protocol::SendClass,
    pub status: u16,
    pub error_code: Option<String>,
    pub committed_output: bool,
    pub bytes_emitted: usize,
}

#[derive(Debug, Default)]
pub struct ComboDispatchLedger {
    turn_dispatches: AtomicU64,
    judgment_dispatches: AtomicU64,
    paid_dispatches: AtomicU64,
    pub records: Vec<DispatchRecord>,
    pub first_output_committed: bool,
    pub total_emitted_bytes: usize,
}

impl ComboDispatchLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_judgment_dispatch(&self) -> u64 {
        self.judgment_dispatches.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn turn_dispatch_count(&self) -> u64 {
        self.turn_dispatches.load(Ordering::SeqCst)
    }

    pub fn judgment_dispatch_count(&self) -> u64 {
        self.judgment_dispatches.load(Ordering::SeqCst)
    }

    pub fn paid_dispatch_count(&self) -> u64 {
        self.paid_dispatches.load(Ordering::SeqCst)
    }

    pub(crate) fn record_failed(
        &mut self,
        ordinal: usize,
        target_key: String,
        send_class: ocx_protocol::SendClass,
        status: u16,
        code: &str,
    ) {
        self.records.push(DispatchRecord {
            ordinal,
            target_key,
            send_class,
            status,
            error_code: Some(code.to_owned()),
            committed_output: false,
            bytes_emitted: 0,
        });
    }

    pub(crate) fn note_turn_dispatch(&self, paid: bool) {
        self.turn_dispatches.fetch_add(1, Ordering::SeqCst);
        if paid {
            self.paid_dispatches.fetch_add(1, Ordering::SeqCst);
        }
    }
}
