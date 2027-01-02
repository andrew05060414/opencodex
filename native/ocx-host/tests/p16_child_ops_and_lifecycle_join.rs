use std::fs;
use std::path::PathBuf;

use ocx_host::link_runtime::child_ops::SshOutput;
use ocx_host::link_runtime::revoke_join::{
    ClientLinkState, EphemeralIssueRefusal, JOIN_CONFIRM_TTL_MS, JOIN_TUNNEL_PORT_MIN,
    JoinConfirmedHost, JoinFailureCode, JoinPort, LeaseError, LinkRetirementMode,
    ListenPidOwnership, MAX_EPHEMERAL_LEASES, claim_link_retirement, issue_ephemeral_lease,
    issue_ephemeral_lease_with_hooks, join_home, renew_ephemeral_lease, retirement_path_for,
    verify_lease_key,
};
use ocx_host::link_runtime::store::LinkStoreHandle;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ocx-join-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockJoinPort {
    now_ms: i64,
    sidecar: Option<ClientLinkState>,
    connected_link: Option<String>,
    listen_pids: Vec<u32>,
    listen_polls_before_bind: usize,
    revoked: Vec<String>,
    stopped_pids: Vec<u32>,
    enrolled: bool,
    fail_enroll: bool,
}

impl JoinPort for MockJoinPort {
    fn now_ms(&self) -> i64 {
        self.now_ms
    }
    fn read_sidecar(&self) -> Option<ClientLinkState> {
        self.sidecar.clone()
    }
    fn connected_link_id(&self) -> Option<String> {
        self.connected_link.clone()
    }
    fn choose_tunnel_port(&mut self) -> Result<u16, String> {
        Ok(JOIN_TUNNEL_PORT_MIN + 100)
    }
    fn run_remote_issue(
        &mut self,
        _: &str,
        _: &str,
        _: u16,
        _: Option<&[String]>,
    ) -> Result<SshOutput, String> {
        Ok(SshOutput {
            code: 0,
            stdout: format!(
                "{{\"linkId\":\"lnk_1111222233334444\",\"apiKeyId\":\"key_join1\",\"key\":\"ocx_data_{}\",\"listenerPort\":41100}}",
                "a".repeat(40)
            ),
            stderr: String::new(),
        })
    }
    fn run_remote_revoke(&mut self, _: &str, link_id: &str) -> bool {
        self.revoked.push(link_id.to_owned());
        true
    }
    fn write_sidecar(&mut self, state: &ClientLinkState) -> Result<(), String> {
        self.sidecar = Some(state.clone());
        Ok(())
    }
    fn clear_sidecar(&mut self, _: &str) -> Result<(), String> {
        self.sidecar = None;
        Ok(())
    }
    fn spawn_tunnel(&mut self, _: &ClientLinkState) -> Result<u32, String> {
        Ok(777)
    }
    fn tunnel_alive(&self, _: u32) -> bool {
        true
    }
    fn stop_tunnel(&mut self, pid: u32) {
        self.stopped_pids.push(pid);
    }
    fn scan_listen_pids(&self, _: u16) -> ListenPidOwnership {
        if self.listen_polls_before_bind > 0 {
            return ListenPidOwnership {
                ok: true,
                pids: Vec::new(),
            };
        }
        ListenPidOwnership {
            ok: true,
            pids: self.listen_pids.clone(),
        }
    }
    fn poll_wait_step(&mut self) -> bool {
        self.now_ms += 100;
        if self.listen_polls_before_bind > 0 {
            self.listen_polls_before_bind -= 1;
        }
        true
    }
    fn probe_readyz_unauth(&mut self, _: u16) -> Result<u16, String> {
        Ok(401)
    }
    fn probe_readyz_auth(&mut self, _: u16, _: &str) -> Result<u16, String> {
        Ok(200)
    }
    fn enroll_client(
        &mut self,
        _: u16,
        _: &ocx_host::link_runtime::revoke_join::IssuedLinkPayload,
        _: &[String],
    ) -> Result<(), String> {
        if self.fail_enroll {
            return Err("enroll failed".to_owned());
        }
        self.enrolled = true;
        Ok(())
    }
    fn schedule_restart(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn p16_32_child_initiated_join_squatter_guard_polling_ttl_and_rollback() {
    let mut port = MockJoinPort {
        now_ms: 1_700_000_000_000,
        sidecar: None,
        connected_link: None,
        listen_pids: vec![999],
        listen_polls_before_bind: 0,
        revoked: Vec::new(),
        stopped_pids: Vec::new(),
        enrolled: false,
        fail_enroll: false,
    };
    let expired = JoinConfirmedHost {
        alias: "hub1".to_owned(),
        fingerprint: "SHA256:abcdefghijklmnop1234567890".to_owned(),
        probed_at_ms: port.now_ms - JOIN_CONFIRM_TTL_MS - 1,
    };
    assert_eq!(
        join_home("hub1", "laptop", Some(&expired), None, &mut port)
            .unwrap_err()
            .code,
        JoinFailureCode::HostConfirmationExpired
    );

    let fresh = JoinConfirmedHost {
        alias: "hub1".to_owned(),
        fingerprint: "SHA256:abcdefghijklmnop1234567890".to_owned(),
        probed_at_ms: port.now_ms,
    };
    assert_eq!(
        join_home("hub1", "laptop", Some(&fresh), None, &mut port)
            .unwrap_err()
            .code,
        JoinFailureCode::JoinTunnelFailed
    );
    assert_eq!(port.revoked, vec!["lnk_1111222233334444"]);
    assert!(port.sidecar.is_none());

    port.listen_pids = vec![777];
    port.listen_polls_before_bind = 2;
    let ok = join_home("hub1", "laptop", Some(&fresh), None, &mut port).expect("join ok");
    assert_eq!(ok.link_id, "lnk_1111222233334444");
    assert!(port.enrolled);
    assert!(port.stopped_pids.contains(&777));
}

#[test]
fn p16_32_ephemeral_lease_key_never_persisted_renewal_retirement_guard_and_cap() {
    let dir = tmp_dir("lease");
    let store_handle = LinkStoreHandle::new(dir.join("links.json"));
    let now = 1_700_000_000_000;

    let issued =
        issue_ephemeral_lease(&store_handle, "ci-runner-1", 1, 120, 41250, now).expect("issue");
    let raw_key = issued.key.as_str().to_owned();
    assert!(raw_key.starts_with("ocx_data_"));
    assert!(
        !fs::read_to_string(dir.join("links.json"))
            .unwrap()
            .contains(&raw_key)
    );

    let loaded = store_handle.load().unwrap();
    let rec = loaded
        .store
        .links
        .iter()
        .find(|l| l.id == issued.link_id)
        .unwrap();
    assert!(verify_lease_key(rec, &raw_key, now + 10_000));
    assert!(!verify_lease_key(rec, &raw_key, now + 121_000));

    let renewed = renew_ephemeral_lease(
        Some(&dir),
        &store_handle,
        &issued.link_id,
        1,
        300,
        now + 50_000,
    )
    .expect("renew");
    assert_ne!(renewed.lease.expires_at, issued.lease.expires_at);
    assert!(matches!(
        renew_ephemeral_lease(
            Some(&dir),
            &store_handle,
            &issued.link_id,
            2,
            300,
            now + 50_000
        ),
        Err(LeaseError::Refused(
            EphemeralIssueRefusal::GenerationMismatch
        ))
    ));

    let loaded_now = store_handle.load().unwrap();
    let rec_now = loaded_now
        .store
        .links
        .iter()
        .find(|l| l.id == issued.link_id)
        .unwrap();
    let receipt = claim_link_retirement(
        &dir,
        rec_now,
        &loaded_now.store,
        Some(LinkRetirementMode::Force),
        None,
    )
    .expect("claim");
    assert!(matches!(
        issue_ephemeral_lease(&store_handle, "ci-runner-1", 2, 120, 41251, now),
        Err(LeaseError::Refused(
            EphemeralIssueRefusal::RetirementInProgress
        ))
    ));
    assert!(matches!(
        renew_ephemeral_lease(
            Some(&dir),
            &store_handle,
            &issued.link_id,
            1,
            300,
            now + 60_000
        ),
        Err(LeaseError::Refused(
            EphemeralIssueRefusal::RetirementInProgress
        ))
    ));
    let _ = fs::remove_file(retirement_path_for(&dir, &receipt.link.id).unwrap());

    let mut closed_replaced = Vec::new();
    let gen2 = issue_ephemeral_lease_with_hooks(
        Some(&dir),
        &store_handle,
        "ci-runner-1",
        2,
        120,
        41251,
        now,
        None,
        |old_id| closed_replaced.push(old_id.to_owned()),
    )
    .expect("replace gen2");
    assert_eq!(
        gen2.replaced_link_id.as_deref(),
        Some(issued.link_id.as_str())
    );
    assert_eq!(closed_replaced, vec![issued.link_id]);

    for i in 2..=MAX_EPHEMERAL_LEASES {
        issue_ephemeral_lease(
            &store_handle,
            &format!("ci-runner-{i}"),
            1,
            120,
            41250 + i as u16,
            now,
        )
        .expect("within cap");
    }
    assert!(matches!(
        issue_ephemeral_lease(&store_handle, "ci-runner-overflow", 1, 120, 41399, now),
        Err(LeaseError::Refused(EphemeralIssueRefusal::LeaseLimit))
    ));
    let _ = fs::remove_dir_all(&dir);
}
