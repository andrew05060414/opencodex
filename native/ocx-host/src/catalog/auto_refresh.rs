//! Catalog auto-refresh scheduler (`src/codex/catalog-auto-refresh.ts`).
//!
//! Guarantees:
//! - Zero timers and zero background tasks when disabled or `interval_ms == 0`.
//! - Non-zero cadence clamps to `CATALOG_AUTO_REFRESH_MIN_INTERVAL_MS` (15m) unless
//!   an explicit test cadence is requested.
//! - Non-stacking `in_flight` guard and monotonic `generation` fence so stopped or
//!   restarted ticks never publish into a newer generation.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const CATALOG_AUTO_REFRESH_DEFAULT_INTERVAL_MS: u64 = 60 * 60_000;
pub const CATALOG_AUTO_REFRESH_MIN_INTERVAL_MS: u64 = 15 * 60_000;
pub const CATALOG_AUTO_REFRESH_INITIAL_DELAY_MS: u64 = 3 * 60_000;
pub const CATALOG_AUTO_REFRESH_TICK_DEADLINE_MS: u64 = 1_000;

pub type AutoRefreshTickFn =
    Arc<dyn Fn(u64) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogAutoRefreshConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub initial_delay_ms: u64,
    /// When `true`, enforces the 15-minute production floor; set `false` only in unit tests.
    pub enforce_min_interval: bool,
}

impl Default for CatalogAutoRefreshConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_ms: CATALOG_AUTO_REFRESH_DEFAULT_INTERVAL_MS,
            initial_delay_ms: CATALOG_AUTO_REFRESH_INITIAL_DELAY_MS,
            enforce_min_interval: true,
        }
    }
}

impl CatalogAutoRefreshConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            interval_ms: 0,
            initial_delay_ms: 0,
            enforce_min_interval: true,
        }
    }

    pub fn effective_interval_ms(&self) -> Option<u64> {
        if !self.enabled || self.interval_ms == 0 {
            return None;
        }
        Some(if self.enforce_min_interval {
            self.interval_ms.max(CATALOG_AUTO_REFRESH_MIN_INTERVAL_MS)
        } else {
            self.interval_ms.max(1)
        })
    }
}

struct AutoRefreshShared {
    generation: AtomicU64,
    in_flight: AtomicBool,
    tick_count: AtomicU64,
    live_interval_ms: AtomicU64,
    cadence_notify: Notify,
}

/// Owns the optional background auto-refresh task and its cancellation boundary.
pub struct CatalogAutoRefreshHandle {
    shared: Arc<AutoRefreshShared>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
    on_tick: AutoRefreshTickFn,
    enforce_min_interval: bool,
    stopped: bool,
}

impl CatalogAutoRefreshHandle {
    /// Starts the scheduler only when `config.effective_interval_ms()` is `Some(_)`.
    /// When disabled or `interval_ms == 0`, spawns ZERO tasks and creates ZERO timers.
    pub fn start(config: CatalogAutoRefreshConfig, on_tick: AutoRefreshTickFn) -> Self {
        let shared = Arc::new(AutoRefreshShared {
            generation: AtomicU64::new(1),
            in_flight: AtomicBool::new(false),
            tick_count: AtomicU64::new(0),
            live_interval_ms: AtomicU64::new(0),
            cadence_notify: Notify::new(),
        });
        let cancel = CancellationToken::new();

        let mut handle = Self {
            shared,
            cancel,
            task: None,
            on_tick,
            enforce_min_interval: config.enforce_min_interval,
            stopped: false,
        };
        if let Some(interval_ms) = config.effective_interval_ms() {
            handle.spawn_timer(interval_ms, config.initial_delay_ms);
        }
        handle
    }

    fn spawn_timer(&mut self, interval_ms: u64, initial_delay_ms: u64) {
        self.cancel = CancellationToken::new();
        self.shared
            .live_interval_ms
            .store(interval_ms, Ordering::Release);
        let entry_gen = self.shared.generation.load(Ordering::Acquire);
        let task_shared = Arc::clone(&self.shared);
        let task_cancel = self.cancel.clone();
        let task_tick = Arc::clone(&self.on_tick);

        #[expect(
            clippy::disallowed_methods,
            reason = "CatalogAutoRefreshHandle owns, cancels, and aborts this task on stop/drop"
        )]
        let task = tokio::spawn(async move {
            if initial_delay_ms > 0 {
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(initial_delay_ms)) => {
                        execute_tick(&task_shared, &task_tick, entry_gen).await;
                    }
                }
            }
            loop {
                let period_ms = task_shared.live_interval_ms.load(Ordering::Acquire);
                if period_ms == 0 || task_shared.generation.load(Ordering::Acquire) != entry_gen {
                    return;
                }
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => return,
                    _ = task_shared.cadence_notify.notified() => continue,
                    _ = tokio::time::sleep(Duration::from_millis(period_ms)) => {
                        execute_tick(&task_shared, &task_tick, entry_gen).await;
                    }
                }
            }
        });

        self.task = Some(task);
    }

    pub fn is_running(&self) -> bool {
        !self.stopped && self.task.is_some() && !self.cancel.is_cancelled()
    }

    pub fn live_interval_ms(&self) -> Option<u64> {
        let v = self.shared.live_interval_ms.load(Ordering::Acquire);
        (v > 0 && self.is_running()).then_some(v)
    }

    pub fn tick_count(&self) -> u64 {
        self.shared.tick_count.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Updates cadence without permanently destroying the scheduler: `0` disarms the timer
    /// (zero running timers, dormant), and a later non-zero value re-arms it.
    pub fn update_cadence(&mut self, interval_ms: u64) {
        if self.stopped {
            return;
        }
        if interval_ms == 0 {
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
            self.shared.live_interval_ms.store(0, Ordering::Release);
            self.cancel.cancel();
            if let Some(handle) = self.task.take() {
                handle.abort();
            }
            return;
        }
        let bounded = if self.enforce_min_interval {
            interval_ms.max(CATALOG_AUTO_REFRESH_MIN_INTERVAL_MS)
        } else {
            interval_ms.max(1)
        };
        if !self.is_running() {
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
            self.spawn_timer(bounded, 0);
            return;
        }
        let prev = self.shared.live_interval_ms.swap(bounded, Ordering::AcqRel);
        if prev != bounded {
            self.shared.cadence_notify.notify_waiters();
        }
    }

    /// Runs a single fenced tick immediately (useful for deterministic tests).
    pub async fn run_tick_now(&self) -> bool {
        let current_gen = self.shared.generation.load(Ordering::Acquire);
        execute_tick(&self.shared, &self.on_tick, current_gen).await
    }

    pub fn stop(&mut self) {
        self.stopped = true;
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.shared.live_interval_ms.store(0, Ordering::Release);
        self.cancel.cancel();
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for CatalogAutoRefreshHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn execute_tick(
    shared: &Arc<AutoRefreshShared>,
    on_tick: &AutoRefreshTickFn,
    entry_generation: u64,
) -> bool {
    if shared
        .in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    struct InFlightReset<'a>(&'a AtomicBool);
    impl Drop for InFlightReset<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _reset = InFlightReset(&shared.in_flight);

    if shared.generation.load(Ordering::Acquire) != entry_generation {
        return false;
    }
    shared.tick_count.fetch_add(1, Ordering::AcqRel);
    let result = on_tick(entry_generation).await;
    shared.generation.load(Ordering::Acquire) == entry_generation && result
}
