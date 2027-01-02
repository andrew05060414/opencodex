use std::fs;

use ocx_host::link_runtime::child_ops::{
    ApplySshRequest, ChildItemState, ChildObservation, ChildReason, ChildTrigger, DEB_UNCHANGED,
    DESKTOP_UNCHANGED, FullUpdatePort, InstallKind, LinkWireState, ObservationSource, ObserveInput,
    ObserveOutcome, ObservePort, PeerReport, PendingUpdateRecovery, ReplantArtifact,
    ReplantContractPort, ReplantSwapResult, SshOutput, SshTransportError, SyncState, SyncVerdict,
    UpdateRoute, classify_desktop_apply, classify_desktop_check, classify_replant,
    classify_update_apply, execute_replant_contract, guard_home_downgrade, map_update_apply_exit,
    observe_child, parse_replant_report, run_full_install_update, run_replant_item,
    windows_local_update_route,
};
use ocx_host::link_runtime::crypto_codec::hex_encode_lower;
use ocx_host::link_runtime::fs_io::sha256_bytes;
use ocx_host::link_runtime::store::{LinkChildKind, LinkDirection, LinkRecord, RemotePlatform};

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

#[test]
fn p16_13_replant_symlink_guard_rollback_verify_exit_codes_0_to_8_and_ssh_255() {
    let dir = std::env::temp_dir().join(format!("ocx-replant-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let plant = dir.join("ocx-child");
    let staged = dir.join(".ocx-child.staged-1");
    let backup = dir.join(".ocx-child.old-1");
    let old_bytes = b"old-binary-v1";
    let new_bytes = b"new-binary-v2";
    let old_sha = hex_encode_lower(&sha256_bytes(old_bytes));
    let new_sha = hex_encode_lower(&sha256_bytes(new_bytes));
    fs::write(&plant, old_bytes).unwrap();
    fs::write(&staged, new_bytes).unwrap();

    // Missing idle lock and digest mismatch refuse without modifying plant.
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &new_sha, false, |_, _| true),
        ReplantSwapResult::Refused {
            exit_code: 6,
            reason: ChildReason::ReplantRelayBusy
        }
    );
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &"f".repeat(64), true, |_, _| true),
        ReplantSwapResult::Refused {
            exit_code: 4,
            reason: ChildReason::ReplantStagedDigestMismatch
        }
    );

    // Symlink on staged path refuses with exit 3 (P0-12).
    #[cfg(unix)]
    {
        let sym_staged = dir.join(".ocx-child.staged-sym");
        std::os::unix::fs::symlink(&staged, &sym_staged).unwrap();
        assert_eq!(
            execute_replant_contract(&plant, &sym_staged, &backup, &new_sha, true, |_, _| true),
            ReplantSwapResult::Refused {
                exit_code: 3,
                reason: ChildReason::ReplantRefused
            }
        );
    }

    // Identical binary returns UpToDate (or Failed(ReplantRelayDown) if unhealthy) without swapping.
    fs::write(&staged, old_bytes).unwrap();
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &old_sha, true, |_, _| false),
        ReplantSwapResult::Failed {
            reason: ChildReason::ReplantRelayDown
        }
    );
    fs::write(&staged, old_bytes).unwrap();
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &old_sha, true, |_, _| true),
        ReplantSwapResult::UpToDate {
            sha256: old_sha.clone()
        }
    );

    // Post-swap verify failure rolls back AND verifies post-rollback health!
    fs::write(&staged, new_bytes).unwrap();
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &new_sha, true, |p, sha| {
            // Fail new_sha, succeed on restored old_sha!
            sha == old_sha && hex_encode_lower(&sha256_bytes(&fs::read(p).unwrap())) == old_sha
        }),
        ReplantSwapResult::RolledBack {
            restored_sha256: old_sha.clone()
        }
    );
    assert_eq!(fs::read(&plant).unwrap(), old_bytes);

    // If post-rollback verify ALSO fails -> Failed(ReplantRelayDown).
    fs::write(&staged, new_bytes).unwrap();
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &new_sha, true, |_, _| false),
        ReplantSwapResult::Failed {
            reason: ChildReason::ReplantRelayDown
        }
    );

    // Successful swap replaces plant and removes backup.
    fs::write(&plant, old_bytes).unwrap();
    fs::write(&staged, new_bytes).unwrap();
    assert_eq!(
        execute_replant_contract(&plant, &staged, &backup, &new_sha, true, |p, sha| {
            hex_encode_lower(&sha256_bytes(&fs::read(p).unwrap())) == sha
        }),
        ReplantSwapResult::Replanted {
            sha256: new_sha.clone()
        }
    );
    assert_eq!(fs::read(&plant).unwrap(), new_bytes);
    assert!(!backup.exists());
    let _ = fs::remove_dir_all(&dir);

    // parse_replant_report ignores malformed JSON line before valid report and drops +source builds.
    let multi_line = format!(
        "{{\"schema\":\"ocx-child-replant/1\"}}\n{{\"schema\":\"ocx-child-replant/1\",\"outcome\":\"replanted\",\"reason\":null,\"toSha256\":\"{new_sha}\",\"buildVersion\":\"2.99.0+source\"}}\n"
    );
    let parsed = parse_replant_report(&multi_line).expect("parsed");
    assert_eq!(
        parsed.build_version, None,
        "+source build must stay unknown"
    );

    // SSH 255 even after replanted stdout flushed -> Uncertain(SshFailed) (P1-11).
    let ok_json = format!(
        "{{\"schema\":\"ocx-child-replant/1\",\"outcome\":\"replanted\",\"reason\":null,\"toSha256\":\"{new_sha}\",\"buildVersion\":\"2.99.0\"}}"
    );
    assert_eq!(
        classify_replant(
            &SshOutput {
                code: 255,
                stdout: ok_json.clone(),
                stderr: String::new()
            },
            &new_sha
        )
        .state,
        ChildItemState::Uncertain
    );
    // Refused/Failed reports MUST NOT attach to_version, and unknown exit-6 refusal -> Refused!
    let unk_exit6 = classify_replant(
        &SshOutput {
            code: 6,
            stdout: "{\"schema\":\"ocx-child-replant/1\",\"outcome\":\"refused\",\"reason\":\"plant-in-use-lock-unavailable\",\"toSha256\":null,\"buildVersion\":\"2.99.0\"}".to_owned(),
            stderr: String::new(),
        },
        &new_sha,
    );
    assert_eq!(unk_exit6.state, ChildItemState::Refused);
    assert_eq!(unk_exit6.reason, Some(ChildReason::ReplantRefused));
    assert_eq!(unk_exit6.to_version, None);

    // Exit codes 0..=8 + 255 without report.
    for (code, expected_state, expected_reason) in [
        (1, ChildItemState::Failed, ChildReason::ReplantStagingFailed),
        (
            2,
            ChildItemState::Failed,
            ChildReason::ReplantUnsupportedBuild,
        ),
        (3, ChildItemState::Refused, ChildReason::ReplantRefused),
        (
            4,
            ChildItemState::Refused,
            ChildReason::ReplantStagedDigestMismatch,
        ),
        (5, ChildItemState::Refused, ChildReason::ChildLinkMismatch),
        (6, ChildItemState::Busy, ChildReason::ReplantRelayBusy),
        (7, ChildItemState::Failed, ChildReason::ReplantRolledBack),
        (
            8,
            ChildItemState::Refused,
            ChildReason::ReplantRecordUnreadable,
        ),
        (255, ChildItemState::Uncertain, ChildReason::SshFailed),
    ] {
        let out = classify_replant(
            &SshOutput {
                code,
                stdout: String::new(),
                stderr: String::new(),
            },
            &new_sha,
        );
        assert_eq!(out.state, expected_state, "exit code {code}");
        assert_eq!(out.reason, Some(expected_reason), "exit code {code}");
    }
}

struct MockReplantPort {
    events: Vec<&'static str>,
    forget_ok: bool,
    ssh_result: Result<SshOutput, SshTransportError>,
}

impl ReplantContractPort for MockReplantPort {
    fn wire_state(&self, _link_id: &str) -> Option<LinkWireState> {
        Some(LinkWireState::Connected)
    }
    fn activity_in_flight(&self, _link_id: &str) -> Option<usize> {
        Some(0)
    }
    fn detect_platform(&mut self, r: &LinkRecord) -> Result<RemotePlatform, SshTransportError> {
        Ok(r.remote_platform.unwrap_or(RemotePlatform::Posix))
    }
    fn inspect_remote_runtime(
        &mut self,
        _r: &LinkRecord,
    ) -> Result<Option<(bool, Option<String>)>, SshTransportError> {
        Ok(Some((true, Some("x86_64-unknown-linux-gnu".to_owned()))))
    }
    fn resolve_build(&mut self, _triple: &str) -> Option<ReplantArtifact> {
        let bytes = b"verified-ocx-child".to_vec();
        let sha256 = hex_encode_lower(&sha256_bytes(&bytes));
        Some(ReplantArtifact { sha256, bytes })
    }
    fn forget_build(&mut self, _link_id: &str) -> bool {
        self.events.push("forget_build");
        self.forget_ok
    }
    fn run_replant_ssh(
        &mut self,
        _r: &LinkRecord,
        _a: &ReplantArtifact,
        _ign: bool,
    ) -> Result<SshOutput, SshTransportError> {
        self.events.push("replant_ssh");
        self.ssh_result.clone()
    }
    fn record_installed_version(&mut self, _link_id: &str, _v: &str) {}
}

struct MockFullUpdatePort {
    suppressed: Option<String>,
    recovery: Option<PendingUpdateRecovery>,
    recorded_versions: Vec<String>,
    seen_plan_tokens: Vec<Option<String>>,
    plan_token_to_emit: String,
    post_sync_calls: usize,
    retry_waits: Vec<u64>,
    apply_res: Result<SshOutput, SshTransportError>,
    first_post_sync_updating: bool,
}

impl FullUpdatePort for MockFullUpdatePort {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }
    fn home_version(&self) -> &str {
        "2.99.0"
    }
    fn is_idle(&self, _id: &str) -> bool {
        true
    }
    fn suppressed_target(&self, _id: &str) -> Option<String> {
        self.suppressed.clone()
    }
    fn set_suppressed_target(&mut self, _id: &str, target: Option<&str>) {
        self.suppressed = target.map(ToOwned::to_owned);
    }
    fn record_pending_recovery(&mut self, _id: &str, rec: PendingUpdateRecovery) {
        self.recovery = Some(rec);
    }
    fn record_installed_version(&mut self, _id: &str, v: &str) {
        self.recorded_versions.push(v.to_owned());
    }
    fn forget_build(&mut self, _id: &str) -> bool {
        true
    }
    fn observe_fresh(&mut self, record: &LinkRecord) -> Option<ObserveOutcome> {
        struct PlanOnlyPort {
            token: String,
        }
        impl ObservePort for PlanOnlyPort {
            fn peer_report(&self, _: &str) -> PeerReport {
                PeerReport {
                    version: None,
                    observed_at: None,
                }
            }
            fn detect_platform(
                &mut self,
                r: &LinkRecord,
            ) -> Result<RemotePlatform, SshTransportError> {
                Ok(r.remote_platform.unwrap_or(RemotePlatform::Posix))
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
                        "ocx-fanout:stdout-begin\n{{\"schema\":\"ocx.update.plan/1\",\"currentVersion\":\"2.98.0\",\"targetVersion\":\"{home}\",\"installer\":\"bun\",\"runtimeOwner\":\"service\",\"servingPath\":\"/opt/ocx\",\"cliPath\":\"/opt/ocx\",\"canApply\":true,\"restartRequired\":true,\"planToken\":\"{}\",\"updateInFlight\":false,\"mutationBoundMs\":60000}}",
                        self.token
                    ),
                    stderr: "ocx-fanout:selected:2.98.0\nocx-fanout:child-now:1700000000000\n"
                        .to_owned(),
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
        let mut p = PlanOnlyPort {
            token: self.plan_token_to_emit.clone(),
        };
        Some(observe_child(
            record,
            &ObserveInput {
                home_version: "2.99.0".to_owned(),
                now_ms: 1_700_000_000_000,
            },
            &mut p,
        ))
    }
    fn run_identity_sync(&mut self, _: &LinkRecord, _: RemotePlatform) -> SyncVerdict {
        SyncVerdict {
            state: SyncState::Synced,
            reason: None,
            executable_is_ocx_child: false,
            restart_withheld: false,
        }
    }
    fn run_apply_ssh(
        &mut self,
        _: &LinkRecord,
        req: &ApplySshRequest<'_>,
    ) -> Result<SshOutput, SshTransportError> {
        self.seen_plan_tokens
            .push(req.plan_token.map(ToOwned::to_owned));
        self.apply_res.clone()
    }
    fn run_post_update_sync(&mut self, _: &LinkRecord) -> SyncVerdict {
        self.post_sync_calls += 1;
        if self.first_post_sync_updating && self.post_sync_calls == 1 {
            return SyncVerdict {
                state: SyncState::Failed,
                reason: Some(ChildReason::ChildUpdating),
                executable_is_ocx_child: false,
                restart_withheld: false,
            };
        }
        SyncVerdict {
            state: SyncState::Synced,
            reason: None,
            executable_is_ocx_child: false,
            restart_withheld: false,
        }
    }
    fn wait_post_update_retry(&mut self, wait_ms: u64) {
        self.retry_waits.push(wait_ms);
    }
}

#[test]
fn p16_13_full_install_cli_desktop_exit_codes_no_fabricated_version_and_downgrade_guard() {
    // CLI exit codes {0, 10, 11, 12, 64}, including expanded closed exit-10 / exit-12 tokens.
    let ok_null_ver = r#"{"schema":"ocx.update.result/1","applied":true,"fromVersion":"2.98.0","toVersion":null,"installer":"bun","restarted":true,"healthy":true,"rolledBack":false}"#;
    assert_eq!(
        map_update_apply_exit(0, ok_null_ver).state,
        ChildItemState::Succeeded
    );
    let plan_changed = r#"{"schema":"ocx.update.result/1","applied":false,"fromVersion":"2.98.0","toVersion":null,"installer":"bun","restarted":false,"healthy":true,"rolledBack":false,"error":"plan-changed"}"#;
    assert_eq!(
        map_update_apply_exit(10, plan_changed).reason,
        Some(ChildReason::PlanChanged)
    );
    let rt_unverified = r#"{"schema":"ocx.update.result/1","applied":true,"fromVersion":"2.98.0","toVersion":null,"installer":"bun","restarted":true,"healthy":false,"rolledBack":false,"error":"runtime-unverified"}"#;
    let v12 = map_update_apply_exit(12, rt_unverified);
    assert_eq!(v12.state, ChildItemState::Uncertain);
    assert_eq!(v12.reason, Some(ChildReason::RuntimeUnverified));
    assert_eq!(
        map_update_apply_exit(64, "").reason,
        Some(ChildReason::ContractUsage)
    );
    assert_eq!(
        classify_update_apply(&SshOutput {
            code: 255,
            stdout: String::new(),
            stderr: String::new()
        })
        .state,
        ChildItemState::Uncertain
    );

    // Desktop macOS & Linux .deb headless check & apply.
    let sha = "a".repeat(64);
    let deb_check = SshOutput {
        code: 0,
        stdout: format!(
            "ocx-fanout:stdout-begin\n{{\"schema\":\"ocx.desktop.headless-update/1\",\"outcome\":\"available\",\"exitCode\":0,\"platform\":\"linux\",\"installKind\":\"deb\",\"installedVersion\":\"2.98.0\",\"targetVersion\":\"2.99.0\",\"artifact\":{{\"name\":\"ocx.deb\",\"sha256\":\"{sha}\"}},\"capability\":{{\"supported\":true,\"elevation\":\"not-required\",\"reason\":null}},\"pendingRecovery\":null,\"runtime\":{{\"pid\":42,\"port\":41100,\"version\":\"2.98.0\"}},\"installer\":null,\"backup\":null,\"reason\":null,\"message\":\"ok\"}}"
        ),
        stderr: "ocx-fanout:selected:2.98.0\n".to_owned(),
    };
    assert_eq!(
        classify_desktop_check(Some(&deb_check), "2.99.0", DEB_UNCHANGED).update_route,
        UpdateRoute::DesktopRequest
    );
    let mac_check = SshOutput {
        code: 0,
        stdout: format!(
            "ocx-fanout:stdout-begin\n{{\"schema\":\"ocx.desktop.headless-update/1\",\"outcome\":\"available\",\"exitCode\":0,\"platform\":\"macos\",\"installKind\":\"app-bundle\",\"installedVersion\":\"2.98.0\",\"targetVersion\":\"2.99.0\",\"artifact\":{{\"name\":\"ocx.dmg\",\"sha256\":\"{sha}\"}},\"capability\":{{\"supported\":true,\"elevation\":\"not-required\",\"reason\":null}},\"pendingRecovery\":null,\"runtime\":{{\"pid\":42,\"port\":41100,\"version\":\"2.98.0\"}},\"installer\":null,\"backup\":null,\"reason\":null,\"message\":\"ok\"}}"
        ),
        stderr: "ocx-fanout:selected:2.98.0\n".to_owned(),
    };
    assert_eq!(
        classify_desktop_check(Some(&mac_check), "2.99.0", DESKTOP_UNCHANGED).update_route,
        UpdateRoute::DesktopRequest
    );
    assert_eq!(
        classify_desktop_apply(
            &SshOutput {
                code: 255,
                stdout: String::new(),
                stderr: String::new()
            },
            "2.99.0"
        )
        .base
        .state,
        ChildItemState::Uncertain
    );

    // Windows manual-only gate + forget_build strictly BEFORE replant_ssh ordering!
    assert_eq!(
        windows_local_update_route(
            Some(RemotePlatform::Windows),
            UpdateRoute::Orchestrated,
            None
        ),
        (UpdateRoute::OwnerAction, Some(ChildReason::WindowsApply))
    );
    let mut posix_ephem = sample_link(
        "lnk_bbbb000000000002",
        "lin1",
        LinkDirection::HubInitiated,
        Some(RemotePlatform::Posix),
    );
    posix_ephem.child_kind = Some(LinkChildKind::Ephemeral);
    let mut rport = MockReplantPort {
        events: Vec::new(),
        forget_ok: true,
        ssh_result: Err(SshTransportError::Disconnected),
    };
    assert_eq!(
        run_replant_item(&posix_ephem, ChildTrigger::Manual, false, &mut rport).state,
        ChildItemState::Uncertain
    );
    assert_eq!(rport.events, vec!["forget_build", "replant_ssh"]);

    // Full-install update: leading-'-' planToken proceeds omitting --expect-plan (plan_token=None),
    // toVersion:null MUST NOT fabricate installed_version, and ChildUpdating retries after 30s!
    let posix_full = sample_link(
        "lnk_cccc000000000002",
        "lin2",
        LinkDirection::HubInitiated,
        Some(RemotePlatform::Posix),
    );
    let mut fport = MockFullUpdatePort {
        suppressed: None,
        recovery: None,
        recorded_versions: Vec::new(),
        seen_plan_tokens: Vec::new(),
        plan_token_to_emit: "-leadingDashPlanToken1234".to_owned(),
        post_sync_calls: 0,
        retry_waits: Vec::new(),
        apply_res: Ok(SshOutput {
            code: 0,
            stdout: format!("ocx-fanout:stdout-begin\n{ok_null_ver}"),
            stderr: "ocx-fanout:selected:2.98.0\n".to_owned(),
        }),
        first_post_sync_updating: true,
    };
    let res = run_full_install_update(&posix_full, ChildTrigger::Manual, &mut fport);
    assert_eq!(res.state, ChildItemState::Succeeded);
    assert_eq!(fport.seen_plan_tokens, vec![None]);
    assert!(
        fport.recorded_versions.is_empty(),
        "must never fabricate installed_version when Child returned null"
    );
    assert_eq!(fport.retry_waits, vec![30_000]);
    assert_eq!(fport.post_sync_calls, 2);

    // Windows Auto refused without calling SSH; downgrade guard distinguishes blocking, fresh-ok, and stale/unchecked.
    let win_full = sample_link(
        "lnk_cccc000000000001",
        "win2",
        LinkDirection::HubInitiated,
        Some(RemotePlatform::Windows),
    );
    assert_eq!(
        run_full_install_update(&win_full, ChildTrigger::Auto, &mut fport).reason,
        Some(ChildReason::WindowsManualOnly)
    );
    let fresh_blocking = ChildObservation {
        observed_at: "2027-01-01T00:00:00.000Z".to_owned(),
        source: ObservationSource::Plan,
        installed_version: Some("2.99.0".to_owned()),
        install_kind: InstallKind::Bun,
        runtime_owner: None,
        update_route: UpdateRoute::Orchestrated,
        update_reason: None,
        target_version: None,
        update_in_flight: None,
        platform: Some(RemotePlatform::Posix),
        home_version: None,
        catalog_synced_etag: None,
        last_operation: None,
        suppressed_target: None,
        pending_update_recovery: None,
    };
    let g = guard_home_downgrade(
        "2.99.0",
        "2.98.0",
        &[posix_full, win_full],
        |id| (id == "lnk_cccc000000000002").then(|| fresh_blocking.clone()),
        1_798_761_660_000,
        &[],
    )
    .expect("guard");
    assert_eq!(g.blocking.len(), 1);
    assert_eq!(g.unchecked.len(), 1);
}
