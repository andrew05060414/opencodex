//! Process-local JEV session affinity pin store matching `src/server/responses/jev-session-pin.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::Clock;
use super::jev_pure::{
    JEV_SESSION_PIN_TTL_MAX_MS, JEV_SESSION_PIN_TTL_MIN_MS, JevCandidate, JevDecisionBackend,
    JevGate, JevQuotaTier,
};

pub const JEV_SESSION_PIN_CAPACITY: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JevSessionPinReason {
    Session,
    Expired,
    ConfigChanged,
    TargetUnavailable,
    EffortUnavailable,
    QuotaNearlyExhausted,
    SessionEffort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JevSessionPinConfig {
    pub ttl_ms: u64,
    pub per_turn_effort: bool,
}

impl JevSessionPinConfig {
    pub fn validated(ttl_ms: u64, per_turn_effort: bool) -> Option<Self> {
        if !(JEV_SESSION_PIN_TTL_MIN_MS..=JEV_SESSION_PIN_TTL_MAX_MS).contains(&ttl_ms) {
            return None;
        }
        Some(Self {
            ttl_ms,
            per_turn_effort,
        })
    }
}

#[derive(Debug, Clone)]
struct PinEntry {
    target_key: String,
    effort: Option<String>,
    backend: JevDecisionBackend,
    at_ms: u64,
    generation: u64,
}

#[derive(Default)]
struct PinStoreInner {
    pins: HashMap<String, PinEntry>,
    pin_order: VecDeque<String>,
    failure_fences: HashMap<String, u64>,
    fence_order: VecDeque<String>,
    failure_seq: u64,
    fence_evicted_at: u64,
    config_generation: u64,
}

impl PinStoreInner {
    fn remove_pin(&mut self, key: &str) {
        self.pins.remove(key);
        self.pin_order.retain(|k| k != key);
    }

    fn write_pin(&mut self, key: String, entry: PinEntry) {
        self.remove_pin(&key);
        self.pins.insert(key.clone(), entry);
        self.pin_order.push_back(key);
        while self.pins.len() > JEV_SESSION_PIN_CAPACITY {
            if let Some(oldest) = self.pin_order.pop_front() {
                self.pins.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn record_failure_fence(&mut self, key: String) {
        self.failure_seq = self.failure_seq.saturating_add(1);
        let seq = self.failure_seq;
        self.failure_fences.remove(&key);
        self.fence_order.retain(|k| k != &key);
        self.failure_fences.insert(key.clone(), seq);
        self.fence_order.push_back(key);
        while self.failure_fences.len() > JEV_SESSION_PIN_CAPACITY {
            if let Some(oldest) = self.fence_order.pop_front() {
                self.failure_fences.remove(&oldest);
                self.fence_evicted_at = self.failure_seq;
            } else {
                break;
            }
        }
    }
}

pub struct JevSessionPinStore {
    clock: Arc<dyn Clock>,
    inner: Mutex<PinStoreInner>,
}

#[derive(Debug, Clone)]
pub struct PinStartSnapshot {
    pub key: String,
    pub writer_generation: u64,
    pub fence_at_start: u64,
    pub failure_seq_at_start: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PinReuseOutcome {
    Hit {
        target_key: String,
        effort: Option<String>,
        backend: JevDecisionBackend,
    },
    Released(JevSessionPinReason),
    Miss,
}

impl JevSessionPinStore {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            inner: Mutex::new(PinStoreInner::default()),
        }
    }

    pub fn advance_config_generation(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.config_generation = inner.config_generation.saturating_add(1);
        inner.config_generation
    }

    pub fn snapshot_for_request(
        &self,
        caller_ns: &str,
        combo_id: &str,
        lane: &str,
    ) -> PinStartSnapshot {
        let key = format!("{caller_ns}\0{combo_id}\0{lane}");
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        PinStartSnapshot {
            writer_generation: inner.config_generation,
            fence_at_start: inner.failure_fences.get(&key).copied().unwrap_or(0),
            failure_seq_at_start: inner.failure_seq,
            key,
        }
    }

    pub fn try_reuse(
        &self,
        snapshot: &PinStartSnapshot,
        pin_cfg: JevSessionPinConfig,
        candidates: &[JevCandidate],
    ) -> PinReuseOutcome {
        let now = self.clock.now_epoch_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = inner.pins.get(&snapshot.key).cloned() else {
            return PinReuseOutcome::Miss;
        };
        if entry.generation != inner.config_generation {
            inner.remove_pin(&snapshot.key);
            return PinReuseOutcome::Released(JevSessionPinReason::ConfigChanged);
        }
        if now < entry.at_ms || now.saturating_sub(entry.at_ms) >= pin_cfg.ttl_ms {
            inner.remove_pin(&snapshot.key);
            return PinReuseOutcome::Released(JevSessionPinReason::Expired);
        }
        let Some(cand) = candidates.iter().find(|c| c.key == entry.target_key) else {
            inner.remove_pin(&snapshot.key);
            return PinReuseOutcome::Released(JevSessionPinReason::TargetUnavailable);
        };
        if let Some(ref eff) = entry.effort
            && !cand.reasoning_efforts.iter().any(|e| e == eff)
        {
            inner.remove_pin(&snapshot.key);
            return PinReuseOutcome::Released(JevSessionPinReason::EffortUnavailable);
        }
        if cand.quota_tier == Some(JevQuotaTier::NearlyExhausted) {
            inner.remove_pin(&snapshot.key);
            return PinReuseOutcome::Released(JevSessionPinReason::QuotaNearlyExhausted);
        }
        PinReuseOutcome::Hit {
            target_key: entry.target_key,
            effort: entry.effort,
            backend: entry.backend,
        }
    }

    pub fn commit_completion(
        &self,
        snapshot: &PinStartSnapshot,
        completed_target_key: &str,
        gate: JevGate,
        target_key: &str,
        effort: Option<String>,
        backend: JevDecisionBackend,
    ) {
        if gate != JevGate::Apply || target_key != completed_target_key {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if snapshot.writer_generation != inner.config_generation {
            return;
        }
        let current_fence = inner.failure_fences.get(&snapshot.key).copied();
        if current_fence.unwrap_or(0) != snapshot.fence_at_start {
            return;
        }
        if current_fence.is_none() && inner.fence_evicted_at > snapshot.failure_seq_at_start {
            return;
        }
        let at_ms = self.clock.now_epoch_ms();
        let generation = snapshot.writer_generation;
        inner.write_pin(
            snapshot.key.clone(),
            PinEntry {
                target_key: target_key.to_owned(),
                effort,
                backend,
                at_ms,
                generation,
            },
        );
    }

    pub fn forget_on_failure(&self, snapshot: &PinStartSnapshot) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.remove_pin(&snapshot.key);
        inner.record_failure_fence(snapshot.key.clone());
    }
}
