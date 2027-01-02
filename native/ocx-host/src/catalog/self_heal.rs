//! Codex catalog self-heal gates, rate-limited state machine, and optional timer
//! (`src/codex/catalog-self-heal.ts`).

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use crate::catalog::heal_recovery::{
    CATALOG_HEAL_MAX_BYTES, CatalogObservation, ObservedCatalogContent, RecoveryOutcome,
    observe_catalog_heal_file, recover_corrupted_catalog,
};

pub const CATALOG_HEAL_TICK_MS: u64 = 30_000;
pub const CATALOG_HEAL_RECHECK_MS: u64 = 5 * 60_000;
pub const CATALOG_HEAL_WINDOW_MS: u64 = 60 * 60_000;
pub const CATALOG_HEAL_MAX_ATTEMPTS: usize = 6;
pub const CATALOG_HEAL_MAX_HEALS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSelfHealGate {
    Sibling,
    Exiting,
    Idle,
    RuntimeRecord,
    ConfigUnavailable,
    CodexOff,
    NotOwner,
    Client,
    RecoveryPending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSelfHealGates {
    pub is_sibling: bool,
    pub exiting: bool,
    pub idle: bool,
    pub runtime_owned: bool,
    pub config_available: bool,
    pub codex_enabled: bool,
    pub client_connected: bool,
    pub client_journal_owner: bool,
    pub owns_codex_home: bool,
    pub recovery_pending: bool,
}

impl Default for CatalogSelfHealGates {
    fn default() -> Self {
        Self {
            is_sibling: false,
            exiting: false,
            idle: true,
            runtime_owned: true,
            config_available: true,
            codex_enabled: true,
            client_connected: false,
            client_journal_owner: false,
            owns_codex_home: true,
            recovery_pending: false,
        }
    }
}

/// Evaluates all self-heal preflight gates in the exact TS precedence order.
pub fn evaluate_catalog_self_heal_gates(
    gates: &CatalogSelfHealGates,
) -> Result<(), CatalogSelfHealGate> {
    if gates.is_sibling {
        return Err(CatalogSelfHealGate::Sibling);
    }
    if gates.exiting {
        return Err(CatalogSelfHealGate::Exiting);
    }
    if !gates.idle {
        return Err(CatalogSelfHealGate::Idle);
    }
    if !gates.runtime_owned {
        return Err(CatalogSelfHealGate::RuntimeRecord);
    }
    if !gates.config_available {
        return Err(CatalogSelfHealGate::ConfigUnavailable);
    }
    if !gates.codex_enabled {
        return Err(CatalogSelfHealGate::CodexOff);
    }
    if gates.client_connected || gates.client_journal_owner {
        return Err(CatalogSelfHealGate::Client);
    }
    if !gates.owns_codex_home {
        return Err(CatalogSelfHealGate::NotOwner);
    }
    if gates.recovery_pending {
        return Err(CatalogSelfHealGate::RecoveryPending);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSelfHealRecord {
    pub at_ms: u64,
    pub lost_namespaces: usize,
    pub committed: bool,
}

#[derive(Debug, Clone)]
pub struct CatalogSelfHealConfig {
    pub enabled: bool,
    pub tick_ms: u64,
    pub recheck_ms: u64,
    pub window_ms: u64,
    pub max_attempts: usize,
    pub max_heals: usize,
}

impl Default for CatalogSelfHealConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tick_ms: CATALOG_HEAL_TICK_MS,
            recheck_ms: CATALOG_HEAL_RECHECK_MS,
            window_ms: CATALOG_HEAL_WINDOW_MS,
            max_attempts: CATALOG_HEAL_MAX_ATTEMPTS,
            max_heals: CATALOG_HEAL_MAX_HEALS,
        }
    }
}

/// Rate-limited self-heal state machine (sliding 1-hour window + gate checks).
pub struct CatalogSelfHealState {
    config: CatalogSelfHealConfig,
    baseline_signature: Option<String>,
    baseline_namespaces: BTreeSet<String>,
    pending_lost: Vec<String>,
    recheck_at_ms: u64,
    attempts: VecDeque<u64>,
    heals: VecDeque<u64>,
    last_heal: Option<CatalogSelfHealRecord>,
}

impl CatalogSelfHealState {
    pub fn new(config: CatalogSelfHealConfig) -> Self {
        Self {
            config,
            baseline_signature: None,
            baseline_namespaces: BTreeSet::new(),
            pending_lost: Vec::new(),
            recheck_at_ms: 0,
            attempts: VecDeque::new(),
            heals: VecDeque::new(),
            last_heal: None,
        }
    }

    pub fn last_heal(&self) -> Option<&CatalogSelfHealRecord> {
        self.last_heal.as_ref()
    }

    fn cap_retry_at(&mut self, now_ms: u64) -> u64 {
        while self
            .attempts
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) >= self.config.window_ms)
        {
            self.attempts.pop_front();
        }
        while self
            .heals
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) >= self.config.window_ms)
        {
            self.heals.pop_front();
        }
        let attempt_cap = if self.attempts.len() >= self.config.max_attempts {
            self.attempts
                .front()
                .map_or(0, |&t| t.saturating_add(self.config.window_ms))
        } else {
            0
        };
        let heal_cap = if self.heals.len() >= self.config.max_heals {
            self.heals
                .front()
                .map_or(0, |&t| t.saturating_add(self.config.window_ms))
        } else {
            0
        };
        attempt_cap.max(heal_cap)
    }

    /// Evaluates one observation tick against gates and rate limits, calling `converge`
    /// only when routed namespaces were lost (or file was corrupted) and all gates pass.
    pub fn tick<F>(
        &mut self,
        catalog_path: &Path,
        gates: &CatalogSelfHealGates,
        enabled_namespaces: &BTreeSet<String>,
        now_ms: u64,
        converge: F,
    ) -> Option<CatalogSelfHealRecord>
    where
        F: FnOnce(&[String]) -> bool,
    {
        if !self.config.enabled || now_ms < self.recheck_at_ms {
            return None;
        }
        let obs = observe_catalog_heal_file(catalog_path, true)?;
        let (sig, seen_namespaces, corrupted) = match obs.content {
            ObservedCatalogContent::Valid {
                routed_namespaces, ..
            } => (obs.signature, routed_namespaces, false),
            ObservedCatalogContent::Corrupted => (obs.signature, BTreeSet::new(), true),
            ObservedCatalogContent::NotRead => return None,
        };

        if self.baseline_signature.is_none() && !corrupted {
            self.baseline_signature = Some(sig);
            self.baseline_namespaces = seen_namespaces;
            return None;
        }

        if !self.pending_lost.is_empty() && !corrupted {
            self.pending_lost.retain(|ns| !seen_namespaces.contains(ns));
            if self.pending_lost.is_empty() {
                self.baseline_signature = Some(sig);
                self.baseline_namespaces = seen_namespaces;
                self.recheck_at_ms = 0;
                return None;
            }
        }

        if self.pending_lost.is_empty() {
            if !corrupted && self.baseline_signature.as_deref() == Some(sig.as_str()) {
                return None;
            }
            let lost: Vec<String> = self
                .baseline_namespaces
                .iter()
                .filter(|ns| !seen_namespaces.contains(*ns))
                .cloned()
                .collect();
            if lost.is_empty() && !corrupted {
                self.baseline_signature = Some(sig);
                self.baseline_namespaces = seen_namespaces;
                return None;
            }
            self.pending_lost = lost;
        }

        if evaluate_catalog_self_heal_gates(gates).is_err() {
            self.recheck_at_ms = now_ms.saturating_add(self.config.recheck_ms);
            return None;
        }

        let lost_enabled: Vec<String> = self
            .pending_lost
            .iter()
            .filter(|ns| enabled_namespaces.contains(*ns))
            .cloned()
            .collect();
        if lost_enabled.is_empty() && !corrupted {
            self.pending_lost.clear();
            self.baseline_signature = Some(sig);
            self.baseline_namespaces = seen_namespaces;
            return None;
        }

        let capped_until = self.cap_retry_at(now_ms);
        if capped_until > now_ms {
            self.recheck_at_ms = capped_until;
            return None;
        }

        self.attempts.push_back(now_ms);
        let committed = converge(&lost_enabled);
        let record = CatalogSelfHealRecord {
            at_ms: now_ms,
            lost_namespaces: lost_enabled.len(),
            committed,
        };
        self.last_heal = Some(record.clone());
        if committed {
            self.heals.push_back(now_ms);
            self.pending_lost.clear();
            self.recheck_at_ms = 0;
            if let Some(refreshed) = observe_catalog_heal_file(catalog_path, true)
                && let ObservedCatalogContent::Valid {
                    routed_namespaces, ..
                } = refreshed.content
            {
                self.baseline_signature = Some(refreshed.signature);
                self.baseline_namespaces = routed_namespaces;
            }
        } else {
            self.recheck_at_ms = now_ms.saturating_add(self.config.recheck_ms);
        }
        Some(record)
    }
}

/// Optional background self-heal handle: starts ZERO timers when `config.enabled == false`.
pub struct CatalogSelfHealHandle {
    cancel: CancellationToken,
    running: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl CatalogSelfHealHandle {
    pub fn start<F>(config: CatalogSelfHealConfig, on_tick: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let cancel = CancellationToken::new();
        let running = Arc::new(AtomicBool::new(false));
        if !config.enabled || config.tick_ms == 0 {
            return Self {
                cancel,
                running,
                task: None,
            };
        }
        running.store(true, Ordering::Release);
        let task_cancel = cancel.clone();
        let task_running = Arc::clone(&running);
        let tick_ms = config.tick_ms.max(1);

        #[expect(
            clippy::disallowed_methods,
            reason = "CatalogSelfHealHandle owns, cancels, and aborts this task on stop/drop"
        )]
        let task = tokio::spawn(async move {
            struct RunningReset(Arc<AtomicBool>);
            impl Drop for RunningReset {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _reset = RunningReset(task_running);
            loop {
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(tick_ms)) => {
                        on_tick();
                    }
                }
            }
        });

        Self {
            cancel,
            running,
            task: Some(task),
        }
    }

    pub fn is_running(&self) -> bool {
        self.task.is_some() && self.running.load(Ordering::Acquire) && !self.cancel.is_cancelled()
    }

    pub fn stop(&mut self) {
        self.cancel.cancel();
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for CatalogSelfHealHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
