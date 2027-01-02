use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ocx_host::link_runtime::child_ops::{
    BACKOFF_MAX_MS, BACKOFF_MIN_MS, CATALOG_BACKOFF_KEY, CATALOG_POLL_MS, CHILD_JOB_RETENTION_MS,
    CatalogFanoutPolicy, ChildCodexRestartPolicy, ChildItemState, ChildOp, ChildOpRequest,
    ChildOpsEngine, ChildOpsPolicy, ChildOpsScheduler, ChildReason, ChildRestart,
    ChildRestartOutcome, ChildTrigger, DEFAULT_IDLE_AFTER_MS, ItemOutcome, LinkActivityBook,
    LinkSelectionTarget, LinkWireState, ObserveInput, ObservePort, PeerReport, QUIET_PERIOD_MS,
    SchedulerContext, SshOutput, SshTransportError, SubmitRefusal, SubmitResult,
    SyncAndRestartPort, SyncState, classify_sync_result, observe_child, run_restart_codex_item,
    run_sync_item,
};
use ocx_host::link_runtime::clock::{ManualLinkClock, TimerDriver};
use ocx_host::link_runtime::store::{
    LINK_STORE_VERSION, LinkDirection, LinkRecord, LinkStore, RemotePlatform,
};

fn sample_link(
    id: &str,
    alias: &str,
    dir: LinkDirection,
    plat: Option<RemotePlatform>,
) -> LinkRecord {
    LinkRecord {
        id: id.to_owned(),
        alias: alias.to_owned(),
        direction: dir,
        host_key_fingerprint: (dir == LinkDirection::HubInitiated)
            .then(|| "SHA256:abcdefghijklmnop1234567890".to_owned()),
        tunnel_port: 41200,
        api_key_id: format!("key_{alias}"),
        created_at: "2027-01-01T00:00:00.000Z".to_owned(),
        remote_platform: plat,
        child_kind: None,
        routes: None,
        explicit_route: None,
        exclusive: None,
        lease: None,
        overrides: None,
    }
}

fn make_store(links: Vec<LinkRecord>) -> LinkStore {
    LinkStore {
        version: LINK_STORE_VERSION,
        listener_port: Some(41100),
        links,
    }
}

fn manual_req(op: ChildOp, ids: &[&str]) -> ChildOpRequest {
    ChildOpRequest {
        op,
        links: LinkSelectionTarget::Ids(ids.iter().map(|s| (*s).to_owned()).collect()),
        restart: ChildRestart::None,
        trigger: ChildTrigger::Manual,
        ignore_activity: false,
    }
}

#[tokio::test]
async fn p16_12_engine_concurrency_3_cancel_safety_and_retention() {
    let clock = Arc::new(ManualLinkClock::new(1_000, 1_700_000_000_000));
    let mut engine = ChildOpsEngine::new(clock.clone()).with_deterministic_ids(true);
    let links: Vec<LinkRecord> = (0..6)
        .map(|i| {
            sample_link(
                &format!("lnk_000000000000000{i}"),
                &format!("node{i}"),
                LinkDirection::HubInitiated,
                Some(RemotePlatform::Posix),
            )
        })
        .collect();
    let store = make_store(links);

    // Reserve link 5 so single-link submit refuses.
    let res = engine.reserve("lnk_0000000000000005").expect("reserve");
    assert!(matches!(
        engine.submit(manual_req(ChildOp::Sync, &["lnk_0000000000000005"]), &store),
        SubmitResult::Refused {
            code: SubmitRefusal::LinkOperationInProgress,
            ..
        }
    ));

    // Drain 5 sync items through drain_with_runner and verify real concurrency hits 3 and never > 3.
    let SubmitResult::Accepted(sync_job) = engine.submit(
        manual_req(
            ChildOp::Sync,
            &[
                "lnk_0000000000000000",
                "lnk_0000000000000001",
                "lnk_0000000000000002",
                "lnk_0000000000000003",
                "lnk_0000000000000004",
            ],
        ),
        &store,
    ) else {
        panic!("expected sync job accepted");
    };
    let peak = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(0));
    let peak_c = peak.clone();
    let running_c = running.clone();
    let summaries = engine
        .drain_with_runner(&store, move |_item, _rec| {
            let p = peak_c.clone();
            let r = running_c.clone();
            async move {
                let cur = r.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(cur, Ordering::SeqCst);
                tokio::task::yield_now().await;
                r.fetch_sub(1, Ordering::SeqCst);
                ItemOutcome::simple(ChildItemState::Succeeded, None)
            }
        })
        .await;
    assert_eq!(summaries.len(), 5);
    assert_eq!(peak.load(Ordering::SeqCst), 3);
    assert!(engine.release_reservation(&res));

    // Max 1 concurrent Update while a Sync queued behind 2 Updates runs concurrently without starvation.
    let _ = engine.submit(
        manual_req(
            ChildOp::Update,
            &["lnk_0000000000000000", "lnk_0000000000000001"],
        ),
        &store,
    );
    let _ = engine.submit(manual_req(ChildOp::Sync, &["lnk_0000000000000002"]), &store);
    let (peak_upd, cur_upd) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (peak_tot, cur_tot) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (pu, cu, pt, ct) = (
        peak_upd.clone(),
        cur_upd.clone(),
        peak_tot.clone(),
        cur_tot.clone(),
    );
    let _ = engine
        .drain_with_runner(&store, move |item, _| {
            let (pu, cu, pt, ct) = (pu.clone(), cu.clone(), pt.clone(), ct.clone());
            async move {
                pt.fetch_max(ct.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                if item.op == ChildOp::Update {
                    pu.fetch_max(cu.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                }
                tokio::task::yield_now().await;
                if item.op == ChildOp::Update {
                    cu.fetch_sub(1, Ordering::SeqCst);
                }
                ct.fetch_sub(1, Ordering::SeqCst);
                ItemOutcome::simple(ChildItemState::Succeeded, None)
            }
        })
        .await;
    assert_eq!(peak_upd.load(Ordering::SeqCst), 1);
    assert_eq!(peak_tot.load(Ordering::SeqCst), 2);

    // Cancel-safety: dropping drain future mid-flight releases active slots and locks cleanly.
    let _ = engine.submit(
        manual_req(ChildOp::Update, &["lnk_0000000000000000"]),
        &store,
    );
    {
        let mut fut = Box::pin(engine.drain_with_runner(&store, |_item, _rec| async {
            std::future::pending::<ItemOutcome>().await
        }));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        // Drop `fut` mid-flight!
    }
    assert_eq!(engine.active_count(), 0);
    assert_eq!(engine.active_update_count(), 0);
    assert!(engine.active_job("lnk_0000000000000000").is_none());

    // Prune after 1 hour retention window.
    assert!(engine.job(&sync_job.job_id).is_some());
    clock.advance((CHILD_JOB_RETENTION_MS + 1) as u64);
    assert!(engine.job(&sync_job.job_id).is_none());
}

struct MockSyncPort {
    book: LinkActivityBook,
    active_guard: Option<ocx_host::link_runtime::child_ops::LinkActivityGuard>,
    activate_turn_after_plain_sync: bool,
    unknown_activity: bool,
    restart_calls: usize,
    plain_calls: usize,
    second_result: Option<Result<SshOutput, SshTransportError>>,
    etag: Option<String>,
}

impl SyncAndRestartPort for MockSyncPort {
    fn wire_state(&self, _link_id: &str) -> Option<LinkWireState> {
        Some(LinkWireState::Connected)
    }
    fn activity(&self, link_id: &str) -> Option<(bool, usize)> {
        if self.unknown_activity {
            return None;
        }
        let snap = self.book.snapshot(link_id);
        Some((
            self.book.is_idle(link_id, DEFAULT_IDLE_AFTER_MS),
            snap.in_flight,
        ))
    }
    fn auto_sync_allowed(&self, _link_id: &str) -> bool {
        true
    }
    fn catalog_etag(&self) -> Option<String> {
        self.etag.clone()
    }
    fn record_synced_etag(&mut self, _link_id: &str, _etag: &str) {}
    fn detect_platform(&mut self, _r: &LinkRecord) -> Result<RemotePlatform, SshTransportError> {
        Ok(RemotePlatform::Posix)
    }
    fn run_pinned_sync(
        &mut self,
        record: &LinkRecord,
        _platform: RemotePlatform,
        restart: ChildRestart,
    ) -> Result<SshOutput, SshTransportError> {
        if restart == ChildRestart::None {
            self.plain_calls += 1;
            if self.activate_turn_after_plain_sync {
                self.active_guard = Some(self.book.begin(Some(&record.id)));
            }
            return Ok(SshOutput {
                code: 0,
                stdout: "ocx-fanout:stdout-begin\nRemote Link Home catalog synchronized.\n"
                    .to_owned(),
                stderr: "ocx-fanout:selected:2.99.0\nfixture-secret-must-never-leak\n".to_owned(),
            });
        }
        self.restart_calls += 1;
        self.second_result.clone().unwrap_or_else(|| {
            Ok(SshOutput {
                code: 0,
                stdout: "ocx-fanout:stdout-begin\nRemote Link Home catalog synchronized.\n"
                    .to_owned(),
                stderr: "ocx-fanout:selected:2.99.0\n".to_owned(),
            })
        })
    }
}

#[test]
fn p16_12_activity_book_idle_gates_step2_errors_and_observe_refused_prefix() {
    let clock = Arc::new(ManualLinkClock::new(0, 1_700_000_000_000));
    let holds_fail = Arc::new(AtomicUsize::new(0));
    let holds_flag = holds_fail.clone();
    let book = LinkActivityBook::new(clock.clone()).with_durable_holds(move |_| {
        if holds_flag.load(Ordering::SeqCst) == 1 {
            Err(())
        } else {
            Ok(0)
        }
    });

    // Legacy key admission (begin(None)) marks ALL links busy and resets idle window.
    clock.advance(DEFAULT_IDLE_AFTER_MS as u64 + 1_000);
    assert!(book.is_idle("lnk_0123456789abcdef", DEFAULT_IDLE_AFTER_MS));
    let legacy = book.begin(None);
    assert!(!book.is_idle("lnk_0123456789abcdef", DEFAULT_IDLE_AFTER_MS));
    assert_eq!(book.snapshot("lnk_0123456789abcdef").in_flight, 1);
    drop(legacy);
    // Just ended (< 600s idle boundary) -> NOT idle yet.
    clock.advance((DEFAULT_IDLE_AFTER_MS - 1) as u64);
    assert!(!book.is_idle("lnk_0123456789abcdef", DEFAULT_IDLE_AFTER_MS));
    clock.advance(1);
    assert!(book.is_idle("lnk_0123456789abcdef", DEFAULT_IDLE_AFTER_MS));

    // Socket busy & unreadable durable holds fail closed as busy.
    let mut sock = book.begin_socket("lnk_0123456789abcdef");
    sock.set_busy(true);
    assert_eq!(book.snapshot("lnk_0123456789abcdef").in_flight, 1);
    sock.end();
    holds_fail.store(1, Ordering::SeqCst);
    assert_eq!(book.snapshot("lnk_0123456789abcdef").in_flight, 1);
    holds_fail.store(0, Ordering::SeqCst);
    clock.advance(DEFAULT_IDLE_AFTER_MS as u64);

    let rec = sample_link(
        "lnk_0123456789abcdef",
        "devbox",
        LinkDirection::HubInitiated,
        Some(RemotePlatform::Posix),
    );
    let mut port = MockSyncPort {
        book: book.clone(),
        active_guard: None,
        activate_turn_after_plain_sync: true,
        unknown_activity: false,
        restart_calls: 0,
        plain_calls: 0,
        second_result: None,
        etag: Some("etag-v1".to_owned()),
    };

    // Turn starting between observe/plain-sync and restart -> 0 restart calls & no stderr leak.
    let outcome = run_restart_codex_item(
        &rec,
        ChildTrigger::Manual,
        ChildRestart::Codex,
        false,
        &mut port,
    );
    assert_eq!(port.plain_calls, 1);
    assert_eq!(port.restart_calls, 0);
    assert_eq!(outcome.state, ChildItemState::Busy);
    assert_eq!(outcome.reason, Some(ChildReason::RestartSkippedLinkActive));
    assert!(
        !serde_json::to_string(&outcome)
            .unwrap()
            .contains("fixture-secret")
    );

    // Unknown activity fails closed as Busy (0 restarts).
    port.active_guard = None;
    port.activate_turn_after_plain_sync = false;
    port.unknown_activity = true;
    let unk = run_sync_item(
        &rec,
        ChildTrigger::Manual,
        ChildRestart::Codex,
        false,
        &mut port,
    );
    assert_eq!(port.restart_calls, 0);
    assert_eq!(unk.reason, Some(ChildReason::RestartSkippedLinkActive));
    port.unknown_activity = false;

    // Step-2 Timeout -> Uncertain(RestartResultUnknown); Step-2 ArgumentInvalid -> Failed (not-run).
    port.second_result = Some(Err(SshTransportError::Timeout));
    let timeout_out = run_sync_item(
        &rec,
        ChildTrigger::Manual,
        ChildRestart::Codex,
        false,
        &mut port,
    );
    assert_eq!(timeout_out.state, ChildItemState::Uncertain);
    assert_eq!(timeout_out.reason, Some(ChildReason::RestartResultUnknown));

    port.second_result = Some(Err(SshTransportError::ArgumentInvalid));
    let arg_sync = run_sync_item(
        &rec,
        ChildTrigger::Manual,
        ChildRestart::Codex,
        false,
        &mut port,
    );
    assert_eq!(arg_sync.state, ChildItemState::Succeeded);
    assert_eq!(
        arg_sync.restart.as_ref().map(|r| r.outcome),
        Some(ChildRestartOutcome::NotRun)
    );
    let arg_restart = run_restart_codex_item(
        &rec,
        ChildTrigger::Manual,
        ChildRestart::Codex,
        false,
        &mut port,
    );
    assert_eq!(arg_restart.state, ChildItemState::Failed);
    assert_eq!(
        arg_restart.restart.as_ref().map(|r| r.outcome),
        Some(ChildRestartOutcome::NotRun)
    );

    // Closed reason mapping for sync output never echoes raw remote text.
    let bad = classify_sync_result(
        &SshOutput {
            code: 5,
            stdout: "ocx-fanout:stdout-begin\n".to_owned(),
            stderr: "ocx-fanout:selected:2.99.0\n{\"phase\":\"child_link_mismatch\",\"reason\":\"other_link\"}\n".to_owned(),
        },
        false,
    );
    assert_eq!(bad.state, SyncState::Skipped);
    assert_eq!(bad.reason, Some(ChildReason::ChildLinkMismatchOtherLink));

    // Observe emits `"refused:downgrade-refused"` wire token (P1-1).
    struct DowngradeObservePort;
    impl ObservePort for DowngradeObservePort {
        fn peer_report(&self, _: &str) -> PeerReport {
            PeerReport {
                version: None,
                observed_at: None,
            }
        }
        fn detect_platform(&mut self, _: &LinkRecord) -> Result<RemotePlatform, SshTransportError> {
            Ok(RemotePlatform::Posix)
        }
        fn read_running_child_version(
            &mut self,
            _: &LinkRecord,
        ) -> Result<Option<String>, SshTransportError> {
            Ok(None)
        }
        fn run_update_plan(
            &mut self,
            _: &LinkRecord,
            _: RemotePlatform,
            home: &str,
        ) -> Result<SshOutput, SshTransportError> {
            Ok(SshOutput {
                code: 0,
                stdout: format!(
                    "ocx-fanout:stdout-begin\n{{\"schema\":\"ocx.update.plan/1\",\"currentVersion\":\"3.0.0\",\"targetVersion\":\"{home}\",\"installer\":\"bun\",\"runtimeOwner\":\"service\",\"servingPath\":\"/opt/ocx\",\"cliPath\":\"/opt/ocx\",\"canApply\":false,\"reason\":\"downgrade-refused\",\"restartRequired\":false,\"planToken\":\"abcdefghijklmnop1234\",\"updateInFlight\":false,\"mutationBoundMs\":60000}}"
                ),
                stderr: "ocx-fanout:selected:3.0.0\n".to_owned(),
            })
        }
        fn run_desktop_check(
            &mut self,
            _: &LinkRecord,
            _: &str,
        ) -> Result<SshOutput, SshTransportError> {
            Err(SshTransportError::Other)
        }
        fn inspect_legacy_posix_version(&mut self, _: &LinkRecord) -> Option<String> {
            None
        }
    }
    let mut oport = DowngradeObservePort;
    let obs = observe_child(
        &rec,
        &ObserveInput {
            home_version: "2.99.0".to_owned(),
            now_ms: 1_700_000_000_000,
        },
        &mut oport,
    );
    assert_eq!(
        serde_json::to_value(obs.observation.unwrap().update_reason.unwrap()).unwrap(),
        "refused:downgrade-refused"
    );
}

struct MockSchedulerCtx {
    store: LinkStore,
    etag: String,
    synced: HashMap<String, String>,
    idle: HashMap<String, bool>,
    is_client: bool,
    policy: ChildOpsPolicy,
}

impl SchedulerContext for MockSchedulerCtx {
    fn policy(&self) -> ChildOpsPolicy {
        self.policy
    }
    fn is_client_runtime(&self) -> bool {
        self.is_client
    }
    fn catalog_etag(&self) -> Option<String> {
        Some(self.etag.clone())
    }
    fn synced_etag(&self, link_id: &str) -> Option<String> {
        self.synced.get(link_id).cloned()
    }
    fn home_settings_digest(&self) -> Option<String> {
        Some("digest-a".to_owned())
    }
    fn child_settings_digest(&self, _link_id: &str) -> Option<String> {
        Some("digest-a".to_owned())
    }
    fn peer_version(&self, _link_id: &str) -> Option<String> {
        Some("2.99.0".to_owned())
    }
    fn wire_state(&self, _link_id: &str) -> Option<LinkWireState> {
        Some(LinkWireState::Connected)
    }
    fn is_link_idle(&self, link_id: &str) -> bool {
        *self.idle.get(link_id).unwrap_or(&false)
    }
    fn link_store(&self) -> LinkStore {
        self.store.clone()
    }
}

#[derive(Default)]
struct RecordingTimerDriver {
    next_id: u64,
    active: HashMap<u64, u64>,
}

impl TimerDriver for RecordingTimerDriver {
    fn arm(&mut self, delay_ms: u64) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.active.insert(id, delay_ms);
        id
    }
    fn disarm(&mut self, handle: u64) {
        self.active.remove(&handle);
    }
}

#[tokio::test]
async fn p16_12_scheduler_timers_async_backoff_and_over_64_chunking() {
    let clock = Arc::new(ManualLinkClock::new(0, 1_700_000_000_000));
    let mut sched = ChildOpsScheduler::new(clock.clone(), RecordingTimerDriver::default());
    let mut engine = ChildOpsEngine::new(clock.clone()).with_deterministic_ids(true);

    let rec = sample_link(
        "lnk_aaaa000000000001",
        "child1",
        LinkDirection::HubInitiated,
        Some(RemotePlatform::Posix),
    );
    let mut ctx = MockSchedulerCtx {
        store: make_store(vec![rec.clone()]),
        etag: "etag-2".to_owned(),
        synced: HashMap::new(),
        idle: HashMap::from([(rec.id.clone(), true)]),
        is_client: true,
        policy: ChildOpsPolicy {
            catalog_fanout: CatalogFanoutPolicy::Auto,
            child_codex_restart: ChildCodexRestartPolicy::AppServerWhenIdle,
        },
    };

    sched.start();
    assert_eq!(sched.timer().active.len(), 2);
    let delays: Vec<u64> = sched.timer().active.values().copied().collect();
    assert!(delays.contains(&CATALOG_POLL_MS));
    assert!(delays.contains(&QUIET_PERIOD_MS));

    // Client runtime operates 0 Children.
    assert!(
        sched
            .on_quiet_fire(&ctx, &mut engine)
            .submitted_jobs
            .is_empty()
    );

    // End-to-end async evaluate_and_drain records failures into exponential backoff (5m -> 10m -> ... -> 6h).
    ctx.is_client = false;
    let mut expected = BACKOFF_MIN_MS;
    for _ in 0..8 {
        let pass = sched
            .evaluate_and_drain(&ctx, &mut engine, |_, _| async {
                ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::SshFailed))
            })
            .await;
        assert_eq!(pass.submitted_jobs.len(), 1);
        assert_eq!(
            sched
                .backoff()
                .current_delay_ms(&rec.id, CATALOG_BACKOFF_KEY),
            Some(expected)
        );
        // Still blocked 1ms before expiry!
        clock.advance(expected - 1);
        let blocked = sched
            .evaluate_and_drain(&ctx, &mut engine, |_, _| async {
                ItemOutcome::simple(ChildItemState::Succeeded, None)
            })
            .await;
        assert!(blocked.submitted_jobs.is_empty());
        clock.advance(1);
        expected = expected.saturating_mul(2).min(BACKOFF_MAX_MS);
    }
    assert_eq!(
        sched
            .backoff()
            .current_delay_ms(&rec.id, CATALOG_BACKOFF_KEY),
        Some(BACKOFF_MAX_MS)
    );

    // >64 Children chunked cleanly without dropping any link (P1-2).
    let many: Vec<LinkRecord> = (0..70)
        .map(|i| {
            sample_link(
                &format!("lnk_10000000000000{i:02}"),
                &format!("n{i}"),
                LinkDirection::HubInitiated,
                Some(RemotePlatform::Posix),
            )
        })
        .collect();
    ctx.store = make_store(many);
    let pass_many = sched.evaluate(&ctx, &mut engine);
    let total_items: usize = pass_many.submitted_jobs.iter().map(|j| j.items.len()).sum();
    assert_eq!(total_items, 70);

    sched.stop();
    assert_eq!(sched.timer().active.len(), 0);
}
