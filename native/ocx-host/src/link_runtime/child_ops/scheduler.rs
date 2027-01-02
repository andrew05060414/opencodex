use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use super::super::clock::{LinkClock, TimerDriver};
use super::super::store::{LinkDirection, LinkRecord, LinkStore};
use super::engine::ChildOpsEngine;
use super::{
    CHILD_OPS_MAX_LINK_IDS, ChildItemState, ChildJob, ChildOp, ChildOpRequest, ChildReason,
    ChildRestart, ChildTrigger, DispatchedItem, ItemOutcome, LinkSelectionTarget, LinkWireState,
    SubmitResult,
};

pub const QUIET_PERIOD_MS: u64 = 60_000;
pub const QUIET_MAX_DEFER_MS: u64 = 300_000;
pub const CATALOG_POLL_MS: u64 = 300_000;
pub const BACKOFF_MIN_MS: u64 = 300_000;
pub const BACKOFF_MAX_MS: u64 = 21_600_000;
pub const CATALOG_BACKOFF_KEY: &str = "catalog";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogFanoutPolicy {
    Off,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildCodexRestartPolicy {
    Never,
    AppServerWhenIdle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildOpsPolicy {
    pub catalog_fanout: CatalogFanoutPolicy,
    pub child_codex_restart: ChildCodexRestartPolicy,
}

impl Default for ChildOpsPolicy {
    fn default() -> Self {
        Self {
            catalog_fanout: CatalogFanoutPolicy::Auto,
            child_codex_restart: ChildCodexRestartPolicy::Never,
        }
    }
}

#[derive(Debug, Clone)]
struct BackoffEntry {
    until_ms: Option<i64>,
    delay_ms: u64,
    attempts: u32,
    legacy: bool,
    legacy_at_version: Option<String>,
}

/// Per-(link, key) exponential backoff (5m..=6h) shared by catalog fan-out and update sweeps.
#[derive(Debug, Clone)]
pub struct LinkBackoff {
    grow_on: HashSet<ChildItemState>,
    min_ms: u64,
    max_ms: u64,
    entries: HashMap<(String, String), BackoffEntry>,
    last_attempt: HashMap<String, i64>,
}

impl Default for LinkBackoff {
    fn default() -> Self {
        Self::new(BACKOFF_MIN_MS, BACKOFF_MAX_MS)
    }
}

impl LinkBackoff {
    pub fn new(min_ms: u64, max_ms: u64) -> Self {
        let min_ms = min_ms.max(1);
        let max_ms = max_ms.max(min_ms);
        let grow_on = HashSet::from([
            ChildItemState::Failed,
            ChildItemState::Offline,
            ChildItemState::Uncertain,
            ChildItemState::Refused,
            ChildItemState::Unsupported,
        ]);
        Self {
            grow_on,
            min_ms,
            max_ms,
            entries: HashMap::new(),
            last_attempt: HashMap::new(),
        }
    }

    pub fn blocked(
        &self,
        link_id: &str,
        key: &str,
        now_ms: i64,
        peer_version: Option<&str>,
    ) -> bool {
        let Some(entry) = self.entries.get(&(link_id.to_owned(), key.to_owned())) else {
            return false;
        };
        if entry.legacy {
            return match entry.legacy_at_version.as_deref() {
                Some(recorded) => peer_version.is_none_or(|v| v == recorded),
                None => peer_version.is_none() && entry.until_ms.is_none_or(|u| now_ms < u),
            };
        }
        entry.until_ms.is_some_and(|until| now_ms < until)
    }

    pub fn record(
        &mut self,
        link_id: &str,
        key: &str,
        state: ChildItemState,
        reason: Option<ChildReason>,
        now_ms: i64,
        peer_version: Option<&str>,
    ) {
        self.last_attempt.insert(link_id.to_owned(), now_ms);
        let map_key = (link_id.to_owned(), key.to_owned());
        if matches!(state, ChildItemState::Succeeded | ChildItemState::UpToDate) {
            self.entries.remove(&map_key);
            return;
        }
        let previous = self.entries.get(&map_key);
        let attempts = previous.map_or(1, |p| p.attempts.saturating_add(1));

        if state == ChildItemState::OwnerAction
            && reason == Some(ChildReason::ChildOcxLacksExpectLink)
        {
            let until_ms = if peer_version.is_none() {
                Some(now_ms.saturating_add(i64::try_from(self.max_ms).unwrap_or(i64::MAX)))
            } else {
                None
            };
            self.entries.insert(
                map_key,
                BackoffEntry {
                    until_ms,
                    delay_ms: self.max_ms,
                    attempts,
                    legacy: true,
                    legacy_at_version: peer_version.map(ToOwned::to_owned),
                },
            );
            return;
        }

        if !self.grow_on.contains(&state) {
            self.entries.insert(
                map_key,
                BackoffEntry {
                    until_ms: Some(now_ms),
                    delay_ms: previous.map_or(0, |p| p.delay_ms),
                    attempts,
                    legacy: false,
                    legacy_at_version: None,
                },
            );
            return;
        }

        let delay_ms = match previous {
            Some(p) if p.delay_ms > 0 => p.delay_ms.saturating_mul(2).min(self.max_ms),
            _ => self.min_ms,
        };
        let until_ms = now_ms.saturating_add(i64::try_from(delay_ms).unwrap_or(i64::MAX));
        self.entries.insert(
            map_key,
            BackoffEntry {
                until_ms: Some(until_ms),
                delay_ms,
                attempts,
                legacy: false,
                legacy_at_version: None,
            },
        );
    }

    pub fn current_delay_ms(&self, link_id: &str, key: &str) -> Option<u64> {
        self.entries
            .get(&(link_id.to_owned(), key.to_owned()))
            .map(|e| e.delay_ms)
    }

    pub fn attempts(&self, link_id: &str, key: &str) -> u32 {
        self.entries
            .get(&(link_id.to_owned(), key.to_owned()))
            .map_or(0, |e| e.attempts)
    }

    pub fn last_attempt_at(&self, link_id: &str) -> Option<i64> {
        self.last_attempt.get(link_id).copied()
    }
}

pub trait SchedulerContext {
    fn policy(&self) -> ChildOpsPolicy;
    fn is_client_runtime(&self) -> bool;
    fn catalog_etag(&self) -> Option<String>;
    fn synced_etag(&self, link_id: &str) -> Option<String>;
    fn home_settings_digest(&self) -> Option<String>;
    fn child_settings_digest(&self, link_id: &str) -> Option<String>;
    fn peer_version(&self, link_id: &str) -> Option<String>;
    fn wire_state(&self, link_id: &str) -> Option<LinkWireState>;
    fn is_link_idle(&self, link_id: &str) -> bool;
    fn link_store(&self) -> LinkStore;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerPassResult {
    pub submitted_jobs: Vec<ChildJob>,
}

/// Automatic catalog fan-out scheduler driven by an injectable `LinkClock` and `TimerDriver`.
pub struct ChildOpsScheduler<T: TimerDriver> {
    clock: Arc<dyn LinkClock>,
    timer: T,
    backoff: LinkBackoff,
    stopped: bool,
    running: bool,
    rerun_requested: bool,
    quiet_timer: Option<u64>,
    poll_timer: Option<u64>,
    first_change_at_ms: Option<u64>,
}

impl<T: TimerDriver> ChildOpsScheduler<T> {
    pub fn new(clock: Arc<dyn LinkClock>, timer: T) -> Self {
        Self {
            clock,
            timer,
            backoff: LinkBackoff::default(),
            stopped: true,
            running: false,
            rerun_requested: false,
            quiet_timer: None,
            poll_timer: None,
            first_change_at_ms: None,
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn timer(&self) -> &T {
        &self.timer
    }

    pub fn backoff(&self) -> &LinkBackoff {
        &self.backoff
    }

    pub fn backoff_mut(&mut self) -> &mut LinkBackoff {
        &mut self.backoff
    }

    pub fn start(&mut self) {
        if !self.stopped {
            return;
        }
        self.stopped = false;
        self.poll_timer = Some(self.timer.arm(CATALOG_POLL_MS));
        self.notify_catalog_changed();
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some(handle) = self.quiet_timer.take() {
            self.timer.disarm(handle);
        }
        if let Some(handle) = self.poll_timer.take() {
            self.timer.disarm(handle);
        }
        self.first_change_at_ms = None;
        self.rerun_requested = false;
    }

    /// Arms or re-arms the 60s quiet-period debounce timer, capped at 300s from the first change.
    pub fn notify_catalog_changed(&mut self) -> Option<u64> {
        if self.stopped {
            return None;
        }
        let now_mono = self.clock.monotonic_ms();
        let first = *self.first_change_at_ms.get_or_insert(now_mono);
        if let Some(handle) = self.quiet_timer.take() {
            self.timer.disarm(handle);
        }
        let max_deadline = first.saturating_add(QUIET_MAX_DEFER_MS);
        let remaining_cap = max_deadline.saturating_sub(now_mono);
        let wait_ms = QUIET_PERIOD_MS.min(remaining_cap);
        let handle = self.timer.arm(wait_ms);
        self.quiet_timer = Some(handle);
        Some(wait_ms)
    }

    pub fn on_quiet_fire<C: SchedulerContext>(
        &mut self,
        ctx: &C,
        engine: &mut ChildOpsEngine,
    ) -> SchedulerPassResult {
        if let Some(handle) = self.quiet_timer.take() {
            self.timer.disarm(handle);
        }
        self.first_change_at_ms = None;
        self.evaluate(ctx, engine)
    }

    pub fn on_poll_tick<C: SchedulerContext>(
        &mut self,
        catalog_changed: bool,
        ctx: &C,
        engine: &mut ChildOpsEngine,
    ) -> SchedulerPassResult {
        if self.stopped {
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }
        if catalog_changed {
            self.notify_catalog_changed();
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }
        if self.quiet_timer.is_none() {
            self.evaluate(ctx, engine)
        } else {
            SchedulerPassResult {
                submitted_jobs: Vec::new(),
            }
        }
    }

    /// Evaluates eligible Children and submits auto sync jobs (plain vs. idle-with-restart).
    pub fn evaluate<C: SchedulerContext>(
        &mut self,
        ctx: &C,
        engine: &mut ChildOpsEngine,
    ) -> SchedulerPassResult {
        if self.stopped || ctx.is_client_runtime() {
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }
        if self.running {
            self.rerun_requested = true;
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }
        let policy = ctx.policy();
        if policy.catalog_fanout != CatalogFanoutPolicy::Auto {
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }
        let Some(current_etag) = ctx.catalog_etag() else {
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        };

        self.running = true;
        let now_ms = self.clock.wall_ms();
        let home_digest = ctx.home_settings_digest();
        let store = ctx.link_store();
        let (plain, with_restart) = self.select_due_links(
            ctx,
            engine,
            &store,
            &current_etag,
            home_digest.as_deref(),
            policy,
            now_ms,
        );

        let mut submitted_jobs = Vec::new();
        for (ids, restart) in [
            (plain, ChildRestart::None),
            (with_restart, ChildRestart::AppServer),
        ] {
            for chunk in ids.chunks(CHILD_OPS_MAX_LINK_IDS) {
                let current_policy = ctx.policy();
                if self.stopped
                    || ctx.is_client_runtime()
                    || current_policy.catalog_fanout != CatalogFanoutPolicy::Auto
                {
                    self.running = false;
                    return SchedulerPassResult { submitted_jobs };
                }
                let effective_restart = if restart == ChildRestart::AppServer
                    && current_policy.child_codex_restart
                        == ChildCodexRestartPolicy::AppServerWhenIdle
                {
                    ChildRestart::AppServer
                } else {
                    ChildRestart::None
                };
                let req = ChildOpRequest {
                    op: ChildOp::Sync,
                    links: LinkSelectionTarget::Ids(chunk.to_vec()),
                    restart: effective_restart,
                    trigger: ChildTrigger::Auto,
                    ignore_activity: false,
                };
                if let SubmitResult::Accepted(job) = engine.submit(req, &store) {
                    submitted_jobs.push(job);
                }
            }
        }
        self.running = false;
        SchedulerPassResult { submitted_jobs }
    }

    /// Async pass matching TS `evaluate`: drains `plain` first, records backoff outcomes, then
    /// re-checks `stopped`/`is_client_runtime`/`policy()` before submitting & draining
    /// `with_restart`, and coalesces any `rerun_requested`.
    pub async fn evaluate_and_drain<C, F, Fut>(
        &mut self,
        ctx: &C,
        engine: &mut ChildOpsEngine,
        mut runner: F,
    ) -> SchedulerPassResult
    where
        C: SchedulerContext,
        F: FnMut(DispatchedItem, Option<LinkRecord>) -> Fut,
        Fut: Future<Output = ItemOutcome>,
    {
        if self.stopped || ctx.is_client_runtime() {
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }
        if self.running {
            self.rerun_requested = true;
            return SchedulerPassResult {
                submitted_jobs: Vec::new(),
            };
        }

        let mut all_jobs = Vec::new();
        self.running = true;
        loop {
            self.rerun_requested = false;
            let policy = ctx.policy();
            if self.stopped
                || ctx.is_client_runtime()
                || policy.catalog_fanout != CatalogFanoutPolicy::Auto
            {
                break;
            }
            let Some(current_etag) = ctx.catalog_etag() else {
                break;
            };
            let now_ms = self.clock.wall_ms();
            let home_digest = ctx.home_settings_digest();
            let store = ctx.link_store();
            let (plain, with_restart) = self.select_due_links(
                ctx,
                engine,
                &store,
                &current_etag,
                home_digest.as_deref(),
                policy,
                now_ms,
            );

            for (ids, restart) in [
                (plain, ChildRestart::None),
                (with_restart, ChildRestart::AppServer),
            ] {
                for chunk in ids.chunks(CHILD_OPS_MAX_LINK_IDS) {
                    let current_policy = ctx.policy();
                    if self.stopped
                        || ctx.is_client_runtime()
                        || current_policy.catalog_fanout != CatalogFanoutPolicy::Auto
                    {
                        break;
                    }
                    let effective_restart = if restart == ChildRestart::AppServer
                        && current_policy.child_codex_restart
                            == ChildCodexRestartPolicy::AppServerWhenIdle
                    {
                        ChildRestart::AppServer
                    } else {
                        ChildRestart::None
                    };
                    let req = ChildOpRequest {
                        op: ChildOp::Sync,
                        links: LinkSelectionTarget::Ids(chunk.to_vec()),
                        restart: effective_restart,
                        trigger: ChildTrigger::Auto,
                        ignore_activity: false,
                    };
                    if let SubmitResult::Accepted(job) = engine.submit(req, &store) {
                        let job_id = job.job_id.clone();
                        let _ = engine
                            .drain_with_store_reader(|| ctx.link_store(), &mut runner)
                            .await;
                        if let Some(finished) = engine.job(&job_id) {
                            self.record_job_outcomes(&finished, ctx);
                            all_jobs.push(finished);
                        }
                    }
                }
            }

            if !self.rerun_requested || self.stopped {
                break;
            }
        }
        self.running = false;
        SchedulerPassResult {
            submitted_jobs: all_jobs,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn select_due_links<C: SchedulerContext>(
        &self,
        ctx: &C,
        engine: &ChildOpsEngine,
        store: &LinkStore,
        current_etag: &str,
        home_digest: Option<&str>,
        policy: ChildOpsPolicy,
        now_ms: i64,
    ) -> (Vec<String>, Vec<String>) {
        let mut plain = Vec::new();
        let mut with_restart = Vec::new();
        for link in &store.links {
            if link.direction != LinkDirection::HubInitiated
                || ctx.wire_state(&link.id) != Some(LinkWireState::Connected)
                || engine.active_job(&link.id).is_some()
            {
                continue;
            }
            let peer_ver = ctx.peer_version(&link.id);
            if self
                .backoff
                .blocked(&link.id, CATALOG_BACKOFF_KEY, now_ms, peer_ver.as_deref())
            {
                continue;
            }
            if ctx.synced_etag(&link.id).as_deref() == Some(current_etag) {
                continue;
            }
            let idle = ctx.is_link_idle(&link.id);
            let same_settings = home_digest.is_some()
                && ctx.child_settings_digest(&link.id).as_deref() == home_digest;
            if !idle && !same_settings {
                continue;
            }
            if idle && policy.child_codex_restart == ChildCodexRestartPolicy::AppServerWhenIdle {
                with_restart.push(link.id.clone());
            } else {
                plain.push(link.id.clone());
            }
        }
        (plain, with_restart)
    }

    /// Records completed job item outcomes into per-link exponential backoff.
    pub fn record_job_outcomes<C: SchedulerContext>(&mut self, job: &ChildJob, ctx: &C) {
        let now_ms = self.clock.wall_ms();
        for item in &job.items {
            let peer_ver = ctx.peer_version(&item.link_id);
            self.backoff.record(
                &item.link_id,
                CATALOG_BACKOFF_KEY,
                item.state,
                item.reason,
                now_ms,
                peer_ver.as_deref(),
            );
        }
    }

    pub fn take_rerun_requested(&mut self) -> bool {
        std::mem::take(&mut self.rerun_requested)
    }
}
