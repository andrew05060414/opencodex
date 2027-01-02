use std::fs;
use std::path::PathBuf;

use ocx_host::link_runtime::revoke_join::{
    LinkRetirementMode, OperationState, RemoteCleanupOutcome, RevokeCrashPoint, RevokeError,
    RevokePort, RevokeRequest, claim_link_retirement, disown_link_retirement,
    execute_revoke_transaction, is_revoked_device_blocked, issue_ephemeral_lease,
    operations_journal_path, read_link_retirement, read_operations_journal, revoke_suspends_link,
};
use ocx_host::link_runtime::store::{
    LINK_STORE_VERSION, LinkChildKind, LinkDirection, LinkRecord, LinkStore, LinkStoreHandle,
    RemotePlatform,
};
use ocx_host::link_runtime::tombstones::TombstoneStoreHandle;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ocx-revoke-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn hub_ephemeral_record(id: &str, alias: &str) -> LinkRecord {
    LinkRecord {
        id: id.to_owned(),
        alias: alias.to_owned(),
        direction: LinkDirection::HubInitiated,
        host_key_fingerprint: Some("SHA256:abcdefghijklmnop1234567890".to_owned()),
        tunnel_port: 41200,
        api_key_id: format!("key_{alias}"),
        created_at: "2027-01-01T00:00:00.000Z".to_owned(),
        remote_platform: Some(RemotePlatform::Posix),
        child_kind: Some(LinkChildKind::Ephemeral),
        routes: None,
        explicit_route: None,
        exclusive: None,
        lease: None,
        overrides: None,
    }
}

struct MockRevokePort {
    now_ms: i64,
    cleanup_outcome: RemoteCleanupOutcome,
    cleanup_calls: usize,
    stopped: Vec<String>,
    restarted: Vec<String>,
    revoked_keys: Vec<String>,
    events: Vec<String>,
    crash: Option<RevokeCrashPoint>,
    key_is_intact: bool,
}

impl RevokePort for MockRevokePort {
    fn now_ms(&self) -> i64 {
        self.now_ms
    }
    fn stop_tunnel(&mut self, link_id: &str) {
        self.stopped.push(link_id.to_owned());
        self.events.push(format!("stop:{link_id}"));
    }
    fn restart_tunnel(&mut self, link_id: &str) {
        self.restarted.push(link_id.to_owned());
        self.events.push(format!("restart:{link_id}"));
    }
    fn run_remote_cleanup(&mut self, _: &LinkRecord, _: bool) -> RemoteCleanupOutcome {
        self.cleanup_calls += 1;
        self.events.push("cleanup".to_owned());
        self.cleanup_outcome.clone()
    }
    fn revoke_api_key(&mut self, api_key_id: &str) -> bool {
        self.revoked_keys.push(api_key_id.to_owned());
        self.key_is_intact = false;
        self.events.push(format!("key_revoke:{api_key_id}"));
        true
    }
    fn key_intact(&self, _: &LinkRecord) -> bool {
        self.key_is_intact
    }
    fn close_link_websockets(&mut self, link_id: &str, code: u16, _: &str) {
        self.events.push(format!("ws_close:{link_id}:{code}"));
    }
    fn crash_point(&self) -> Option<RevokeCrashPoint> {
        self.crash
    }
}

#[test]
fn p16_32_crash_safe_revoke_recovery_ws4401_ordering_and_purge_receipt() {
    for pre_receipt_crash in [
        RevokeCrashPoint::AfterJournalOpen,
        RevokeCrashPoint::AfterTunnelStop,
        RevokeCrashPoint::AfterRemoteCleanup,
    ] {
        let dir = tmp_dir(&format!("pre-{pre_receipt_crash:?}"));
        let store_handle = LinkStoreHandle::new(dir.join("links.json"));
        let tombstones = TombstoneStoreHandle::new(dir.join("tombstones.json"));
        let rec = hub_ephemeral_record("lnk_1000000000000001", "node1");
        let rev0 = store_handle.load().unwrap();
        store_handle
            .compare_and_swap(
                rev0.revision,
                &LinkStore {
                    version: LINK_STORE_VERSION,
                    listener_port: Some(41100),
                    links: vec![rec.clone()],
                },
            )
            .unwrap();
        let mut port = MockRevokePort {
            now_ms: 1_700_000_000_000,
            cleanup_outcome: RemoteCleanupOutcome::Succeeded { purged: true },
            cleanup_calls: 0,
            stopped: Vec::new(),
            restarted: Vec::new(),
            revoked_keys: Vec::new(),
            events: Vec::new(),
            crash: Some(pre_receipt_crash),
            key_is_intact: true,
        };
        let req = RevokeRequest {
            link_id: rec.id.clone(),
            force: false,
            purge: true,
            operation_id: Some("op-pre-1".to_owned()),
        };
        assert!(matches!(
            execute_revoke_transaction(&dir, &store_handle, &tombstones, &req, &mut port),
            Err(RevokeError::SimulatedCrash(_))
        ));
        let cleanups_before_retry = port.cleanup_calls;
        port.crash = None;
        assert!(matches!(
            execute_revoke_transaction(&dir, &store_handle, &tombstones, &req, &mut port),
            Err(RevokeError::OperationRecoveredUnknown)
        ));
        assert_eq!(port.cleanup_calls, cleanups_before_retry);
        let journal = read_operations_journal(&operations_journal_path(&dir)).unwrap();
        assert_eq!(journal.operations[0].state, OperationState::Unknown);
        assert!(revoke_suspends_link(&journal, &rec.id));
        let _ = fs::remove_dir_all(&dir);
    }

    for post_receipt_crash in [
        RevokeCrashPoint::AfterReceiptClaim,
        RevokeCrashPoint::AfterKeyRevoke,
        RevokeCrashPoint::AfterRecordDelete,
        RevokeCrashPoint::AfterWsClose,
    ] {
        let dir = tmp_dir(&format!("post-{post_receipt_crash:?}"));
        let store_handle = LinkStoreHandle::new(dir.join("links.json"));
        let tombstones = TombstoneStoreHandle::new(dir.join("tombstones.json"));
        let rec = hub_ephemeral_record("lnk_2000000000000002", "node2");
        let rev0 = store_handle.load().unwrap();
        store_handle
            .compare_and_swap(
                rev0.revision,
                &LinkStore {
                    version: LINK_STORE_VERSION,
                    listener_port: Some(41100),
                    links: vec![rec.clone()],
                },
            )
            .unwrap();
        let mut port = MockRevokePort {
            now_ms: 1_700_000_000_000,
            cleanup_outcome: RemoteCleanupOutcome::Succeeded { purged: true },
            cleanup_calls: 0,
            stopped: Vec::new(),
            restarted: Vec::new(),
            revoked_keys: Vec::new(),
            events: Vec::new(),
            crash: Some(post_receipt_crash),
            key_is_intact: true,
        };
        let req = RevokeRequest {
            link_id: rec.id.clone(),
            force: false,
            purge: true,
            operation_id: Some("op-post-1".to_owned()),
        };
        assert!(matches!(
            execute_revoke_transaction(&dir, &store_handle, &tombstones, &req, &mut port),
            Err(RevokeError::SimulatedCrash(_))
        ));
        if post_receipt_crash == RevokeCrashPoint::AfterRecordDelete {
            assert!(store_handle.load().unwrap().store.links.is_empty());
            assert!(!port.events.iter().any(|e| e.starts_with("ws_close:")));
        }

        port.crash = None;
        let done = execute_revoke_transaction(&dir, &store_handle, &tombstones, &req, &mut port)
            .expect("resume after receipt claim");
        assert!(!done.replayed);
        assert_eq!(done.ws_closed_code, Some(4401));
        assert!(done.purge_receipt.as_ref().is_some_and(|p| p.purged));
        assert!(store_handle.load().unwrap().store.links.is_empty());
        assert!(read_link_retirement(&dir, &rec.id).unwrap().is_none());

        let before = port.cleanup_calls;
        let replayed =
            execute_revoke_transaction(&dir, &store_handle, &tombstones, &req, &mut port)
                .expect("replay");
        assert!(replayed.replayed);
        assert!(replayed.purge_receipt.as_ref().is_some_and(|p| p.purged));
        assert_eq!(port.cleanup_calls, before);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn p16_32_failed_cleanup_tunnel_policy_reown_force_takeover_and_ephemeral_revoke() {
    let dir = tmp_dir("policy");
    let store_handle = LinkStoreHandle::new(dir.join("links.json"));
    let tombstones = TombstoneStoreHandle::new(dir.join("tombstones.json"));
    let rec = hub_ephemeral_record("lnk_3000000000000003", "node3");
    let rev0 = store_handle.load().unwrap();
    store_handle
        .compare_and_swap(
            rev0.revision,
            &LinkStore {
                version: LINK_STORE_VERSION,
                listener_port: Some(41100),
                links: vec![rec.clone()],
            },
        )
        .unwrap();

    let mut port = MockRevokePort {
        now_ms: 1_700_000_000_000,
        cleanup_outcome: RemoteCleanupOutcome::FailedAttempted {
            code: "ssh_timeout".to_owned(),
        },
        cleanup_calls: 0,
        stopped: Vec::new(),
        restarted: Vec::new(),
        revoked_keys: Vec::new(),
        events: Vec::new(),
        crash: None,
        key_is_intact: true,
    };

    assert!(matches!(
        execute_revoke_transaction(
            &dir,
            &store_handle,
            &tombstones,
            &RevokeRequest {
                link_id: rec.id.clone(),
                force: true,
                purge: true,
                operation_id: None,
            },
            &mut port,
        ),
        Err(RevokeError::InvalidRequest(_))
    ));

    let err = execute_revoke_transaction(
        &dir,
        &store_handle,
        &tombstones,
        &RevokeRequest {
            link_id: rec.id.clone(),
            force: false,
            purge: false,
            operation_id: None,
        },
        &mut port,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        RevokeError::RemoteCleanupFailed {
            tunnel_restored: true,
            ..
        }
    ));
    assert!(port.revoked_keys.is_empty());

    let jreq = RevokeRequest {
        link_id: rec.id.clone(),
        force: false,
        purge: false,
        operation_id: Some("op-jfail".to_owned()),
    };
    assert!(matches!(
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &jreq, &mut port),
        Err(RevokeError::RemoteCleanupFailed {
            tunnel_restored: false,
            ..
        })
    ));
    let before_replay = port.cleanup_calls;
    assert!(matches!(
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &jreq, &mut port),
        Err(RevokeError::RemoteCleanupFailed {
            tunnel_restored: false,
            ..
        })
    ));
    assert_eq!(port.cleanup_calls, before_replay);

    let forced = execute_revoke_transaction(
        &dir,
        &store_handle,
        &tombstones,
        &RevokeRequest {
            link_id: rec.id.clone(),
            force: true,
            purge: false,
            operation_id: None,
        },
        &mut port,
    )
    .expect("force revoke");
    assert_eq!(forced.ws_closed_code, Some(4401));
    let journal = read_operations_journal(&operations_journal_path(&dir)).unwrap();
    assert!(is_revoked_device_blocked(
        &rec.id,
        1_700_000_000_000,
        &store_handle,
        &tombstones,
        &journal
    ));

    // Ephemeral lease revoke: purge refused; normal revoke skips revoke_api_key, deletes record,
    // closes WS 4401, and blocks resurrection!
    let lease = issue_ephemeral_lease(&store_handle, "eph-dev", 1, 120, 41260, 1_700_000_000_000)
        .expect("lease");
    assert!(matches!(
        execute_revoke_transaction(
            &dir,
            &store_handle,
            &tombstones,
            &RevokeRequest {
                link_id: lease.link_id.clone(),
                force: false,
                purge: true,
                operation_id: None,
            },
            &mut port,
        ),
        Err(RevokeError::InvalidRequest(_))
    ));
    let keys_before = port.revoked_keys.len();
    let eph_done = execute_revoke_transaction(
        &dir,
        &store_handle,
        &tombstones,
        &RevokeRequest {
            link_id: lease.link_id.clone(),
            force: false,
            purge: false,
            operation_id: Some("op-eph-revoke".to_owned()),
        },
        &mut port,
    )
    .expect("ephemeral revoke");
    assert_eq!(eph_done.ws_closed_code, Some(4401));
    assert_eq!(port.revoked_keys.len(), keys_before);

    // Integration test (P1-3): plain --force takeover -> crash -> retry fences Open former_owner
    // to Unknown before clearing receipt; former owner reown succeeds while listed & key_intact,
    // and refuses with ReceiptConflict once key is revoked or record deleted!
    let rec2 = hub_ephemeral_record("lnk_4000000000000004", "node4");
    let rev2 = store_handle.load().unwrap();
    store_handle
        .compare_and_swap(
            rev2.revision,
            &LinkStore {
                version: LINK_STORE_VERSION,
                listener_port: Some(41100),
                links: vec![rec2.clone()],
            },
        )
        .unwrap();
    port.cleanup_outcome = RemoteCleanupOutcome::Succeeded { purged: false };
    port.key_is_intact = true;
    port.crash = Some(RevokeCrashPoint::AfterReceiptClaim);
    let op_owner_req = RevokeRequest {
        link_id: rec2.id.clone(),
        force: false,
        purge: false,
        operation_id: Some("op-owner-1".to_owned()),
    };
    assert!(matches!(
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &op_owner_req, &mut port),
        Err(RevokeError::SimulatedCrash(
            RevokeCrashPoint::AfterReceiptClaim
        ))
    ));

    // Plain --force takes over (disowns op-owner-1) and crashes at AfterTunnelStop BEFORE key revoke!
    port.crash = Some(RevokeCrashPoint::AfterTunnelStop);
    let plain_force = RevokeRequest {
        link_id: rec2.id.clone(),
        force: true,
        purge: false,
        operation_id: None,
    };
    assert!(matches!(
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &plain_force, &mut port),
        Err(RevokeError::SimulatedCrash(
            RevokeCrashPoint::AfterTunnelStop
        ))
    ));
    let disowned_disk = read_link_retirement(&dir, &rec2.id)
        .unwrap()
        .expect("disowned");
    assert_eq!(disowned_disk.operation_id, None);
    assert_eq!(disowned_disk.former_owner.as_deref(), Some("op-owner-1"));

    // While record listed & key_intact == false, former owner MUST be refused (ReceiptConflict).
    port.crash = None;
    port.key_is_intact = false;
    assert!(matches!(
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &op_owner_req, &mut port),
        Err(RevokeError::ReceiptConflict)
    ));

    // Retried plain --force finishes delete, fences displaced op-owner-1 to Unknown, and clears receipt!
    let takeover_done =
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &plain_force, &mut port)
            .expect("retry plain force");
    assert_eq!(takeover_done.ws_closed_code, Some(4401));
    assert!(read_link_retirement(&dir, &rec2.id).unwrap().is_none());
    let j_after = read_operations_journal(&operations_journal_path(&dir)).unwrap();
    let fenced_op = j_after
        .operations
        .iter()
        .find(|o| o.operation_id == "op-owner-1")
        .expect("fenced owner entry");
    assert_eq!(fenced_op.state, OperationState::Unknown);

    // Former owner reown through execute_revoke_transaction succeeds while listed & key_intact,
    // and is refused once record is deleted!
    let rec3 = hub_ephemeral_record("lnk_5000000000000005", "node5");
    let rev3 = store_handle.load().unwrap();
    let store3 = LinkStore {
        version: LINK_STORE_VERSION,
        listener_port: Some(41100),
        links: vec![rec3.clone()],
    };
    store_handle
        .compare_and_swap(rev3.revision, &store3)
        .unwrap();
    let op_reown_req = RevokeRequest {
        link_id: rec3.id.clone(),
        force: false,
        purge: false,
        operation_id: Some("op-reown-1".to_owned()),
    };
    port.key_is_intact = true;
    port.crash = Some(RevokeCrashPoint::AfterReceiptClaim);
    assert!(matches!(
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &op_reown_req, &mut port),
        Err(RevokeError::SimulatedCrash(
            RevokeCrashPoint::AfterReceiptClaim
        ))
    ));
    let r3 = read_link_retirement(&dir, &rec3.id).unwrap().unwrap();
    let _ = disown_link_retirement(&dir, &r3).unwrap().unwrap();
    port.crash = None;
    let reowned_done =
        execute_revoke_transaction(&dir, &store_handle, &tombstones, &op_reown_req, &mut port)
            .expect("reown via execute_revoke_transaction");
    assert_eq!(reowned_done.ws_closed_code, Some(4401));

    // Post-delete disowned receipt MUST refuse former_owner reown with ReceiptConflict.
    let rec4 = hub_ephemeral_record("lnk_6000000000000006", "node6");
    let rev4 = store_handle.load().unwrap();
    let store4 = LinkStore {
        version: LINK_STORE_VERSION,
        listener_port: Some(41100),
        links: vec![rec4.clone()],
    };
    store_handle
        .compare_and_swap(rev4.revision, &store4)
        .unwrap();
    let c4 = claim_link_retirement(
        &dir,
        &rec4,
        &store4,
        Some(LinkRetirementMode::Force),
        Some("op-dead-owner"),
    )
    .unwrap();
    let _ = disown_link_retirement(&dir, &c4).unwrap().unwrap();
    let rev4b = store_handle.load().unwrap();
    store_handle
        .compare_and_swap(
            rev4b.revision,
            &LinkStore {
                version: LINK_STORE_VERSION,
                listener_port: Some(41100),
                links: Vec::new(),
            },
        )
        .unwrap();
    assert!(matches!(
        execute_revoke_transaction(
            &dir,
            &store_handle,
            &tombstones,
            &RevokeRequest {
                link_id: rec4.id.clone(),
                force: true,
                purge: false,
                operation_id: Some("op-dead-owner".to_owned()),
            },
            &mut port,
        ),
        Err(RevokeError::ReceiptConflict)
    ));
    let _ = fs::remove_dir_all(&dir);
}
