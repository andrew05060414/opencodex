//! C-Gate R1 Security & Correctness Regression Suite (P0-1..P2-4).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ocx_host::SecretString;
use ocx_host::credits::{
    AnthropicResetGrantRequest, ChatGptResetCreditRequest, GrokResetCouponRequest,
    InMemoryRedemptionLedger, PaidRedemptionCoordinator, RedemptionLedgerStore,
    RedemptionOpenRequest, RedemptionOutcome, RedemptionRejection, RedemptionRequest,
    RedemptionState, RedemptionVendor, codex_manual_physical_account_key,
    deterministic_operation_id_v4,
};
use ocx_host::quota_runtime::vendors::fetch_vendor_quota;
use ocx_host::quota_runtime::{
    AccountAutoPausePolicy, AccountAutoPauseTracker, AccountEventKind, AccountPauseTransition,
    FixedQuotaClock, QuotaAccountTarget, QuotaExecutorConfig, QuotaHttpError, QuotaHttpFuture,
    QuotaHttpMethod, QuotaHttpRequest, QuotaHttpResponse, QuotaHttpTransport, QuotaPollOutcome,
    QuotaPollingExecutor, QuotaUnavailableReason, QuotaVendor, VendorCredential,
    VendorFetchOutcome, VendorQuotaRequest, classify_permanent_account_refusal,
    parse_iso8601_timestamp_ms, parse_strict_https_url,
};
use serde_json::json;
use tokio::sync::Notify;

struct SequencedTransport {
    requests: Mutex<Vec<QuotaHttpRequest>>,
    responses: Mutex<Vec<Result<QuotaHttpResponse, QuotaHttpError>>>,
    gate: Option<Arc<Notify>>,
    entered: Arc<AtomicUsize>,
}

impl SequencedTransport {
    fn new(responses: Vec<Result<QuotaHttpResponse, QuotaHttpError>>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
            gate: None,
            entered: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn with_gate(
        gate: Arc<Notify>,
        responses: Vec<Result<QuotaHttpResponse, QuotaHttpError>>,
    ) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
            gate: Some(gate),
            entered: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn sent(&self) -> Vec<QuotaHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl QuotaHttpTransport for SequencedTransport {
    fn send<'a>(&'a self, request: QuotaHttpRequest) -> QuotaHttpFuture<'a> {
        Box::pin(async move {
            self.entered.fetch_add(1, Ordering::SeqCst);
            if let Some(g) = &self.gate {
                g.notified().await;
            }
            self.requests.lock().unwrap().push(request);
            let mut guard = self.responses.lock().unwrap();
            if guard.is_empty() {
                Ok(QuotaHttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: json!({
                        "rate_limit": {
                            "primary_window": { "used_percent": 15, "limit_window_seconds": 18000 }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                })
            } else {
                guard.remove(0)
            }
        })
    }
}

fn target(provider: &str, account_id: &str, base_url: Option<&str>) -> QuotaAccountTarget {
    QuotaAccountTarget {
        provider: provider.to_owned(),
        account_id: account_id.to_owned(),
        event_kind: AccountEventKind::Oauth,
        incarnation: "inc-1".to_owned(),
        base_url: base_url.map(ToOwned::to_owned),
        credential: VendorCredential {
            access_token: SecretString::new(concat!("sk-", "cgate-secret-998877")),
            upstream_account_id: Some("acct_cgate".to_owned()),
            project_id: Some("proj_cgate".to_owned()),
            kiro_profile_arn: Some("arn:aws:codewhisperer:us-east-1:1:profile/p".to_owned()),
            kiro_region: Some("us-east-1".to_owned()),
        },
        force_refresh: false,
        observed_headers: None,
        observed_sse_payload: None,
    }
}

#[tokio::test]
async fn p0_1_redemption_blocks_concurrent_and_reserved_prior_double_spends() {
    let ledger = Arc::new(InMemoryRedemptionLedger::default());
    let acct_key = codex_manual_physical_account_key("acct-race").unwrap();
    let op1 = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        None,
        "race-1",
    );
    let op2 = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        None,
        "race-2",
    );

    // 1. Crash after Reserved on op1 MUST block op2 on the same account!
    ledger
        .open_or_inspect(
            &RedemptionOpenRequest {
                operation_id: op1.clone(),
                vendor: RedemptionVendor::ChatGptResetCredit,
                account_key: acct_key.clone(),
                target_key: None,
            },
            1_700_000_000_000,
        )
        .unwrap();

    let transport = Arc::new(SequencedTransport::new(vec![Ok(QuotaHttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: json!({ "code": "reset" }).to_string().into_bytes(),
    })]));
    let coord = PaidRedemptionCoordinator::new(
        Arc::clone(&ledger),
        Arc::clone(&transport),
        FixedQuotaClock::new(1_700_000_001_000),
    );
    let blocked_op2 = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op2,
                chatgpt_account_id: "acct-race".to_owned(),
                access_token: SecretString::new("tok"),
                credit_id: None,
                endpoint_override: None,
            },
        ))
        .await;
    assert_eq!(
        blocked_op2,
        RedemptionOutcome::Blocked {
            blocking_operation_id: op1.clone(),
            blocking_state: RedemptionState::Reserved,
            same_operation: false,
        }
    );
    assert_eq!(transport.sent().len(), 0);

    // 2. Concurrent identical operation_id: strictly 1 external send; loser gets Blocked/Replayed,
    // NEVER LedgerUnavailable.
    let gate = Arc::new(Notify::new());
    let gated_transport = Arc::new(SequencedTransport::with_gate(
        Arc::clone(&gate),
        vec![Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: json!({ "code": "reset" }).to_string().into_bytes(),
        })],
    ));
    let coord2 = Arc::new(PaidRedemptionCoordinator::new(
        Arc::clone(&ledger),
        Arc::clone(&gated_transport),
        FixedQuotaClock::new(1_700_000_002_000),
    ));
    let req = RedemptionRequest::ChatGptResetCredit(ChatGptResetCreditRequest {
        operation_id: op1,
        chatgpt_account_id: "acct-race".to_owned(),
        access_token: SecretString::new("tok"),
        credit_id: None,
        endpoint_override: None,
    });
    let entered = Arc::clone(&gated_transport.entered);
    let g = Arc::clone(&gate);
    let (a, b, _) = tokio::join!(
        coord2.execute(req.clone()),
        coord2.execute(req),
        async move {
            while entered.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            tokio::task::yield_now().await;
            g.notify_waiters();
        }
    );
    assert_eq!(gated_transport.sent().len(), 1);
    assert!(
        !matches!(a, RedemptionOutcome::Rejected(_))
            && !matches!(b, RedemptionOutcome::Rejected(_)),
        "concurrent same-op must settle + block/replay, never fail with LedgerUnavailable: a={a:?} b={b:?}"
    );
}

#[tokio::test]
async fn p0_2_and_p1_1_and_p1_2_block_encoded_inference_smuggling_and_homoglyphs() {
    let transport = Arc::new(SequencedTransport::new(vec![]));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let exec = QuotaPollingExecutor::new(
        Arc::clone(&transport),
        clock,
        QuotaExecutorConfig::default(),
    );

    // P0-2: `%`-encoded inference paths, vendor RPC paths, query smuggling, and Kiro custom base_url
    for (prov, url) in [
        ("anthropic", "https://api.anthropic.com/v1/%6dessages"),
        ("chatgpt", "https://chatgpt.com/v1/%72esponses"),
        (
            "cursor",
            "https://api2.cursor.sh/aiserver.v1.AiService/StreamChat",
        ),
        (
            "meta-muse",
            "https://api.muse.meta.ai/v1/muse-code/key?onboard=true",
        ),
        ("kiro", "https://evil.example/custom"),
    ] {
        let rep = exec.poll_account(target(prov, "acc-sec", Some(url))).await;
        assert!(
            matches!(
                rep.outcome,
                QuotaPollOutcome::Unavailable {
                    reason: QuotaUnavailableReason::InferencePathForbidden
                        | QuotaUnavailableReason::HostPinRejected { .. },
                    ..
                }
            ),
            "expected fail-closed for {prov} {url}, got {:?}",
            rep.outcome
        );
    }
    assert_eq!(transport.sent().len(), 0);

    // P1-2 & P2-3: fullwidth/ideographic hosts, trailing dot, single-label & numeric IP rejected.
    for bad in [
        "https://\u{ff43}\u{ff48}\u{ff41}\u{ff54}\u{ff47}\u{ff50}\u{ff54}.com/a",
        "https://chatgpt\u{3002}com/a",
        "https://chatgpt.com./a",
        "https://2130706433/a",
        "https://0x7f000001/a",
        "https://localhost/a",
    ] {
        assert!(
            parse_strict_https_url(bad, true).is_err(),
            "must reject {bad}"
        );
    }

    // P1-1: Redemption origin_override query smuggling & ChatGPT/Grok arbitrary path overrides.
    let ledger = Arc::new(InMemoryRedemptionLedger::default());
    let coord = PaidRedemptionCoordinator::new(
        ledger,
        Arc::clone(&transport),
        FixedQuotaClock::new(1_700_000_000_000),
    );
    let op = deterministic_operation_id_v4(RedemptionVendor::AnthropicResetGrant, "a", None, "1");
    let smuggled = coord
        .execute(RedemptionRequest::AnthropicResetGrant(
            AnthropicResetGrantRequest {
                operation_id: op.clone(),
                account_id: "a".to_owned(),
                organization_uuid: "11111111-2222-4333-8444-555555555555".to_owned(),
                grant_id: "g1".to_owned(),
                access_token: SecretString::new("tok"),
                origin_override: Some("https://api.anthropic.com/v1/messages?x=1".to_owned()),
            },
        ))
        .await;
    assert!(matches!(
        smuggled,
        RedemptionOutcome::Rejected(RedemptionRejection::HostPinRejected(_))
    ));
    let bad_cgpt = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op,
                chatgpt_account_id: "acct".to_owned(),
                access_token: SecretString::new("tok"),
                credit_id: None,
                endpoint_override: Some("https://chatgpt.com/v1/responses".to_owned()),
            },
        ))
        .await;
    assert!(matches!(
        bad_cgpt,
        RedemptionOutcome::Rejected(RedemptionRejection::HostPinRejected(_))
    ));
    assert_eq!(transport.sent().len(), 0);
}

#[tokio::test]
async fn p1_3_per_account_epoch_and_leader_drop_handover() {
    let gate = Arc::new(Notify::new());
    let transport = Arc::new(SequencedTransport::with_gate(Arc::clone(&gate), vec![]));
    let exec = Arc::new(QuotaPollingExecutor::new(
        Arc::clone(&transport),
        FixedQuotaClock::new(1_700_000_000_000),
        QuotaExecutorConfig::default(),
    ));

    // Account B force_refresh MUST NOT break coalescing for Account A!
    let e_a1 = Arc::clone(&exec);
    let e_a2 = Arc::clone(&exec);
    let e_b = Arc::clone(&exec);
    let g = Arc::clone(&gate);
    let entered1 = Arc::clone(&transport.entered);
    let entered2 = Arc::clone(&transport.entered);

    let mut target_b = target("chatgpt", "acc-B", None);
    target_b.force_refresh = true;

    let (ra1, ra2, _rb, _) = tokio::join!(
        e_a1.poll_account(target("chatgpt", "acc-A", None)),
        async move {
            while entered1.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            // Account B forces refresh while Account A is in-flight.
            let b_fut = e_b.poll_account(target_b);
            let a2_fut = e_a2.poll_account(target("chatgpt", "acc-A", None));
            let (ra2, rb) = tokio::join!(a2_fut, b_fut);
            (ra2, rb)
        },
        async move {
            while entered2.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            tokio::task::yield_now().await;
            g.notify_waiters();
        },
        async {}
    );
    let (ra2_val, _rb_val) = ra2;
    assert_eq!(transport.sent().len(), 2); // 1 for acc-A (coalesced), 1 for acc-B!
    assert!(matches!(
        ra1.outcome,
        QuotaPollOutcome::Available {
            coalesced: false,
            ..
        }
    ));
    assert!(matches!(
        ra2_val.outcome,
        QuotaPollOutcome::Available {
            coalesced: true,
            ..
        }
    ));

    // Leader drop: follower promotes OR sees disabled flag cleanly.
    let gate2 = Arc::new(Notify::new());
    let transport2 = Arc::new(SequencedTransport::with_gate(Arc::clone(&gate2), vec![]));
    let exec2 = Arc::new(QuotaPollingExecutor::new(
        Arc::clone(&transport2),
        FixedQuotaClock::new(1_700_000_000_000),
        QuotaExecutorConfig::default(),
    ));
    let mut leader = Box::pin(exec2.poll_account(target("chatgpt", "acc-drop", None)));
    let mut follower = Box::pin(exec2.poll_account(target("chatgpt", "acc-drop", None)));
    // Poll both once so leader enters transport and follower subscribes to watch channel.
    let waker = futures_noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    assert!(leader.as_mut().poll(&mut cx).is_pending());
    assert!(follower.as_mut().poll(&mut cx).is_pending());
    // Disable polling and drop leader -> follower must return Disabled with 0 extra sends!
    exec2.set_polling_enabled(false);
    drop(leader);
    let follower_res = follower.await;
    assert_eq!(follower_res.outcome, QuotaPollOutcome::Disabled);
}

fn futures_noop_waker() -> std::task::Waker {
    std::task::Waker::noop().clone()
}

#[tokio::test]
async fn p1_4_to_p1_7_and_p2_parity_appeal_iso8601_grok_headers_antigravity_and_redaction() {
    // P1-4: phishing appeal URL rejected; support.google.com query stripped; XSS text rejected.
    let phish = json!({
        "error": {
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "This service has been disabled in this account for violation of Terms of Service.",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "TOS_VIOLATION",
                "domain": "cloudcode-pa.googleapis.com",
                "metadata": {
                    "appeal_url": "https://evil.phish/login",
                    "appeal_url_link_text": "<script>alert(1)</script>"
                }
            }]
        }
    });
    let ev = classify_permanent_account_refusal(403, &phish, true).unwrap();
    assert!(ev.evidence.appeal_url.is_none());
    assert!(ev.evidence.appeal_text.is_none());

    let valid_support = json!({
        "error": {
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "This service has been disabled in this account for violation of Terms of Service.",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "TOS_VIOLATION",
                "domain": "cloudcode-pa.googleapis.com",
                "metadata": {
                    "appeal_url": "https://support.google.com/code/contact/appeal?leak=1",
                    "appeal_url_link_text": "Submit appeal"
                }
            }]
        }
    });
    let ev2 = classify_permanent_account_refusal(403, &valid_support, true).unwrap();
    assert_eq!(
        ev2.evidence.appeal_url.as_deref(),
        Some("https://support.google.com/code/contact/appeal")
    );

    // P2-1: New incarnation emits Unpaused even on non-2xx non-refusal (500).
    let tracker = AccountAutoPauseTracker::new();
    let policy = AccountAutoPausePolicy {
        threshold: 1,
        conclusive_only: true,
    };
    assert!(matches!(
        tracker.observe_response("k", "inc-1", policy, 403, Some(&valid_support), 100),
        AccountPauseTransition::Paused(_)
    ));
    assert_eq!(
        tracker.observe_response("k", "inc-2", policy, 500, None, 200),
        AccountPauseTransition::Unpaused
    );

    // P1-5: ISO-8601 parsing matches exact UTC epoch ms.
    assert_eq!(
        parse_iso8601_timestamp_ms("2027-01-03T05:00:00Z"),
        Some(1_798_952_400_000)
    );
    assert_eq!(
        parse_iso8601_timestamp_ms("2027-01-03T07:00:00+02:00"),
        Some(1_798_952_400_000)
    );

    // P1-6 & P1-7: Grok headers & Antigravity remainingPercentage: 1.0 == 99% used (NOT 0%).
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let ag_transport = SequencedTransport::new(vec![
        Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: json!({
                "groups": [{
                    "displayName": "Gemini",
                    "buckets": [
                        { "remainingPercentage": 1.0, "resetTime": "2027-01-03T05:00:00Z" },
                        { "remainingFraction": -0.5 }
                    ]
                }]
            })
            .to_string()
            .into_bytes(),
        }),
        Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: json!({
                "config": {
                    "creditUsagePercent": 50,
                    "currentPeriod": { "type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2027-01-03T05:00:00Z" }
                }
            })
            .to_string()
            .into_bytes(),
        }),
    ]);
    let ag_req = VendorQuotaRequest {
        provider: "google-antigravity".to_owned(),
        account_id: "a1".to_owned(),
        vendor: QuotaVendor::Antigravity,
        base_url: None,
        credential: target("google-antigravity", "a1", None).credential,
        timeout_ms: 8_000,
        observed_headers: None,
        observed_sse_payload: None,
    };
    let ag_out = fetch_vendor_quota(&ag_transport, &clock, &ag_req).await;
    match ag_out {
        VendorFetchOutcome::Available { quota, .. } => {
            assert_eq!(quota.custom_windows.len(), 1);
            assert_eq!(quota.custom_windows[0].percent, 99.0);
            assert_eq!(quota.custom_windows[0].reset_at, Some(1_798_952_400_000));
        }
        other => panic!("expected Available, got {other:?}"),
    }

    let grok_req = VendorQuotaRequest {
        provider: "grok-legacy-oauth".to_owned(),
        account_id: "g1".to_owned(),
        vendor: QuotaVendor::GrokLegacy,
        base_url: None,
        credential: target("grok-legacy-oauth", "g1", None).credential,
        timeout_ms: 8_000,
        observed_headers: None,
        observed_sse_payload: None,
    };
    let grok_out = fetch_vendor_quota(&ag_transport, &clock, &grok_req).await;
    assert!(matches!(grok_out, VendorFetchOutcome::Available { .. }));
    let sent = ag_transport.sent();
    assert_eq!(
        sent[1].headers.get("x-xai-token-auth").map(String::as_str),
        Some("xai-grok-cli")
    );
    assert_eq!(
        sent[1]
            .headers
            .get("x-authenticateresponse")
            .map(String::as_str),
        Some("authenticate-response")
    );

    // P1-6 on Grok RedeemReset header + P2-3 secret redaction in Debug/Display.
    let redeem_transport = Arc::new(SequencedTransport::new(vec![Ok(QuotaHttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: {
            let mut b = vec![0x00, 0, 0, 0, 0, 0x80];
            let tr = b"grpc-status: 0\r\n";
            b.extend_from_slice(&(tr.len() as u32).to_be_bytes());
            b.extend_from_slice(tr);
            b
        },
    })]));
    let coord = PaidRedemptionCoordinator::new(
        InMemoryRedemptionLedger::default(),
        Arc::clone(&redeem_transport),
        clock,
    );
    let op = deterministic_operation_id_v4(RedemptionVendor::GrokResetCoupon, "g", None, "1");
    let _ = coord
        .execute(RedemptionRequest::GrokResetCoupon(GrokResetCouponRequest {
            operation_id: op,
            account_id: "g".to_owned(),
            token_id: "tok_1".to_owned(),
            access_token: SecretString::new(concat!("sk-", "grok-secret-112233")),
            endpoint_override: None,
        }))
        .await;
    assert_eq!(
        redeem_transport.sent()[0]
            .headers
            .get("x-xai-token-auth")
            .map(String::as_str),
        Some("xai-grok-cli")
    );
    let dbg_req = format!("{:?}", redeem_transport.sent()[0]);
    assert!(!dbg_req.contains(concat!("sk-", "grok-secret-112233")));
    let dbg_err = format!(
        "{:?}",
        QuotaHttpError::Transport(concat!("Bearer sk-", "leak-998877").to_owned())
    );
    assert!(!dbg_err.contains(concat!("sk-", "leak-998877")));
    let _ = QuotaHttpMethod::Get;
}
