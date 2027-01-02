use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::diagnostics;

const USAGE_DROP_TIMEOUT: Duration = Duration::from_millis(500);
const USAGE_WRITER_QUEUE_CAP: usize = 4096;

#[derive(Default)]
struct UsageWriterQueue {
    lines: VecDeque<(String, String)>,
    enqueued_seq: u64,
    completed_seq: u64,
    shutdown: bool,
    worker_exited: bool,
}

struct UsageWriterShared {
    queue: Mutex<UsageWriterQueue>,
    work_cv: Condvar,
    done_cv: Condvar,
    write_failures: AtomicU64,
}

/// Bounded background `usage.jsonl` writer whose enqueue, flush barrier,
/// and Drop cleanup all enforce strict wall-clock deadlines so a stalled or
/// full filesystem can never hang `/api/logs`, `/api/usage`, active proxy turns,
/// or server shutdown.
pub struct UsageLogWriter {
    shared: Arc<UsageWriterShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl UsageLogWriter {
    pub(crate) fn spawn(home_dir: PathBuf) -> Self {
        let mut dir_created = false;
        Self::spawn_with_sink(move |request_id, line| {
            if !dir_created {
                fs::create_dir_all(&home_dir).map_err(|err| {
                    format!("failed to create usage.jsonl dir for request_id={request_id}: {err}")
                })?;
                dir_created = true;
            }
            let path = home_dir.join("usage.jsonl");
            let mut file = match crate::usage_store::open_usage_log(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    dir_created = false;
                    fs::create_dir_all(&home_dir).map_err(|dir_err| {
                        format!(
                            "failed to recreate usage.jsonl dir for request_id={request_id}: {dir_err}"
                        )
                    })?;
                    dir_created = true;
                    crate::usage_store::open_usage_log(&path).map_err(|retry_err| {
                        format!(
                            "failed to open usage.jsonl for request_id={request_id}: {retry_err}"
                        )
                    })?
                }
                Err(err) => {
                    return Err(format!(
                        "failed to open usage.jsonl for request_id={request_id}: {err}"
                    ));
                }
            };
            // Frame an unterminated tail before every append, through the handle that
            // appends: a partial earlier write or a replaced file can leave one at any
            // time. If framing fails nothing is appended.
            crate::usage_store::terminate_unterminated_tail(&mut file).map_err(|err| {
                format!("failed to frame usage.jsonl tail for request_id={request_id}: {err}")
            })?;
            writeln!(file, "{line}").map_err(|err| {
                format!("failed to write usage.jsonl for request_id={request_id}: {err}")
            })
        })
    }

    pub fn spawn_with_sink<F>(mut sink: F) -> Self
    where
        F: FnMut(&str, &str) -> Result<(), String> + Send + 'static,
    {
        let shared = Arc::new(UsageWriterShared {
            queue: Mutex::new(UsageWriterQueue::default()),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
            write_failures: AtomicU64::new(0),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = match thread::Builder::new()
            .name("ocx-usage-log".to_owned())
            .spawn(move || {
                loop {
                    let item = {
                        let mut q = worker_shared
                            .queue
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        while q.lines.is_empty() && !q.shutdown {
                            q = worker_shared
                                .work_cv
                                .wait(q)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                        if let Some(entry) = q.lines.pop_front() {
                            entry
                        } else {
                            q.worker_exited = true;
                            worker_shared.done_cv.notify_all();
                            return;
                        }
                    };
                    if let Err(msg) = sink(&item.0, &item.1) {
                        worker_shared.write_failures.fetch_add(1, Ordering::Relaxed);
                        diagnostics::emit(msg);
                    }
                    let mut q = worker_shared
                        .queue
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    q.completed_seq = q.completed_seq.saturating_add(1);
                    worker_shared.done_cv.notify_all();
                }
            }) {
            Ok(h) => Some(h),
            Err(err) => {
                shared.write_failures.fetch_add(1, Ordering::Relaxed);
                shared
                    .queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .worker_exited = true;
                diagnostics::emit(format!("failed to spawn usage.jsonl writer thread: {err}"));
                None
            }
        };
        Self {
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub fn enqueue_line(&self, request_id: String, line: String) {
        {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if !(q.shutdown || q.worker_exited || q.lines.len() >= USAGE_WRITER_QUEUE_CAP) {
                q.lines.push_back((request_id, line));
                q.enqueued_seq = q.enqueued_seq.saturating_add(1);
                self.shared.work_cv.notify_one();
                return;
            }
        }
        // The failure is counted first; the diagnostic is queued after the lock is released.
        self.shared.write_failures.fetch_add(1, Ordering::Relaxed);
        diagnostics::emit(format!(
            "usage.jsonl writer dropped entry for request_id={request_id}"
        ));
    }

    pub(crate) fn record_failure(&self) {
        self.shared.write_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn failures(&self) -> u64 {
        self.shared.write_failures.load(Ordering::Relaxed)
    }

    pub fn flush_bounded(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        let target = q.enqueued_seq;
        while q.completed_seq < target && !q.worker_exited {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                let unconfirmed = target.saturating_sub(q.completed_seq);
                drop(q);
                self.shared.write_failures.fetch_add(1, Ordering::Relaxed);
                diagnostics::emit(format!(
                    "usage.jsonl flush timed out with {unconfirmed} unconfirmed entries"
                ));
                return false;
            };
            let (guard, _) = self
                .shared
                .done_cv
                .wait_timeout(q, remaining)
                .unwrap_or_else(|e| e.into_inner());
            q = guard;
        }
        q.completed_seq >= target
    }

    /// Seal the queue (rejecting any subsequent enqueues), optionally discard
    /// unstarted queued lines, and wait boundedly for the writer thread to finish
    /// any in-flight write and exit before `WriterLease` is released.
    pub fn close_bounded(&self, timeout: Duration, discard_queued: bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut timed_out_unconfirmed = 0u64;
        let exited = {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.shutdown = true;
            if discard_queued {
                q.lines.clear();
            }
            self.shared.work_cv.notify_all();
            while !q.worker_exited {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    timed_out_unconfirmed = q.enqueued_seq.saturating_sub(q.completed_seq);
                    break;
                };
                let (guard, _) = self
                    .shared
                    .done_cv
                    .wait_timeout(q, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                q = guard;
            }
            q.worker_exited
        };
        if !exited {
            if !discard_queued {
                self.shared.write_failures.fetch_add(1, Ordering::Relaxed);
            }
            diagnostics::emit(format!(
                "usage.jsonl shutdown timed out with {timed_out_unconfirmed} unconfirmed entries"
            ));
        }
        if exited && let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            let _ = handle.join();
        }
        exited
    }
}

impl Drop for UsageLogWriter {
    fn drop(&mut self) {
        let _ = self.close_bounded(USAGE_DROP_TIMEOUT, false);
    }
}
