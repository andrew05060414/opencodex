use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use super::super::clock::LinkClock;
use super::super::fs_io::csprng_hex;
use super::super::store::{LinkDirection, LinkRecord, LinkStore};
use super::super::validation::StrictSemver;
use super::{
    CHILD_JOB_SCHEMA, CHILD_OPS_MAX_LINK_IDS, ChildItemState, ChildJob, ChildJobHold, ChildJobItem,
    ChildJobState, ChildOp, ChildOpRequest, ChildOperationSummary, ChildReason, ChildTrigger,
    DispatchedItem, ItemOutcome, LinkSelectionTarget, ReservationToken, SubmitRefusal,
    SubmitResult, format_iso8601_utc_ms,
};

pub const CHILD_OPS_CONCURRENCY: usize = 3;
pub const CHILD_OPS_UPDATE_CONCURRENCY: usize = 1;
pub const CHILD_JOB_RETENTION_MS: i64 = 60 * 60 * 1_000;
pub const CHILD_JOB_RETENTION_COUNT: usize = 32;
pub const HINT_MAX: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
enum LockHolder {
    Job(String),
    Reservation(u64),
}

#[derive(Debug, Clone)]
struct PendingEntry {
    job_id: String,
    item_idx: usize,
    op: ChildOp,
}

#[derive(Debug, Clone)]
struct StoredJob {
    job: ChildJob,
    finished_at_ms: Option<i64>,
}

/// Engine-wide child operations coordinator enforcing max concurrency 3, update concurrency 1,
/// per-link exclusive admission locks, reservation hooks, and bounded retention.
pub struct ChildOpsEngine {
    clock: Arc<dyn LinkClock>,
    concurrency: usize,
    jobs: HashMap<String, StoredJob>,
    locks: HashMap<String, LockHolder>,
    pending: VecDeque<PendingEntry>,
    active: usize,
    active_updates: usize,
    next_reservation: u64,
    next_job_seq: u64,
    deterministic_ids: bool,
}

impl ChildOpsEngine {
    pub fn new(clock: Arc<dyn LinkClock>) -> Self {
        Self::with_concurrency(clock, CHILD_OPS_CONCURRENCY)
    }

    pub fn with_concurrency(clock: Arc<dyn LinkClock>, concurrency: usize) -> Self {
        Self {
            clock,
            concurrency: concurrency.clamp(1, CHILD_OPS_CONCURRENCY),
            jobs: HashMap::new(),
            locks: HashMap::new(),
            pending: VecDeque::new(),
            active: 0,
            active_updates: 0,
            next_reservation: 0,
            next_job_seq: 0,
            deterministic_ids: false,
        }
    }

    pub fn with_deterministic_ids(mut self, enabled: bool) -> Self {
        self.deterministic_ids = enabled;
        self
    }

    pub fn concurrency(&self) -> usize {
        self.concurrency
    }

    pub fn active_count(&self) -> usize {
        self.active
    }

    pub fn active_update_count(&self) -> usize {
        self.active_updates
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn is_idle(&self) -> bool {
        self.active == 0 && self.pending.is_empty()
    }

    /// Synchronous admission: per-link locks are acquired before returning.
    pub fn submit(&mut self, request: ChildOpRequest, store: &LinkStore) -> SubmitResult {
        let now_ms = self.clock.wall_ms();
        self.prune(now_ms);

        let records = match self.resolve_records(&request, store) {
            Ok(records) => records,
            Err((code, link_id)) => return SubmitResult::Refused { code, link_id },
        };

        let job_id = self.next_job_id();
        let created_at = format_iso8601_utc_ms(now_ms);
        let ignore_activity =
            (request.ignore_activity && request.trigger == ChildTrigger::Manual).then_some(true);

        let items = records
            .iter()
            .map(|r| ChildJobItem {
                link_id: r.id.clone(),
                alias: r.alias.clone(),
                state: ChildItemState::Queued,
                reason: None,
                hint: None,
                from_version: None,
                to_version: None,
                sync: None,
                restart: None,
                desktop: None,
                started_at: None,
                finished_at: None,
            })
            .collect();

        let job = ChildJob {
            schema: CHILD_JOB_SCHEMA.to_owned(),
            job_id: job_id.clone(),
            op: request.op,
            trigger: request.trigger,
            restart: request.restart,
            ignore_activity,
            state: ChildJobState::Queued,
            created_at,
            finished_at: None,
            items,
        };

        self.jobs.insert(
            job_id.clone(),
            StoredJob {
                job,
                finished_at_ms: None,
            },
        );

        for (idx, record) in records.iter().enumerate() {
            if self.locks.contains_key(&record.id) {
                self.finish_item_internal(
                    &job_id,
                    idx,
                    ItemOutcome::simple(
                        ChildItemState::Busy,
                        Some(ChildReason::LinkOperationInProgress),
                    ),
                    now_ms,
                    false,
                );
            } else if request.op != ChildOp::Observe
                && record.direction == LinkDirection::ClientInitiated
            {
                self.finish_item_internal(
                    &job_id,
                    idx,
                    ItemOutcome::simple(
                        ChildItemState::Unsupported,
                        Some(ChildReason::ChildInitiated),
                    ),
                    now_ms,
                    false,
                );
            } else {
                self.locks
                    .insert(record.id.clone(), LockHolder::Job(job_id.clone()));
                self.pending.push_back(PendingEntry {
                    job_id: job_id.clone(),
                    item_idx: idx,
                    op: request.op,
                });
            }
        }

        self.maybe_finish_job(&job_id, now_ms);
        let snapshot = self.jobs.get(&job_id).expect("just inserted").job.clone();
        SubmitResult::Accepted(snapshot)
    }

    /// Pulls the next FIFO item eligible under global concurrency (<= 3) and update concurrency (<= 1).
    /// An update waiting on the update slot never starves non-update items queued behind it.
    pub fn next_dispatchable(&mut self) -> Option<DispatchedItem> {
        if self.active >= self.concurrency {
            return None;
        }
        let pos = self.pending.iter().position(|entry| {
            entry.op != ChildOp::Update || self.active_updates < CHILD_OPS_UPDATE_CONCURRENCY
        })?;
        let entry = self.pending.remove(pos)?;
        let now_ms = self.clock.wall_ms();
        let now_iso = format_iso8601_utc_ms(now_ms);
        let stored = self.jobs.get_mut(&entry.job_id)?;
        self.active += 1;
        if entry.op == ChildOp::Update {
            self.active_updates += 1;
        }
        if stored.job.state == ChildJobState::Queued {
            stored.job.state = ChildJobState::Running;
        }
        let item = &mut stored.job.items[entry.item_idx];
        item.state = ChildItemState::Running;
        item.started_at = Some(now_iso);

        Some(DispatchedItem {
            job_id: stored.job.job_id.clone(),
            op: stored.job.op,
            trigger: stored.job.trigger,
            restart: stored.job.restart,
            ignore_activity: stored.job.ignore_activity == Some(true),
            link_id: item.link_id.clone(),
            alias: item.alias.clone(),
        })
    }

    /// Records completion of an active dispatched item, releases its per-link lock, and returns
    /// its persisted summary slice for the observation cache.
    pub fn complete_item(
        &mut self,
        job_id: &str,
        link_id: &str,
        outcome: ItemOutcome,
    ) -> Option<ChildOperationSummary> {
        let now_ms = self.clock.wall_ms();
        let (item_idx, is_update) = {
            let stored = self.jobs.get(job_id)?;
            let idx = stored
                .job
                .items
                .iter()
                .position(|i| i.link_id == link_id && i.state == ChildItemState::Running)?;
            (idx, stored.job.op == ChildOp::Update)
        };
        let safe_outcome = if outcome.state.is_terminal() {
            outcome
        } else {
            ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::InternalError))
        };
        self.active = self.active.saturating_sub(1);
        if is_update {
            self.active_updates = self.active_updates.saturating_sub(1);
        }
        let summary = self.finish_item_internal(job_id, item_idx, safe_outcome, now_ms, true);
        self.maybe_finish_job(job_id, now_ms);
        summary
    }

    /// Runs all currently queued items concurrently up to `concurrency` (<= 3, max 1 update)
    /// inside a single cancel-safe task without spawning detached background tasks.
    pub async fn drain_with_runner<F, Fut>(
        &mut self,
        store: &LinkStore,
        runner: F,
    ) -> Vec<(String, ChildOperationSummary)>
    where
        F: FnMut(DispatchedItem, Option<LinkRecord>) -> Fut,
        Fut: Future<Output = ItemOutcome>,
    {
        self.drain_with_store_reader(|| store.clone(), runner).await
    }

    /// Cancel-safe drain that re-reads the current store before dispatching each item.
    pub async fn drain_with_store_reader<S, F, Fut>(
        &mut self,
        mut read_store: S,
        mut runner: F,
    ) -> Vec<(String, ChildOperationSummary)>
    where
        S: FnMut() -> LinkStore,
        F: FnMut(DispatchedItem, Option<LinkRecord>) -> Fut,
        Fut: Future<Output = ItemOutcome>,
    {
        type BoxFut<'a> = Pin<Box<dyn Future<Output = ItemOutcome> + 'a>>;
        struct CancelSafeDrain<'e, 'f> {
            engine: &'e mut ChildOpsEngine,
            in_flight: Vec<(DispatchedItem, BoxFut<'f>)>,
        }
        impl Drop for CancelSafeDrain<'_, '_> {
            fn drop(&mut self) {
                for (item, _) in self.in_flight.drain(..) {
                    self.engine.complete_item(
                        &item.job_id,
                        &item.link_id,
                        ItemOutcome::simple(
                            ChildItemState::Failed,
                            Some(ChildReason::InternalError),
                        ),
                    );
                }
            }
        }

        let cap = self.concurrency;
        let mut state = CancelSafeDrain {
            engine: self,
            in_flight: Vec::with_capacity(cap),
        };
        let mut summaries = Vec::new();

        loop {
            while let Some(item) = state.engine.next_dispatchable() {
                let current_store = read_store();
                let record = current_store
                    .links
                    .iter()
                    .find(|l| l.id == item.link_id)
                    .cloned();
                if record.is_none() {
                    if let Some(summary) = state.engine.complete_item(
                        &item.job_id,
                        &item.link_id,
                        ItemOutcome::simple(
                            ChildItemState::Refused,
                            Some(ChildReason::LinkRemoved),
                        ),
                    ) {
                        summaries.push((item.link_id, summary));
                    }
                    continue;
                }
                let fut = Box::pin(runner(item.clone(), record));
                state.in_flight.push((item, fut));
            }
            if state.in_flight.is_empty() {
                break;
            }
            let completed = poll_fn(|cx| {
                let mut done = Vec::new();
                let mut idx = 0;
                while idx < state.in_flight.len() {
                    match state.in_flight[idx].1.as_mut().poll(cx) {
                        Poll::Ready(outcome) => {
                            let (item, _) = state.in_flight.swap_remove(idx);
                            done.push((item, outcome));
                        }
                        Poll::Pending => {
                            idx += 1;
                        }
                    }
                }
                if done.is_empty() {
                    Poll::Pending
                } else {
                    Poll::Ready(done)
                }
            })
            .await;

            for (item, outcome) in completed {
                if let Some(summary) =
                    state
                        .engine
                        .complete_item(&item.job_id, &item.link_id, outcome)
                {
                    summaries.push((item.link_id, summary));
                }
            }
        }
        summaries
    }

    pub fn job(&mut self, job_id: &str) -> Option<ChildJob> {
        let now_ms = self.clock.wall_ms();
        self.prune(now_ms);
        self.jobs.get(job_id).map(|s| s.job.clone())
    }

    pub fn active_job(&self, link_id: &str) -> Option<ChildJobHold> {
        let LockHolder::Job(job_id) = self.locks.get(link_id)? else {
            return None;
        };
        let stored = self.jobs.get(job_id)?;
        if stored.job.state == ChildJobState::Done {
            return None;
        }
        Some(ChildJobHold {
            job_id: stored.job.job_id.clone(),
            op: stored.job.op,
            state: stored.job.state,
        })
    }

    /// Takes a non-job exclusive admission lock (e.g. for link revocation).
    pub fn reserve(&mut self, link_id: &str) -> Option<ReservationToken> {
        if self.locks.contains_key(link_id) {
            return None;
        }
        self.next_reservation = self.next_reservation.saturating_add(1);
        let token_id = self.next_reservation;
        self.locks
            .insert(link_id.to_owned(), LockHolder::Reservation(token_id));
        Some(ReservationToken {
            link_id: link_id.to_owned(),
            token_id,
        })
    }

    pub fn release_reservation(&mut self, token: &ReservationToken) -> bool {
        if self.locks.get(&token.link_id) == Some(&LockHolder::Reservation(token.token_id)) {
            self.locks.remove(&token.link_id);
            true
        } else {
            false
        }
    }

    fn resolve_records<'a>(
        &self,
        request: &ChildOpRequest,
        store: &'a LinkStore,
    ) -> Result<Vec<&'a LinkRecord>, (SubmitRefusal, Option<String>)> {
        match &request.links {
            LinkSelectionTarget::All => {
                if store.links.is_empty() {
                    return Err((SubmitRefusal::NoEligibleLinks, None));
                }
                Ok(store.links.iter().collect())
            }
            LinkSelectionTarget::Ids(ids) => {
                if ids.is_empty() {
                    return Err((SubmitRefusal::NoEligibleLinks, None));
                }
                if request.trigger == ChildTrigger::Manual && ids.len() > CHILD_OPS_MAX_LINK_IDS {
                    return Err((SubmitRefusal::TooManyLinks, None));
                }
                let mut records = Vec::with_capacity(ids.len());
                for id in ids {
                    let Some(rec) = store.links.iter().find(|l| &l.id == id) else {
                        return Err((SubmitRefusal::LinkNotFound, Some(id.clone())));
                    };
                    records.push(rec);
                }
                if records.len() == 1 {
                    let only = records[0];
                    if request.op != ChildOp::Observe
                        && only.direction == LinkDirection::ClientInitiated
                    {
                        return Err((SubmitRefusal::LinkNotHomeInitiated, Some(only.id.clone())));
                    }
                    if self.locks.contains_key(&only.id) {
                        return Err((
                            SubmitRefusal::LinkOperationInProgress,
                            Some(only.id.clone()),
                        ));
                    }
                }
                Ok(records)
            }
        }
    }

    fn finish_item_internal(
        &mut self,
        job_id: &str,
        item_idx: usize,
        mut outcome: ItemOutcome,
        now_ms: i64,
        ran: bool,
    ) -> Option<ChildOperationSummary> {
        if let Some(hint) = &mut outcome.hint
            && hint.chars().count() > HINT_MAX
        {
            *hint = hint.chars().take(HINT_MAX).collect();
        }
        let finished_at = format_iso8601_utc_ms(now_ms);
        let stored = self.jobs.get_mut(job_id)?;
        let item = &mut stored.job.items[item_idx];
        item.state = outcome.state;
        item.reason = outcome.reason;
        item.hint = outcome.hint;
        item.from_version = outcome.from_version;
        item.to_version = outcome.to_version;
        item.sync = outcome.sync;
        item.restart = outcome.restart;
        item.desktop = outcome.desktop;
        item.finished_at = Some(finished_at.clone());
        let link_id = item.link_id.clone();

        if !ran {
            return None;
        }
        if self.locks.get(&link_id) == Some(&LockHolder::Job(job_id.to_owned())) {
            self.locks.remove(&link_id);
        }
        let from_version = item
            .from_version
            .as_deref()
            .filter(|v| StrictSemver::parse(v).is_some())
            .map(ToOwned::to_owned);
        let to_version = item
            .to_version
            .as_deref()
            .filter(|v| StrictSemver::parse(v).is_some())
            .map(ToOwned::to_owned);
        Some(ChildOperationSummary {
            op: stored.job.op,
            job_id: stored.job.job_id.clone(),
            state: item.state,
            reason: item.reason,
            finished_at,
            from_version,
            to_version,
        })
    }

    fn maybe_finish_job(&mut self, job_id: &str, now_ms: i64) {
        let Some(stored) = self.jobs.get_mut(job_id) else {
            return;
        };
        if stored.job.state == ChildJobState::Done
            || stored.job.items.iter().any(|i| !i.state.is_terminal())
        {
            return;
        }
        stored.job.state = ChildJobState::Done;
        stored.job.finished_at = Some(format_iso8601_utc_ms(now_ms));
        stored.finished_at_ms = Some(now_ms);
    }

    fn prune(&mut self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(CHILD_JOB_RETENTION_MS);
        self.jobs.retain(|_, stored| {
            stored.job.state != ChildJobState::Done
                || stored.finished_at_ms.is_none_or(|t| t >= cutoff)
        });
        let mut done: Vec<(String, i64)> = self
            .jobs
            .iter()
            .filter(|(_, s)| s.job.state == ChildJobState::Done)
            .map(|(id, s)| (id.clone(), s.finished_at_ms.unwrap_or(0)))
            .collect();
        if done.len() > CHILD_JOB_RETENTION_COUNT {
            done.sort_by_key(|(id, ts)| (*ts, id.clone()));
            let drop_n = done.len() - CHILD_JOB_RETENTION_COUNT;
            for (id, _) in done.into_iter().take(drop_n) {
                self.jobs.remove(&id);
            }
        }
    }

    fn next_job_id(&mut self) -> String {
        self.next_job_seq = self.next_job_seq.saturating_add(1);
        if self.deterministic_ids {
            return format!("ljob_{:016x}", self.next_job_seq);
        }
        match csprng_hex(8) {
            Ok(hex) => format!("ljob_{hex}"),
            Err(_) => format!("ljob_{:016x}", self.next_job_seq),
        }
    }
}
