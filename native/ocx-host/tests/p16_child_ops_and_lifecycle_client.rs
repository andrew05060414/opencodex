use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use ocx_host::link_runtime::client_lifecycle::{
    ClientConnectionConfig, ClientConnectionOwner, ClientFileEditWorker, ClientLifecycleError,
    ClientLifecyclePhase, ClientLinkMetadata, ClientRuntimeLifecycle, ClientTransport,
    ClientTunnelRegistry, DEFAULT_RENEWAL_INTERVAL_MS, DesktopStoreInspection, DisconnectError,
    DisconnectPhase, HUB_RELAY_REFRESH_METHOD, HUB_RELAY_REFRESH_TARGET, HubAdmissionFences,
    HubCredentialState, HubRelayCredential, HubRelayOperation, HubStateAuthMode, HubStateError,
    HubStateSource, HubUsageRange, HubUsageSurface, InMemoryTunnelRegistry, MAX_HUB_SESSION_BYTES,
    MAX_HUB_STATE_BYTES, MAX_HUB_USAGE_BYTES, RawHubOAuthInput, RawHubProviderInput, RawUsageInput,
    RuntimeRole, TokenRemoveOutcome, build_hub_relay_admission, catalog_fingerprint_base64url,
    disconnect_receipt_path, hub_relay_digest, hub_relay_enrollment_proof, hub_relay_read_allowed,
    hub_relay_revoke_proof_for_token, hub_session_file_path, owner_fingerprint,
    parse_hub_state_body, project_hub_state, project_usage_relay, read_disconnect_receipt,
    read_hub_credential, resolve_hub_state, standard_base64_decode, standard_base64_encode,
    write_disconnect_receipt, write_hub_credential,
};
use ocx_host::link_runtime::clock::ManualLinkClock;
use ocx_host::link_runtime::crypto_codec::hex_encode_lower;
use ocx_host::link_runtime::fs_io::sha256_bytes;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ocx-client-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockClientWorker {
    local_catalog: Option<String>,
    desktop_state: DesktopStoreInspection,
    codex_restored: usize,
    desktop_restored: usize,
    desktop_finished: usize,
    route_cleanups: usize,
    connection_cleared: usize,
    lease_revoked: usize,
    token_fp: Option<String>,
    fail_on_step: Option<&'static str>,
}

impl MockClientWorker {
    fn new(prior_catalog: Option<&str>, token_fp: &str) -> Self {
        Self {
            local_catalog: prior_catalog.map(ToOwned::to_owned),
            desktop_state: DesktopStoreInspection::Active,
            codex_restored: 0,
            desktop_restored: 0,
            desktop_finished: 0,
            route_cleanups: 0,
            connection_cleared: 0,
            lease_revoked: 0,
            token_fp: Some(token_fp.to_owned()),
            fail_on_step: None,
        }
    }
}

impl ClientFileEditWorker for MockClientWorker {
    fn read_local_catalog(&self) -> Result<Option<String>, String> {
        Ok(self.local_catalog.clone())
    }
    fn write_local_catalog(&mut self, body: &str) -> Result<(), String> {
        self.local_catalog = Some(body.to_owned());
        Ok(())
    }
    fn remove_local_catalog(&mut self) -> Result<(), String> {
        self.local_catalog = None;
        Ok(())
    }
    fn cleanup_route_intent(&mut self, _link_id: &str) -> Result<(), String> {
        self.route_cleanups += 1;
        Ok(())
    }
    fn restore_codex_config(&mut self, _api_key_id: &str) -> Result<(), String> {
        if self.fail_on_step == Some("codex_restore") {
            return Err("codex crash".to_owned());
        }
        self.codex_restored += 1;
        Ok(())
    }
    fn inspect_desktop_store(&self) -> DesktopStoreInspection {
        self.desktop_state
    }
    fn restore_desktop_store(&mut self) -> Result<Option<String>, String> {
        if self.fail_on_step == Some("desktop_restore") {
            return Err("desktop crash".to_owned());
        }
        self.desktop_restored += 1;
        self.desktop_state = DesktopStoreInspection::Restored;
        Ok(Some("a".repeat(64)))
    }
    fn finish_desktop_cleanup(&mut self) -> Result<(), String> {
        if self.fail_on_step == Some("desktop_finish") {
            return Err("finish crash".to_owned());
        }
        self.desktop_finished += 1;
        Ok(())
    }
    fn read_service_token_fingerprint(&self) -> Result<Option<String>, String> {
        Ok(self.token_fp.clone())
    }
    fn remove_service_token_if_owned(
        &mut self,
        expected_fp: &str,
    ) -> Result<TokenRemoveOutcome, String> {
        if self.fail_on_step == Some("token_remove") {
            return Err("token crash".to_owned());
        }
        match self.token_fp.as_deref() {
            None => Ok(TokenRemoveOutcome::Absent),
            Some(fp) if fp == expected_fp => {
                self.token_fp = None;
                Ok(TokenRemoveOutcome::Removed)
            }
            Some(_) => Ok(TokenRemoveOutcome::Changed),
        }
    }
    fn revoke_hub_relay_lease(&mut self) -> Result<(), String> {
        self.lease_revoked += 1;
        Ok(())
    }
    fn clear_client_connection_state(&mut self) -> Result<(), String> {
        if self.fail_on_step == Some("connection_clear") {
            return Err("clear crash".to_owned());
        }
        self.connection_cleared += 1;
        Ok(())
    }
}

fn sample_owner(raw_key: &str) -> ClientConnectionOwner {
    ClientConnectionOwner {
        server_url: "https://hub.example:41100".to_owned(),
        management_url: "https://hub.example:41100".to_owned(),
        api_key_id: "key_client1".to_owned(),
        connected_at: "2027-01-01T00:00:00.000Z".to_owned(),
        token_fingerprint: hex_encode_lower(&sha256_bytes(raw_key.as_bytes())),
    }
}

#[test]
fn p16_30_hub_session_ts_golden_hmac_vectors_and_hardened_read() {
    let dir = tmp_dir("session");
    let raw_key = "ocx_data_1111111111111111111111111111111111111111";
    let owner = sample_owner(raw_key).hub_credential_owner();
    let token = format!("ocx_hub_relay_{}", "A".repeat(43));

    // Exact golden vectors generated directly from TS src/remote/hub-management-relay.ts.
    assert_eq!(
        owner_fingerprint(&owner),
        "ILI0-ldyExUBscsLUUTQpx-s1BPwzArfKNn41S6V9c8"
    );
    let digest = hub_relay_digest(&token);
    assert_eq!(digest, "4kNp8OrmnJBj6bAQcgUlFsaMDKIMY16NPM3FeNShuvc");
    assert_eq!(
        hub_relay_enrollment_proof(raw_key, "key_client1", HubRelayOperation::Issue, "", None),
        "Q_eIhAS7I_rhGCQ6hu_7jyuSp22ZdK9DG0O9UZYF4rI"
    );
    assert_eq!(
        hub_relay_enrollment_proof(
            raw_key,
            "key_client1",
            HubRelayOperation::Revoke,
            &digest,
            None
        ),
        "TGCHNFnEBkMsZCx56B5t4vzN16Q6KmTdtlap4BAM0JA"
    );
    assert_eq!(
        hub_relay_revoke_proof_for_token(raw_key, "key_client1", &token),
        "TGCHNFnEBkMsZCx56B5t4vzN16Q6KmTdtlap4BAM0JA"
    );
    assert_eq!(
        hub_relay_enrollment_proof(
            raw_key,
            "key_client1",
            HubRelayOperation::Read,
            &token,
            Some(("1700000000000", "GET", "/api/provider-quotas")),
        ),
        "t0N2ZPVRPC370MMNvZlZiUFrYy7J2v6KygdzufDXe88"
    );

    let cred = HubRelayCredential::new(&token).expect("valid relay token");
    assert!(HubRelayCredential::new("ocx_hub_relay_short").is_none());
    write_hub_credential(&dir, &cred, &owner).expect("write session");
    assert_eq!(
        read_hub_credential(&dir, &owner),
        HubCredentialState::Present(cred.clone())
    );

    // Admission enforces read allowlist and fences, and matches TS golden read proof.
    assert!(hub_relay_read_allowed("GET", "/api/provider-quotas"));
    assert!(hub_relay_read_allowed("HEAD", "/api/codex-auth/active"));
    assert!(!hub_relay_read_allowed("POST", "/api/provider-quotas"));
    assert!(!hub_relay_read_allowed("GET", "/api/oauth/accounts"));
    assert!(!hub_relay_read_allowed(
        "GET",
        "/api/oauth/accounts?provider=%20"
    ));
    assert!(hub_relay_read_allowed(
        "GET",
        "/api/oauth/accounts?provider=codex"
    ));
    let admission = build_hub_relay_admission(
        &dir,
        &owner,
        raw_key,
        "GET",
        "/api/provider-quotas",
        1_700_000_000_000,
        HubAdmissionFences::default(),
    )
    .expect("admission");
    assert_eq!(
        admission.proof,
        "t0N2ZPVRPC370MMNvZlZiUFrYy7J2v6KygdzufDXe88"
    );
    assert!(
        build_hub_relay_admission(
            &dir,
            &owner,
            raw_key,
            "GET",
            "/api/provider-quotas",
            1_700_000_000_000,
            HubAdmissionFences {
                pending_operation: true,
                is_link_connection: false,
            },
        )
        .is_none()
    );

    // Reject extra top-level keys, >4 KiB files, 0644 permissions, and symlinks.
    let session_path = hub_session_file_path(&dir);
    let extra = format!(
        "{{\"owner\":\"{}\",\"credential\":{{\"kind\":\"relay\",\"token\":\"{}\"}},\"extra\":1}}\n",
        owner_fingerprint(&owner),
        token
    );
    fs::write(&session_path, extra).unwrap();
    assert_eq!(
        read_hub_credential(&dir, &owner),
        HubCredentialState::Unsafe
    );

    fs::write(
        &session_path,
        vec![b' '; (MAX_HUB_SESSION_BYTES + 1) as usize],
    )
    .unwrap();
    assert_eq!(
        read_hub_credential(&dir, &owner),
        HubCredentialState::Unsafe
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        write_hub_credential(&dir, &cred, &owner).unwrap();
        fs::set_permissions(&session_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_hub_credential(&dir, &owner),
            HubCredentialState::Unsafe
        );

        let target = dir.join("real-session.json");
        fs::rename(&session_path, &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &session_path).unwrap();
        assert_eq!(
            read_hub_credential(&dir, &owner),
            HubCredentialState::Unsafe
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p16_30_hub_state_usage_relay_caps_zero_leakage_and_owner_cache_invalidation() {
    let dir = tmp_dir("hubstate");
    let raw_providers = vec![
        RawHubProviderInput {
            name: "openai".to_owned(),
            adapter: "openai".to_owned(),
            auth_mode: Some(HubStateAuthMode::Key),
            raw_api_key: Some("fixture-provider-credential-alpha".to_owned()),
            disabled: false,
        },
        RawHubProviderInput {
            name: "disabled-secret-provider".to_owned(),
            adapter: "anthropic".to_owned(),
            auth_mode: Some(HubStateAuthMode::Key),
            raw_api_key: Some("fixture-disabled-credential-beta".to_owned()),
            disabled: true,
        },
    ];
    let raw_oauth = vec![RawHubOAuthInput {
        provider: "codex".to_owned(),
        logged_in: true,
        account_email: Some("alice@private.example".to_owned()),
        account_id: Some("acct_999".to_owned()),
    }];
    let dto = project_hub_state(
        "2.99.0",
        Some("https://hub.example:41100"),
        &raw_providers,
        &raw_oauth,
        &["gpt-5".to_owned()],
        true,
    )
    .expect("project");
    let wire = serde_json::to_vec(&dto).unwrap();
    assert!(wire.len() <= MAX_HUB_STATE_BYTES);
    let wire_str = String::from_utf8(wire.clone()).unwrap();
    assert!(!wire_str.contains("fixture-provider-credential-alpha"));
    assert!(!wire_str.contains("disabled-secret-provider"));
    assert!(!wire_str.contains("alice@private.example"));
    assert!(!wire_str.contains("acct_999"));
    assert_eq!(dto.providers.len(), 1);
    assert!(dto.providers[0].has_credential);

    assert_eq!(parse_hub_state_body(&wire).expect("parse"), dto);
    assert_eq!(
        parse_hub_state_body(&vec![b' '; MAX_HUB_STATE_BYTES + 1]),
        Err(HubStateError::BodyTooLarge)
    );

    // HubUsageReport projection enforces 1 MiB ceiling and strips disabled providers & secrets.
    let raw_usage = vec![
        RawUsageInput {
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            date: "2027-01-01".to_owned(),
            disabled: false,
            input_tokens: 100,
            output_tokens: 50,
            cached_input_tokens: 10,
            requests: 2,
            account_email: Some("leak@example.com".to_owned()),
            raw_api_key: Some("fixture-usage-secret-gamma".to_owned()),
        },
        RawUsageInput {
            provider: "disabled-usage-prov".to_owned(),
            model: "m".to_owned(),
            date: "2027-01-01".to_owned(),
            disabled: true,
            input_tokens: 999,
            output_tokens: 999,
            cached_input_tokens: 0,
            requests: 9,
            account_email: None,
            raw_api_key: None,
        },
    ];
    let usage = project_usage_relay(
        &raw_usage,
        HubUsageRange::SevenDays,
        HubUsageSurface::All,
        1_700_000_000_000,
    )
    .expect("usage");
    let usage_wire = serde_json::to_string(&usage).unwrap();
    assert!(usage_wire.len() <= MAX_HUB_USAGE_BYTES);
    assert!(!usage_wire.contains("disabled-usage-prov"));
    assert!(!usage_wire.contains("leak@example.com"));
    assert!(!usage_wire.contains("fixture-usage-secret-gamma"));
    assert_eq!(usage.source, "hub");
    assert_eq!(usage.scope, "client");
    assert_eq!(usage.summary.total_tokens, 150);

    // Owner-stamped cache invalidates on owner change; NotAHub never falls back to cache.
    let owner1 =
        sample_owner("ocx_data_1111111111111111111111111111111111111111").hub_state_owner();
    let live = resolve_hub_state(&dir, &owner1, 1_700_000_000_000, true, true, || {
        Ok(dto.clone())
    });
    assert_eq!(live.state_source, HubStateSource::Hub);
    let cached = resolve_hub_state(&dir, &owner1, 1_700_000_060_000, true, true, || {
        Err(HubStateError::Unreachable)
    });
    assert_eq!(cached.state_source, HubStateSource::Cache);
    assert_eq!(cached.age_seconds, Some(60));
    let mut owner2 = owner1.clone();
    owner2.api_key_id = "key_different".to_owned();
    let wrong_owner = resolve_hub_state(&dir, &owner2, 1_700_000_060_000, true, true, || {
        Err(HubStateError::Unreachable)
    });
    assert_eq!(wrong_owner.state_source, HubStateSource::Unavailable);
    let not_hub = resolve_hub_state(&dir, &owner1, 1_700_000_060_000, true, true, || {
        Err(HubStateError::NotAHub)
    });
    assert_eq!(not_hub.state_source, HubStateSource::Unavailable);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p16_30_client_lifecycle_connect_refresh_crash_resumable_disconnect_and_interop() {
    let dir = tmp_dir("lifecycle");
    let clock = Arc::new(ManualLinkClock::new(0, 1_700_000_000_000));
    let raw_key = "ocx_data_2222222222222222222222222222222222222222";
    let owner = sample_owner(raw_key);
    let prior_body = "{\"providers\":[\"local+prior/catalog\"]}";
    assert_eq!(
        standard_base64_decode(&standard_base64_encode(prior_body.as_bytes())).unwrap(),
        prior_body.as_bytes()
    );
    let mut worker = MockClientWorker::new(Some(prior_body), &owner.token_fingerprint);
    let mut lifecycle = ClientRuntimeLifecycle::new(
        &dir,
        RuntimeRole::Client,
        clock.clone(),
        InMemoryTunnelRegistry::default(),
    );

    let conn = ClientConnectionConfig {
        owner: owner.clone(),
        transport: ClientTransport::Hub,
        link: Some(ClientLinkMetadata {
            tunnel_port: 41321,
            link_id: "lnk_1122334455667788".to_owned(),
        }),
        selected_clients: vec!["codex".to_owned()],
        catalog_fingerprint: None,
        prior_catalog: None,
        pending_operation: false,
    };

    // Connect failure resets phase to Disconnected (never wedges in Connecting).
    assert!(matches!(
        lifecycle.connect(conn.clone(), None, Some(("not-json", "e0")), &mut worker),
        Err(ClientLifecycleError::CatalogError(_))
    ));
    assert_eq!(lifecycle.phase(), ClientLifecyclePhase::Disconnected);

    // Real connect applies catalog (base64url fingerprint + standard padded base64 priorCatalog).
    let cred1 = HubRelayCredential::new(format!("ocx_hub_relay_{}", "B".repeat(43))).unwrap();
    let remote_cat = "{\"providers\":[\"openai\"]}";
    lifecycle
        .connect(conn, Some(cred1), Some((remote_cat, "etag-1")), &mut worker)
        .expect("connect");
    assert_eq!(lifecycle.phase(), ClientLifecyclePhase::Connected);
    assert_eq!(
        lifecycle
            .connection()
            .unwrap()
            .catalog_fingerprint
            .as_deref(),
        Some(catalog_fingerprint_base64url(remote_cat.as_bytes()).as_str())
    );
    assert_eq!(
        lifecycle.connection().unwrap().prior_catalog.as_deref(),
        Some(standard_base64_encode(prior_body.as_bytes()).as_str())
    );
    assert_eq!(lifecycle.tunnels().active_tunnel_count(), 1);

    // Passive 60s refresh (HEAD /api/codex-auth/active) skips for Link connections.
    clock.advance(DEFAULT_RENEWAL_INTERVAL_MS);
    let refreshed_link = lifecycle
        .refresh_home_session(|_, m, t| {
            assert_eq!(m, HUB_RELAY_REFRESH_METHOD);
            assert_eq!(t, HUB_RELAY_REFRESH_TARGET);
            Ok(None)
        })
        .expect("link skips hub session refresh");
    assert!(!refreshed_link);

    // Simulate crash at token_remove -> receipt lives at desktop-remote/disconnect.json with 3-field owner.
    worker.fail_on_step = Some("token_remove");
    assert!(matches!(
        lifecycle.disconnect(false, &mut worker),
        Err(ClientLifecycleError::Disconnect(
            DisconnectError::WorkerFailed {
                step: "token_remove",
                ..
            }
        ))
    ));
    let receipt_path = disconnect_receipt_path(&dir);
    assert!(receipt_path.ends_with("desktop-remote/disconnect.json"));
    let raw_receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(raw_receipt["owner"].as_object().unwrap().len(), 3);
    assert_eq!(
        read_disconnect_receipt(&dir).unwrap().unwrap().phase,
        DisconnectPhase::RemovingToken
    );

    // Foreign token ownership change refuses instead of advancing to TokenRemoved.
    worker.fail_on_step = None;
    worker.token_fp = Some("f".repeat(64));
    assert!(matches!(
        lifecycle.disconnect(false, &mut worker),
        Err(ClientLifecycleError::Disconnect(
            DisconnectError::TokenOwnershipChanged
        ))
    ));
    worker.token_fp = Some(owner.token_fingerprint.clone());

    // Resume after crash finishes cleanly: 0 leftover tunnels, prior catalog restored, lease revoked.
    let done = lifecycle.disconnect(false, &mut worker).expect("resume");
    assert_eq!(done.final_phase, DisconnectPhase::Complete);
    assert!(done.catalog_restored);
    assert!(done.token_removed);
    assert_eq!(done.tunnels_stopped, 1);
    assert_eq!(lifecycle.tunnels().active_tunnel_count(), 0);
    assert_eq!(worker.local_catalog.as_deref(), Some(prior_body));
    assert_eq!(worker.lease_revoked, 1);

    // Orphaned ClearingConnection receipt can be resumed even with self.connection == None.
    let mut orphan_receipt = read_disconnect_receipt(&dir).unwrap().unwrap();
    orphan_receipt.phase = DisconnectPhase::ClearingConnection;
    write_disconnect_receipt(&dir, &orphan_receipt).unwrap();
    let resumed_orphan = lifecycle.disconnect(false, &mut worker).expect("orphan");
    assert_eq!(resumed_orphan.final_phase, DisconnectPhase::Complete);

    let _ = fs::remove_dir_all(&dir);
}
