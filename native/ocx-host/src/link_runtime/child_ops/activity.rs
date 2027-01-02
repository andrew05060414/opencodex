use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::super::clock::LinkClock;

pub const DEFAULT_IDLE_AFTER_MS: i64 = 600_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkActivitySnapshot {
    pub in_flight: usize,
    pub last_data_end_at: Option<i64>,
    pub observed_since: i64,
}

pub fn is_link_idle(snapshot: &LinkActivitySnapshot, now_ms: i64, idle_after_ms: i64) -> bool {
    let anchor = snapshot.last_data_end_at.unwrap_or(snapshot.observed_since);
    snapshot.in_flight == 0 && now_ms.saturating_sub(anchor) >= idle_after_ms
}

#[derive(Debug, Default)]
struct ActivityEntry {
    in_flight: usize,
    last_data_end_at: Option<i64>,
}

struct ActivityBookState {
    observed_since: i64,
    per_link: HashMap<String, ActivityEntry>,
    legacy: ActivityEntry,
}

type DurableHoldReader = Arc<dyn Fn(&str) -> Result<usize, ()> + Send + Sync>;

/// Tracks in-flight model turns per link, legacy unattributed admissions, and durable WS holds.
#[derive(Clone)]
pub struct LinkActivityBook {
    clock: Arc<dyn LinkClock>,
    inner: Arc<Mutex<ActivityBookState>>,
    durable_holds: Option<DurableHoldReader>,
}

impl LinkActivityBook {
    pub fn new(clock: Arc<dyn LinkClock>) -> Self {
        let observed_since = clock.wall_ms();
        Self {
            clock,
            inner: Arc::new(Mutex::new(ActivityBookState {
                observed_since,
                per_link: HashMap::new(),
                legacy: ActivityEntry::default(),
            })),
            durable_holds: None,
        }
    }

    pub fn with_durable_holds<F>(mut self, reader: F) -> Self
    where
        F: Fn(&str) -> Result<usize, ()> + Send + Sync + 'static,
    {
        self.durable_holds = Some(Arc::new(reader));
        self
    }

    /// Starts a relayed model request. `None` counts as legacy admission against every link.
    pub fn begin(&self, link_id: Option<&str>) -> LinkActivityGuard {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = match link_id {
            Some(id) => guard.per_link.entry(id.to_owned()).or_default(),
            None => &mut guard.legacy,
        };
        entry.in_flight = entry.in_flight.saturating_add(1);
        LinkActivityGuard {
            book: self.clone(),
            link_id: link_id.map(ToOwned::to_owned),
            ended: false,
        }
    }

    pub fn begin_socket(&self, link_id: &str) -> LinkSocketActivity {
        LinkSocketActivity {
            book: self.clone(),
            link_id: link_id.to_owned(),
            busy: false,
            ended: false,
        }
    }

    pub fn snapshot(&self, link_id: &str) -> LinkActivitySnapshot {
        let (base_in_flight, last_data_end_at, observed_since) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.per_link.get(link_id);
            let last_data_end_at = match (
                entry.and_then(|e| e.last_data_end_at),
                guard.legacy.last_data_end_at,
            ) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            let base = entry
                .map_or(0, |e| e.in_flight)
                .saturating_add(guard.legacy.in_flight);
            (base, last_data_end_at, guard.observed_since)
        };
        let held = match &self.durable_holds {
            Some(reader) => reader(link_id).unwrap_or(1),
            None => 0,
        };
        LinkActivitySnapshot {
            in_flight: base_in_flight.saturating_add(held),
            last_data_end_at,
            observed_since,
        }
    }

    pub fn is_idle(&self, link_id: &str, idle_after_ms: i64) -> bool {
        let snap = self.snapshot(link_id);
        is_link_idle(&snap, self.clock.wall_ms(), idle_after_ms)
    }

    fn finish(&self, link_id: Option<&str>) {
        let now_ms = self.clock.wall_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = match link_id {
            Some(id) => guard.per_link.entry(id.to_owned()).or_default(),
            None => &mut guard.legacy,
        };
        entry.in_flight = entry.in_flight.saturating_sub(1);
        entry.last_data_end_at = Some(now_ms);
    }
}

pub struct LinkActivityGuard {
    book: LinkActivityBook,
    link_id: Option<String>,
    ended: bool,
}

impl LinkActivityGuard {
    pub fn end(mut self) {
        if !self.ended {
            self.ended = true;
            self.book.finish(self.link_id.as_deref());
        }
    }
}

impl Drop for LinkActivityGuard {
    fn drop(&mut self) {
        if !self.ended {
            self.ended = true;
            self.book.finish(self.link_id.as_deref());
        }
    }
}

pub struct LinkSocketActivity {
    book: LinkActivityBook,
    link_id: String,
    busy: bool,
    ended: bool,
}

impl LinkSocketActivity {
    pub fn set_busy(&mut self, value: bool) {
        if self.ended || self.busy == value {
            return;
        }
        self.busy = value;
        if value {
            let mut guard = self.book.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.per_link.entry(self.link_id.clone()).or_default();
            entry.in_flight = entry.in_flight.saturating_add(1);
        } else {
            self.book.finish(Some(&self.link_id));
        }
    }

    pub fn end(&mut self) {
        self.set_busy(false);
        self.ended = true;
    }
}

impl Drop for LinkSocketActivity {
    fn drop(&mut self) {
        self.end();
    }
}
