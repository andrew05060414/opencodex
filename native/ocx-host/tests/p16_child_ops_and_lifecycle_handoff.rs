use ocx_host::link_runtime::client_lifecycle::{
    ClientStopOwner, ClientStopOwnerStatus, ClientSyncRuntimeError, EndpointSource, HostPlatform,
    NativeTeardownDecision, NativeTeardownVerifier, PendingTeardownEndpoint,
    PendingTeardownEvidence, PendingTeardownReceipt, RuntimeOwnerScope, RuntimePortRecord,
    StaleRuntimeProbe, StaleStoppingVerdict, assert_route_intent_port, client_sync_runtime_guard,
    inherited_teardown_digest, init_pid_namespace_scope, link_native_teardown_decision,
    same_runtime_pid_space, stale_stopping_runtime_verdict, valid_creation_identity,
};

struct MockProbe {
    scope: RuntimeOwnerScope,
    alive: Option<bool>,
    start_time: Option<String>,
    owner_status: ClientStopOwnerStatus,
    teardown_evidence: Option<bool>,
    runtime: Option<RuntimePortRecord>,
}

impl StaleRuntimeProbe for MockProbe {
    fn platform(&self) -> HostPlatform {
        HostPlatform::Linux
    }
    fn own_scope(&self) -> RuntimeOwnerScope {
        self.scope.clone()
    }
    fn process_alive(&self, _pid: u32) -> Option<bool> {
        self.alive
    }
    fn read_process_start_time(&self, _pid: u32) -> Option<String> {
        self.start_time.clone()
    }
    fn observe_stop_owner(&self, _o: &ClientStopOwner) -> ClientStopOwnerStatus {
        self.owner_status
    }
    fn has_teardown_evidence(&self) -> Option<bool> {
        self.teardown_evidence
    }
    fn read_runtime(&self) -> Option<RuntimePortRecord> {
        self.runtime.clone()
    }
}

struct MockVerifier {
    pid: u32,
    status: ClientStopOwnerStatus,
    claim_bytes: Option<Vec<u8>>,
    reread_rt: Option<RuntimePortRecord>,
}

impl NativeTeardownVerifier for MockVerifier {
    fn current_pid(&self) -> u32 {
        self.pid
    }
    fn observe_owner(&self, _o: &ClientStopOwner) -> ClientStopOwnerStatus {
        self.status
    }
    fn reread_claim_bytes(&self, _p: &str) -> Option<Vec<u8>> {
        self.claim_bytes.clone()
    }
    fn reread_runtime(&self) -> Option<RuntimePortRecord> {
        self.reread_rt.clone()
    }
}

#[test]
fn p16_30_stale_stopping_guard_and_native_teardown_handoff() {
    let init_ns = init_pid_namespace_scope();
    let scope = RuntimeOwnerScope {
        host: "host-a".to_owned(),
        boot: Some("boot-1".to_owned()),
        network: Some("net-1".to_owned()),
        container: None,
        pid_namespace: Some(init_ns),
    };
    assert!(same_runtime_pid_space(Some(&scope), &scope));
    let non_init_no_boot = RuntimeOwnerScope {
        host: "host-a".to_owned(),
        boot: None,
        network: Some("net-1".to_owned()),
        container: None,
        pid_namespace: Some("pid-other".to_owned()),
    };
    assert!(!same_runtime_pid_space(
        Some(&non_init_no_boot),
        &non_init_no_boot
    ));

    let valid_id1 = "linux:01234567-89ab-cdef-0123-456789abcdef:100";
    let valid_id2 = "linux:01234567-89ab-cdef-0123-456789abcdef:200";
    assert!(valid_creation_identity(HostPlatform::Linux, valid_id1));
    assert!(!valid_creation_identity(
        HostPlatform::Linux,
        "legacy-freeform"
    ));

    let minimal_rt: RuntimePortRecord =
        serde_json::from_str(r#"{"pid":101,"port":41100}"#).expect("minimal rt");
    assert!(!minimal_rt.client_stopping);

    let owner = ClientStopOwner {
        pid: 9001,
        start_time: valid_id1.to_owned(),
        nonce: "0123456789abcdef0123456789abcdef".to_owned(),
    };
    let rt = RuntimePortRecord {
        pid: 5555,
        port: 41100,
        hostname: Some("127.0.0.1".to_owned()),
        attestation_secret: Some("secret-1".to_owned()),
        serving_generation: Some("gen-1".to_owned()),
        start_time: Some("legacy-invalid-start".to_owned()),
        owner_scope: Some(scope.clone()),
        client_stopping: true,
        client_stop_requested: true,
        client_stop_owner: Some(owner.clone()),
    };

    let mut probe = MockProbe {
        scope: scope.clone(),
        alive: Some(true),
        start_time: Some(valid_id2.to_owned()),
        owner_status: ClientStopOwnerStatus::ConfirmedStale,
        teardown_evidence: Some(false),
        runtime: Some(rt.clone()),
    };
    assert_eq!(
        stale_stopping_runtime_verdict(&rt, &probe),
        StaleStoppingVerdict::Preserve
    );
    assert_eq!(
        assert_route_intent_port(41100, &probe),
        Err(ClientSyncRuntimeError::ClientRuntimeStopping)
    );

    probe.alive = Some(false);
    assert_eq!(
        stale_stopping_runtime_verdict(&rt, &probe),
        StaleStoppingVerdict::Stale
    );
    assert!(assert_route_intent_port(41100, &probe).is_ok());
    let check = client_sync_runtime_guard(&probe).expect("guard");
    assert!(check(&probe).is_ok());

    let mut verifier = MockVerifier {
        pid: 5555,
        status: ClientStopOwnerStatus::Active,
        claim_bytes: None,
        reread_rt: Some(rt.clone()),
    };
    assert_eq!(
        link_native_teardown_decision(
            5555,
            41100,
            "secret-1",
            Some(&rt),
            &[PendingTeardownEvidence::Quarantined],
            &verifier,
        ),
        NativeTeardownDecision::Refuse
    );

    let foreign_bytes = b"{\"nonce\":\"foreign\"}".to_vec();
    let foreign_digest = inherited_teardown_digest(std::slice::from_ref(&foreign_bytes));
    let claim_receipt = PendingTeardownReceipt {
        nonce: owner.nonce.clone(),
        owner_pid: owner.pid,
        owner_start_time: Some(owner.start_time.clone()),
        created_at: "2027-01-01T00:00:00.000Z".to_owned(),
        endpoint: PendingTeardownEndpoint {
            hostname: "127.0.0.1".to_owned(),
            port: 41100,
        },
        endpoint_source: EndpointSource::Exact,
        inherited_teardown_digest: foreign_digest,
    };
    let claim_bytes = serde_json::to_vec(&claim_receipt).unwrap();
    verifier.claim_bytes = Some(claim_bytes.clone());
    let evidence = vec![
        PendingTeardownEvidence::Valid {
            path: "/claim.json".to_owned(),
            bytes: claim_bytes.clone(),
            receipt: claim_receipt,
        },
        PendingTeardownEvidence::Valid {
            path: "/foreign.json".to_owned(),
            bytes: foreign_bytes,
            receipt: PendingTeardownReceipt {
                nonce: "foreign".to_owned(),
                owner_pid: 1234,
                owner_start_time: Some(valid_id2.to_owned()),
                created_at: "2027-01-01T00:00:00.000Z".to_owned(),
                endpoint: PendingTeardownEndpoint {
                    hostname: "127.0.0.1".to_owned(),
                    port: 41101,
                },
                endpoint_source: EndpointSource::Exact,
                inherited_teardown_digest: None,
            },
        },
    ];
    assert_eq!(
        link_native_teardown_decision(5555, 41100, "secret-1", Some(&rt), &evidence, &verifier),
        NativeTeardownDecision::Defer
    );

    verifier.claim_bytes = Some(b"mutated".to_vec());
    assert_eq!(
        link_native_teardown_decision(5555, 41100, "secret-1", Some(&rt), &evidence, &verifier),
        NativeTeardownDecision::Refuse
    );
}
