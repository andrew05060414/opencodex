//! Circuit breaker state machine, stream-end settlement, RAII probe drop-guard,
//! generation fencing, and unknown-field-preserving persistence.
//!
//! Mirrors `native/ocx-core-wasm/src/circuit_breaker.rs`:
//! `Closed -> 5 consecutive failures -> Open (30s) -> HalfOpen (1 probe) -> 2 successes -> Closed`.
//! - HTTP 429 (and 402) is cooldown, NOT health failure.
//! - Success is recorded at stream END, not stream start.
//! - Dropping an unsettled guard (cancel/disconnect) returns the half-open probe slot.
//! - Stale generation completions are ignored.
//! - Unknown JSON fields are preserved on disk and `half_open_in_flight` resets to 0 on restore.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::file_store::{atomic_write_private_file, read_bounded_regular_file};

pub const DEFAULT_FAILURE_THRESHOLD: u32 = 5;
pub const DEFAULT_SUCCESS_THRESHOLD: u32 = 2;
pub const DEFAULT_OPEN_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_HALF_OPEN_MAX_PROBES: u32 = 1;
pub const MAX_SAFE_JS_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_CIRCUIT_FILE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    #[default]
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerConfig {
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
    #[serde(default = "default_success_threshold")]
    pub success_threshold: u32,
    #[serde(default = "default_open_timeout_ms")]
    pub open_timeout_ms: u64,
    #[serde(default = "default_half_open_max_probes")]
    pub half_open_max_probes: u32,
}

fn default_failure_threshold() -> u32 {
    DEFAULT_FAILURE_THRESHOLD
}
fn default_success_threshold() -> u32 {
    DEFAULT_SUCCESS_THRESHOLD
}
fn default_open_timeout_ms() -> u64 {
    DEFAULT_OPEN_TIMEOUT_MS
}
fn default_half_open_max_probes() -> u32 {
    DEFAULT_HALF_OPEN_MAX_PROBES
}
fn default_generation() -> u64 {
    1
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: DEFAULT_FAILURE_THRESHOLD,
            success_threshold: DEFAULT_SUCCESS_THRESHOLD,
            open_timeout_ms: DEFAULT_OPEN_TIMEOUT_MS,
            half_open_max_probes: DEFAULT_HALF_OPEN_MAX_PROBES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerSnapshot {
    #[serde(default)]
    pub state: CircuitState,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub half_open_successes: u32,
    #[serde(default)]
    pub half_open_in_flight: u32,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_at_ms: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for CircuitBreakerSnapshot {
    fn default() -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            half_open_successes: 0,
            half_open_in_flight: 0,
            generation: 1,
            opened_at_ms: None,
            open_until_ms: None,
            last_transition_at_ms: None,
            extra: BTreeMap::new(),
        }
    }
}

/// On-disk form omitting `half_open_in_flight` while preserving unknown JSON fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedCircuitBreakerSnapshot {
    #[serde(default)]
    pub state: CircuitState,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub half_open_successes: u32,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_at_ms: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl From<&CircuitBreakerSnapshot> for PersistedCircuitBreakerSnapshot {
    fn from(snap: &CircuitBreakerSnapshot) -> Self {
        let mut extra = snap.extra.clone();
        extra.remove("halfOpenInFlight");
        Self {
            state: snap.state,
            consecutive_failures: snap.consecutive_failures,
            half_open_successes: snap.half_open_successes,
            generation: snap.generation,
            opened_at_ms: snap.opened_at_ms,
            open_until_ms: snap.open_until_ms,
            last_transition_at_ms: snap.last_transition_at_ms,
            extra,
        }
    }
}

impl From<PersistedCircuitBreakerSnapshot> for CircuitBreakerSnapshot {
    fn from(mut stored: PersistedCircuitBreakerSnapshot) -> Self {
        stored.extra.remove("halfOpenInFlight");
        Self {
            state: stored.state,
            consecutive_failures: stored.consecutive_failures,
            half_open_successes: stored.half_open_successes,
            half_open_in_flight: 0,
            generation: stored.generation.clamp(1, MAX_SAFE_JS_INTEGER),
            opened_at_ms: stored.opened_at_ms.map(|t| t.min(MAX_SAFE_JS_INTEGER)),
            open_until_ms: stored.open_until_ms.map(|t| t.min(MAX_SAFE_JS_INTEGER)),
            last_transition_at_ms: stored
                .last_transition_at_ms
                .map(|t| t.min(MAX_SAFE_JS_INTEGER)),
            extra: stored.extra,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitOutcome {
    Success,
    Failure,
    ProbeCancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitHttpClassification {
    HealthSuccess,
    HealthFailure,
    /// HTTP 429/402 is a cooldown signal, NEVER a circuit health failure.
    RateLimitCooldown,
    CallerOrNeutral,
}

pub fn classify_http_status_for_circuit(status: u16) -> CircuitHttpClassification {
    match status {
        200..=299 => CircuitHttpClassification::HealthSuccess,
        429 | 402 => CircuitHttpClassification::RateLimitCooldown,
        500..=599 => CircuitHttpClassification::HealthFailure,
        _ => CircuitHttpClassification::CallerOrNeutral,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitRejectionReason {
    OpenCooldown { retry_at_ms: Option<u64> },
    HalfOpenProbeLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CircuitAvailability {
    pub available: bool,
    pub effective_state: CircuitState,
    pub retry_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitTransitionResult {
    pub transitioned: bool,
    pub stale: bool,
    pub previous_state: CircuitState,
    pub current_state: CircuitState,
}

fn next_generation(current: u64) -> u64 {
    if current >= MAX_SAFE_JS_INTEGER {
        1
    } else {
        current + 1
    }
}

fn bounded_add_ms(now_ms: u64, delta_ms: u64) -> u64 {
    now_ms.saturating_add(delta_ms).min(MAX_SAFE_JS_INTEGER)
}

pub fn peek_availability(
    snapshot: &CircuitBreakerSnapshot,
    config: &CircuitBreakerConfig,
    now_ms: u64,
) -> CircuitAvailability {
    match snapshot.state {
        CircuitState::Closed => CircuitAvailability {
            available: true,
            effective_state: CircuitState::Closed,
            retry_at_ms: None,
        },
        CircuitState::Open => {
            if snapshot.open_until_ms.is_none_or(|until| now_ms >= until) {
                CircuitAvailability {
                    available: true,
                    effective_state: CircuitState::HalfOpen,
                    retry_at_ms: None,
                }
            } else {
                CircuitAvailability {
                    available: false,
                    effective_state: CircuitState::Open,
                    retry_at_ms: snapshot.open_until_ms,
                }
            }
        }
        CircuitState::HalfOpen => CircuitAvailability {
            available: snapshot.half_open_in_flight < config.half_open_max_probes,
            effective_state: CircuitState::HalfOpen,
            retry_at_ms: None,
        },
    }
}

fn apply_outcome(
    snapshot: &mut CircuitBreakerSnapshot,
    config: &CircuitBreakerConfig,
    outcome: CircuitOutcome,
    now_ms: u64,
    generation: Option<u64>,
) -> CircuitTransitionResult {
    let previous_state = snapshot.state;
    if let Some(gen_id) = generation
        && gen_id != snapshot.generation
    {
        return CircuitTransitionResult {
            transitioned: false,
            stale: true,
            previous_state,
            current_state: previous_state,
        };
    }
    if previous_state == CircuitState::HalfOpen && snapshot.half_open_in_flight == 0 {
        return CircuitTransitionResult {
            transitioned: false,
            stale: true,
            previous_state,
            current_state: previous_state,
        };
    }
    match (previous_state, outcome) {
        (CircuitState::Closed, CircuitOutcome::Success) => {
            snapshot.consecutive_failures = 0;
        }
        (CircuitState::Closed, CircuitOutcome::Failure) => {
            snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
            if snapshot.consecutive_failures >= config.failure_threshold {
                open_circuit(snapshot, config, now_ms);
            }
        }
        (CircuitState::Closed, CircuitOutcome::ProbeCancelled) => {}
        (CircuitState::HalfOpen, CircuitOutcome::Success) => {
            snapshot.half_open_in_flight = snapshot.half_open_in_flight.saturating_sub(1);
            snapshot.half_open_successes = snapshot.half_open_successes.saturating_add(1);
            if snapshot.half_open_successes >= config.success_threshold {
                snapshot.state = CircuitState::Closed;
                snapshot.generation = next_generation(snapshot.generation);
                snapshot.consecutive_failures = 0;
                snapshot.half_open_successes = 0;
                snapshot.half_open_in_flight = 0;
                snapshot.opened_at_ms = None;
                snapshot.open_until_ms = None;
                snapshot.last_transition_at_ms = Some(now_ms);
            }
        }
        (CircuitState::HalfOpen, CircuitOutcome::Failure) => {
            snapshot.half_open_in_flight = snapshot.half_open_in_flight.saturating_sub(1);
            open_circuit(snapshot, config, now_ms);
        }
        (CircuitState::HalfOpen, CircuitOutcome::ProbeCancelled) => {
            snapshot.half_open_in_flight = snapshot.half_open_in_flight.saturating_sub(1);
        }
        (CircuitState::Open, _) => {}
    }
    CircuitTransitionResult {
        transitioned: snapshot.state != previous_state,
        stale: false,
        previous_state,
        current_state: snapshot.state,
    }
}

fn open_circuit(snap: &mut CircuitBreakerSnapshot, config: &CircuitBreakerConfig, now_ms: u64) {
    snap.state = CircuitState::Open;
    snap.generation = next_generation(snap.generation);
    snap.half_open_successes = 0;
    snap.half_open_in_flight = 0;
    snap.opened_at_ms = Some(now_ms);
    snap.open_until_ms = Some(bounded_add_ms(now_ms, config.open_timeout_ms));
    snap.last_transition_at_ms = Some(now_ms);
}

#[derive(Debug, Default)]
struct RegistryInner {
    config: CircuitBreakerConfig,
    breakers: BTreeMap<String, CircuitBreakerSnapshot>,
    file_extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedBreakerStore {
    version: u32,
    #[serde(default)]
    breakers: BTreeMap<String, PersistedCircuitBreakerSnapshot>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

/// Thread-safe circuit breaker registry with RAII probe drop-guards and unknown-field persistence.
#[derive(Debug, Clone)]
pub struct CircuitBreakerRegistry {
    inner: Arc<Mutex<RegistryInner>>,
}

impl Default for CircuitBreakerRegistry {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

impl CircuitBreakerRegistry {
    pub fn new(config: CircuitBreakerConfig) -> Self {
        let sanitized = CircuitBreakerConfig {
            failure_threshold: config.failure_threshold.max(1),
            success_threshold: config.success_threshold.max(1),
            open_timeout_ms: config.open_timeout_ms.clamp(1, MAX_SAFE_JS_INTEGER),
            half_open_max_probes: config.half_open_max_probes.max(1),
        };
        Self {
            inner: Arc::new(Mutex::new(RegistryInner {
                config: sanitized,
                breakers: BTreeMap::new(),
                file_extra: BTreeMap::new(),
            })),
        }
    }

    pub fn snapshot(&self, key: &str) -> CircuitBreakerSnapshot {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.breakers.get(key).cloned().unwrap_or_default()
    }

    pub fn peek(&self, key: &str, now_ms: u64) -> CircuitAvailability {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let snap = guard.breakers.get(key);
        match snap {
            Some(s) => peek_availability(s, &guard.config, now_ms),
            None => CircuitAvailability {
                available: true,
                effective_state: CircuitState::Closed,
                retry_at_ms: None,
            },
        }
    }

    /// Admit one request/stream attempt. Returns an RAII guard whose `Drop` automatically
    /// returns any half-open probe slot on cancel.
    pub fn try_admit(
        &self,
        key: &str,
        now_ms: u64,
    ) -> Result<CircuitStreamGuard, CircuitRejectionReason> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let config = guard.config;
        let entry = guard.breakers.entry(key.to_owned()).or_default();
        match entry.state {
            CircuitState::Closed => Ok(self.new_guard(key, entry.generation, false)),
            CircuitState::Open => {
                if entry.open_until_ms.is_none_or(|until| now_ms >= until) {
                    entry.state = CircuitState::HalfOpen;
                    entry.generation = next_generation(entry.generation);
                    entry.half_open_successes = 0;
                    entry.half_open_in_flight = 1;
                    entry.last_transition_at_ms = Some(now_ms);
                    Ok(self.new_guard(key, entry.generation, true))
                } else {
                    Err(CircuitRejectionReason::OpenCooldown {
                        retry_at_ms: entry.open_until_ms,
                    })
                }
            }
            CircuitState::HalfOpen => {
                if entry.half_open_in_flight < config.half_open_max_probes {
                    entry.half_open_in_flight += 1;
                    Ok(self.new_guard(key, entry.generation, true))
                } else {
                    Err(CircuitRejectionReason::HalfOpenProbeLimit)
                }
            }
        }
    }

    fn new_guard(&self, key: &str, generation: u64, is_probe: bool) -> CircuitStreamGuard {
        CircuitStreamGuard {
            inner: Arc::clone(&self.inner),
            key: key.to_owned(),
            generation,
            is_probe,
            stream_started: false,
            settled: false,
        }
    }

    pub fn record_outcome(
        &self,
        key: &str,
        outcome: CircuitOutcome,
        now_ms: u64,
        generation: Option<u64>,
    ) -> CircuitTransitionResult {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let config = guard.config;
        let entry = guard.breakers.entry(key.to_owned()).or_default();
        apply_outcome(entry, &config, outcome, now_ms, generation)
    }

    pub fn save_to_path(&self, path: &Path) -> io::Result<()> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let breakers = guard
            .breakers
            .iter()
            .map(|(k, v)| (k.clone(), PersistedCircuitBreakerSnapshot::from(v)))
            .collect();
        let file = PersistedBreakerStore {
            version: 1,
            breakers,
            extra: guard.file_extra.clone(),
        };
        let encoded =
            serde_json::to_vec(&file).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private_file(path, &encoded)
    }

    pub fn load_from_path(&self, path: &Path) -> io::Result<usize> {
        let bytes = match read_bounded_regular_file(path, MAX_CIRCUIT_FILE_BYTES) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let parsed: PersistedBreakerStore = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.version != 1 {
            return Ok(0);
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.file_extra = parsed.extra;
        guard.breakers.clear();
        for (k, v) in parsed.breakers {
            guard.breakers.insert(k, CircuitBreakerSnapshot::from(v));
        }
        Ok(guard.breakers.len())
    }
}

/// RAII guard for one admitted request/stream.
/// - `mark_stream_started` does NOT record circuit success (success is recorded at stream END).
/// - Dropping without settling returns the half-open probe slot cleanly.
#[derive(Debug)]
pub struct CircuitStreamGuard {
    inner: Arc<Mutex<RegistryInner>>,
    key: String,
    generation: u64,
    is_probe: bool,
    stream_started: bool,
    settled: bool,
}

impl CircuitStreamGuard {
    pub fn is_probe(&self) -> bool {
        self.is_probe
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn stream_started(&self) -> bool {
        self.stream_started
    }

    /// Marks stream headers received without counting success (breaker settles only at stream end).
    pub fn mark_stream_started(&mut self) {
        self.stream_started = true;
    }

    /// Record final HTTP status at stream end. HTTP 429/402 is cooldown, never health failure.
    pub fn finish_http_status(self, status: u16, now_ms: u64) -> CircuitTransitionResult {
        match classify_http_status_for_circuit(status) {
            CircuitHttpClassification::HealthSuccess => self.finish_stream_success(now_ms),
            CircuitHttpClassification::HealthFailure => self.finish_stream_failure(now_ms),
            CircuitHttpClassification::RateLimitCooldown
            | CircuitHttpClassification::CallerOrNeutral => self.finish_non_health_outcome(now_ms),
        }
    }

    pub fn finish_stream_success(mut self, now_ms: u64) -> CircuitTransitionResult {
        self.settled = true;
        self.apply(CircuitOutcome::Success, now_ms)
    }

    pub fn finish_stream_failure(mut self, now_ms: u64) -> CircuitTransitionResult {
        self.settled = true;
        self.apply(CircuitOutcome::Failure, now_ms)
    }

    /// Settles 429 / 402 / 4xx outcomes: never increments failures; releases half-open probe slot.
    pub fn finish_non_health_outcome(mut self, now_ms: u64) -> CircuitTransitionResult {
        self.settled = true;
        self.apply(CircuitOutcome::ProbeCancelled, now_ms)
    }

    fn apply(&self, outcome: CircuitOutcome, now_ms: u64) -> CircuitTransitionResult {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let config = guard.config;
        let entry = guard.breakers.entry(self.key.clone()).or_default();
        apply_outcome(entry, &config, outcome, now_ms, Some(self.generation))
    }
}

impl Drop for CircuitStreamGuard {
    fn drop(&mut self) {
        if self.settled || !self.is_probe {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let config = guard.config;
        if let Some(entry) = guard.breakers.get_mut(&self.key) {
            let _ = apply_outcome(
                entry,
                &config,
                CircuitOutcome::ProbeCancelled,
                0,
                Some(self.generation),
            );
        }
    }
}
