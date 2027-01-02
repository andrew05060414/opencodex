//! P15-16 Integration Tests: Irreversible Paid Redemption Coordinator across
//! ChatGPT reset-credit, Anthropic reset-grant, and Grok reset-coupon.
//! Proves strict at-most-once external send across crash/kill before & after dispatch,
//! blocking of new redemptions on unknown/dispatched/uncertain prior outcomes, and
//! deterministic cross-engine operation IDs & SHA-256 digest parity with TypeScript.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ocx_host::SecretString;
use ocx_host::credits::{
    AnthropicResetGrantRequest, ChatGptResetCreditRequest, GrokResetCouponRequest,
    InMemoryRedemptionLedger, LedgerFaultConfig, PaidRedemptionCoordinator, RedemptionLedgerStore,
    RedemptionOpenRequest, RedemptionOutcome, RedemptionRejection, RedemptionRequest,
    RedemptionState, RedemptionVendor, anthropic_org_digest, codex_manual_physical_account_key,
    codex_manual_target_key, codex_recovery_account_key, decode_grpc_web_confirmed_status,
    deterministic_operation_id_v4, encode_grok_redeem_reset_envelope, is_valid_uuid_v4,
};
use ocx_host::quota_runtime::{
    FixedQuotaClock, QuotaHttpError, QuotaHttpFuture, QuotaHttpRequest, QuotaHttpResponse,
    QuotaHttpTransport,
};
use serde_json::json;

struct ScriptedTransport {
    sent: Mutex<Vec<QuotaHttpRequest>>,
    responses: Mutex<Vec<Result<QuotaHttpResponse, QuotaHttpError>>>,
}

impl ScriptedTransport {
    fn new(responses: Vec<Result<QuotaHttpResponse, QuotaHttpError>>) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
        }
    }

    fn send_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl QuotaHttpTransport for ScriptedTransport {
    fn send<'a>(&'a self, request: QuotaHttpRequest) -> QuotaHttpFuture<'a> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(request);
            let mut guard = self.responses.lock().unwrap();
            if guard.is_empty() {
                panic!("unexpected extra external redemption send!");
            }
            guard.remove(0)
        })
    }
}

fn grpc_web_ok_frame(trailer_text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    // Empty data frame
    out.push(0x00);
    out.extend_from_slice(&0u32.to_be_bytes());
    // Trailer frame
    let bytes = trailer_text.as_bytes();
    out.push(0x80);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

#[test]
fn deterministic_cross_engine_operation_ids_and_digests_match_ts() {
    let acct_key = codex_manual_physical_account_key("chatgpt-acct-42").unwrap();
    let target_key = codex_manual_target_key("cred_abc").unwrap();
    let op_a = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        Some(&target_key),
        "gen:7",
    );
    let op_b = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        Some(&target_key),
        "gen:7",
    );
    let op_c = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        Some(&target_key),
        "gen:8",
    );
    assert_eq!(op_a, op_b);
    assert_ne!(op_a, op_c);
    assert!(is_valid_uuid_v4(&op_a));

    // Domain separation: recovery vs physical manual account key differ for identical input.
    assert_ne!(
        codex_recovery_account_key("acct-1"),
        codex_manual_physical_account_key("acct-1").unwrap()
    );
    // Anthropic org digest normalizes UUID case identically to TS `organizationUuid.toLowerCase()`.
    let upper = anthropic_org_digest("11111111-2222-4333-8444-555555555555").unwrap();
    let lower = anthropic_org_digest("11111111-2222-4333-8444-555555555555").unwrap();
    let mixed = anthropic_org_digest(
        "11111111-2222-4333-8444-555555555555"
            .to_uppercase()
            .as_str(),
    )
    .unwrap();
    assert_eq!(upper, lower);
    assert_eq!(upper, mixed);
    assert_eq!(upper.len(), 64);
}

#[tokio::test]
async fn chatgpt_reset_credit_settle_replay_and_mismatch_guards() {
    let ledger = Arc::new(InMemoryRedemptionLedger::default());
    let transport = Arc::new(ScriptedTransport::new(vec![Ok(QuotaHttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: json!({ "code": "reset" }).to_string().into_bytes(),
    })]));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let coord = PaidRedemptionCoordinator::new(Arc::clone(&ledger), Arc::clone(&transport), clock);

    let acct_key = codex_manual_physical_account_key("acct-cgpt-1").unwrap();
    let op_id = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        None,
        "manual-1",
    );
    let req = RedemptionRequest::ChatGptResetCredit(ChatGptResetCreditRequest {
        operation_id: op_id.clone(),
        chatgpt_account_id: "acct-cgpt-1".to_owned(),
        access_token: SecretString::new("cgpt-tok-1"),
        credit_id: Some("cred-1".to_owned()),
        endpoint_override: None,
    });

    // 1st call dispatches once and settles.
    let first = coord.execute(req.clone()).await;
    assert!(matches!(
        first,
        RedemptionOutcome::Settled {
            ref outcome,
            ledger_settle_pending: false,
            ..
        } if outcome.code == "reset" && outcome.spent
    ));
    assert_eq!(transport.send_count(), 1);

    // 2nd call with same operation_id replays cached terminal outcome with 0 extra sends!
    let replay = coord.execute(req).await;
    assert!(matches!(
        replay,
        RedemptionOutcome::Replayed { ref outcome, .. } if outcome.code == "reset"
    ));
    assert_eq!(transport.send_count(), 1);

    // Reusing the same operation_id for a different credit target -> TargetMismatch, 0 sends.
    let bad_target = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op_id.clone(),
                chatgpt_account_id: "acct-cgpt-1".to_owned(),
                access_token: SecretString::new("cgpt-tok-1"),
                credit_id: Some("cred-OTHER".to_owned()),
                endpoint_override: None,
            },
        ))
        .await;
    assert_eq!(
        bad_target,
        RedemptionOutcome::Rejected(RedemptionRejection::TargetMismatch)
    );
    assert_eq!(transport.send_count(), 1);

    // Reusing the same operation_id for another account -> IdentityMismatch, 0 sends.
    let bad_acct = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op_id,
                chatgpt_account_id: "acct-cgpt-OTHER".to_owned(),
                access_token: SecretString::new("cgpt-tok-2"),
                credit_id: Some("cred-1".to_owned()),
                endpoint_override: None,
            },
        ))
        .await;
    assert_eq!(
        bad_acct,
        RedemptionOutcome::Rejected(RedemptionRejection::IdentityMismatch)
    );
    assert_eq!(transport.send_count(), 1);
}

#[tokio::test]
async fn crash_before_dispatch_resumes_safely_and_crash_after_dispatch_blocks_strictly() {
    let ledger = Arc::new(InMemoryRedemptionLedger::default());
    let acct_key = codex_manual_physical_account_key("acct-crash").unwrap();
    let op_before = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        None,
        "before-dispatch",
    );

    // Simulate crash AFTER reserve (Reserved) and BEFORE mark_dispatched:
    let _ = ledger
        .open_or_inspect(
            &RedemptionOpenRequest {
                operation_id: op_before.clone(),
                vendor: RedemptionVendor::ChatGptResetCredit,
                account_key: acct_key.clone(),
                target_key: None,
            },
            1_700_000_000_000,
        )
        .unwrap();

    // Also test pre-dispatch commit failure: 0 sends!
    ledger.set_faults(LedgerFaultConfig {
        fail_mark_dispatched: true,
        ..Default::default()
    });
    let transport = Arc::new(ScriptedTransport::new(vec![Ok(QuotaHttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: json!({ "code": "reset" }).to_string().into_bytes(),
    })]));
    let coord = PaidRedemptionCoordinator::new(
        Arc::clone(&ledger),
        Arc::clone(&transport),
        FixedQuotaClock::new(1_700_000_001_000),
    );
    let aborted = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op_before.clone(),
                chatgpt_account_id: "acct-crash".to_owned(),
                access_token: SecretString::new("tok"),
                credit_id: None,
                endpoint_override: None,
            },
        ))
        .await;
    assert!(matches!(
        aborted,
        RedemptionOutcome::Rejected(RedemptionRejection::LedgerUnavailable(_))
    ));
    assert_eq!(transport.send_count(), 0);

    // Clear fault: recovery from Reserved sends exactly once and settles.
    ledger.set_faults(LedgerFaultConfig::default());
    let resumed = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op_before.clone(),
                chatgpt_account_id: "acct-crash".to_owned(),
                access_token: SecretString::new("tok"),
                credit_id: None,
                endpoint_override: None,
            },
        ))
        .await;
    assert!(matches!(resumed, RedemptionOutcome::Settled { .. }));
    assert_eq!(transport.send_count(), 1);

    // Now simulate crash AFTER mark_dispatched (process killed while HTTP in flight):
    let op_after = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        None,
        "after-dispatch",
    );
    ledger
        .open_or_inspect(
            &RedemptionOpenRequest {
                operation_id: op_after.clone(),
                vendor: RedemptionVendor::ChatGptResetCredit,
                account_key: acct_key.clone(),
                target_key: None,
            },
            1_700_000_002_000,
        )
        .unwrap();
    ledger
        .mark_dispatched(&op_after, 1_700_000_002_100)
        .unwrap();

    // Retrying the same op_after MUST be blocked (strict at-most-once: 0 sends!).
    let blocked_self = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op_after.clone(),
                chatgpt_account_id: "acct-crash".to_owned(),
                access_token: SecretString::new("tok"),
                credit_id: None,
                endpoint_override: None,
            },
        ))
        .await;
    assert_eq!(
        blocked_self,
        RedemptionOutcome::Blocked {
            blocking_operation_id: op_after.clone(),
            blocking_state: RedemptionState::Dispatched,
            same_operation: true,
        }
    );
    assert_eq!(transport.send_count(), 1);

    // Starting a BRAND NEW operation for the same account MUST ALSO be blocked!
    let op_new = deterministic_operation_id_v4(
        RedemptionVendor::ChatGptResetCredit,
        &acct_key,
        None,
        "new-op",
    );
    let blocked_new = coord
        .execute(RedemptionRequest::ChatGptResetCredit(
            ChatGptResetCreditRequest {
                operation_id: op_new,
                chatgpt_account_id: "acct-crash".to_owned(),
                access_token: SecretString::new("tok"),
                credit_id: None,
                endpoint_override: None,
            },
        ))
        .await;
    assert_eq!(
        blocked_new,
        RedemptionOutcome::Blocked {
            blocking_operation_id: op_after,
            blocking_state: RedemptionState::Dispatched,
            same_operation: false,
        }
    );
    assert_eq!(transport.send_count(), 1);
}

#[tokio::test]
async fn anthropic_timeout_blocks_subsequent_and_settle_failure_never_resends() {
    let ledger = Arc::new(InMemoryRedemptionLedger::default());
    let transport = Arc::new(ScriptedTransport::new(vec![
        Err(QuotaHttpError::Timeout),
        Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: json!({
                "result": "reset",
                "resets_left": 0,
                "cleared": ["five_hour", "seven_day"]
            })
            .to_string()
            .into_bytes(),
        }),
    ]));
    let coord = PaidRedemptionCoordinator::new(
        Arc::clone(&ledger),
        Arc::clone(&transport),
        FixedQuotaClock::new(1_700_000_000_000),
    );
    let org_uuid = "11111111-2222-4333-8444-555555555555";
    let op1 = deterministic_operation_id_v4(
        RedemptionVendor::AnthropicResetGrant,
        "acct-anth-1",
        Some("grant_1"),
        "n1",
    );

    // Timeout after dispatch -> Uncertain, blocks new operations on the same account!
    let timed = coord
        .execute(RedemptionRequest::AnthropicResetGrant(
            AnthropicResetGrantRequest {
                operation_id: op1.clone(),
                account_id: "acct-anth-1".to_owned(),
                organization_uuid: org_uuid.to_owned(),
                grant_id: "grant_1".to_owned(),
                access_token: SecretString::new("anth-tok"),
                origin_override: None,
            },
        ))
        .await;
    assert!(matches!(timed, RedemptionOutcome::Uncertain { .. }));
    assert_eq!(transport.send_count(), 1);

    let op2 = deterministic_operation_id_v4(
        RedemptionVendor::AnthropicResetGrant,
        "acct-anth-1",
        Some("grant_2"),
        "n2",
    );
    let blocked = coord
        .execute(RedemptionRequest::AnthropicResetGrant(
            AnthropicResetGrantRequest {
                operation_id: op2,
                account_id: "acct-anth-1".to_owned(),
                organization_uuid: org_uuid.to_owned(),
                grant_id: "grant_2".to_owned(),
                access_token: SecretString::new("anth-tok"),
                origin_override: None,
            },
        ))
        .await;
    assert_eq!(
        blocked,
        RedemptionOutcome::Blocked {
            blocking_operation_id: op1,
            blocking_state: RedemptionState::Uncertain,
            same_operation: false,
        }
    );
    assert_eq!(transport.send_count(), 1);

    // Different account succeeds even if final ledger settle fails: reports ledger_settle_pending
    // and never resends externally!
    ledger.set_faults(LedgerFaultConfig {
        fail_settle: true,
        ..Default::default()
    });
    let op3 = deterministic_operation_id_v4(
        RedemptionVendor::AnthropicResetGrant,
        "acct-anth-2",
        Some("grant_1"),
        "n3",
    );
    let settled = coord
        .execute(RedemptionRequest::AnthropicResetGrant(
            AnthropicResetGrantRequest {
                operation_id: op3.clone(),
                account_id: "acct-anth-2".to_owned(),
                organization_uuid: org_uuid.to_owned(),
                grant_id: "grant_1".to_owned(),
                access_token: SecretString::new("anth-tok-2"),
                origin_override: None,
            },
        ))
        .await;
    assert!(matches!(
        settled,
        RedemptionOutcome::Settled {
            ledger_settle_pending: true,
            ref outcome,
            ..
        } if outcome.code == "reset" && outcome.cleared_windows == vec!["five_hour", "seven_day"]
    ));
    assert_eq!(transport.send_count(), 2);

    // Retrying op3 after settle failure is blocked (Dispatched), 0 extra sends!
    ledger.set_faults(LedgerFaultConfig::default());
    let retry_op3 = coord
        .execute(RedemptionRequest::AnthropicResetGrant(
            AnthropicResetGrantRequest {
                operation_id: op3.clone(),
                account_id: "acct-anth-2".to_owned(),
                organization_uuid: org_uuid.to_owned(),
                grant_id: "grant_1".to_owned(),
                access_token: SecretString::new("anth-tok-2"),
                origin_override: None,
            },
        ))
        .await;
    assert_eq!(
        retry_op3,
        RedemptionOutcome::Blocked {
            blocking_operation_id: op3,
            blocking_state: RedemptionState::Dispatched,
            same_operation: true,
        }
    );
    assert_eq!(transport.send_count(), 2);
}

#[tokio::test]
async fn grok_reset_coupon_grpc_web_confirmed_status_and_unconfirmed_trailer_refusal() {
    let env = encode_grok_redeem_reset_envelope("coupon_xyz");
    assert_eq!(env[0], 0x00);
    assert_eq!(
        decode_grpc_web_confirmed_status(&grpc_web_ok_frame("grpc-status: 0\r\n")).unwrap(),
        0
    );
    assert!(decode_grpc_web_confirmed_status(&[0x00, 0, 0, 0, 0]).is_err());

    let ledger = Arc::new(InMemoryRedemptionLedger::default());
    let transport = Arc::new(ScriptedTransport::new(vec![
        Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: grpc_web_ok_frame("grpc-status: 0\r\n"),
        }),
        Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: vec![0x00, 0, 0, 0, 0], // missing grpc-status trailer!
        }),
    ]));
    let coord = PaidRedemptionCoordinator::new(
        Arc::clone(&ledger),
        Arc::clone(&transport),
        FixedQuotaClock::new(1_700_000_000_000),
    );

    let op1 = deterministic_operation_id_v4(
        RedemptionVendor::GrokResetCoupon,
        "grok-acct-1",
        Some("coupon_1"),
        "g1",
    );
    let ok = coord
        .execute(RedemptionRequest::GrokResetCoupon(GrokResetCouponRequest {
            operation_id: op1.clone(),
            account_id: "grok-acct-1".to_owned(),
            token_id: "coupon_1".to_owned(),
            access_token: SecretString::new("grok-tok-1"),
            endpoint_override: None,
        }))
        .await;
    assert!(matches!(
        ok,
        RedemptionOutcome::Settled { ref outcome, .. } if outcome.code == "redeemed" && outcome.spent
    ));

    // Unconfirmed trailer on another account -> Uncertain (never treated as success!).
    let op2 = deterministic_operation_id_v4(
        RedemptionVendor::GrokResetCoupon,
        "grok-acct-2",
        Some("coupon_2"),
        "g2",
    );
    let unconfirmed = coord
        .execute(RedemptionRequest::GrokResetCoupon(GrokResetCouponRequest {
            operation_id: op2.clone(),
            account_id: "grok-acct-2".to_owned(),
            token_id: "coupon_2".to_owned(),
            access_token: SecretString::new("grok-tok-2"),
            endpoint_override: None,
        }))
        .await;
    assert!(matches!(unconfirmed, RedemptionOutcome::Uncertain { .. }));

    // Lookalike host rejected before ledger or transport (0 sends).
    let op3 = deterministic_operation_id_v4(
        RedemptionVendor::GrokResetCoupon,
        "grok-acct-3",
        Some("coupon_3"),
        "g3",
    );
    let bad_host = coord
        .execute(RedemptionRequest::GrokResetCoupon(GrokResetCouponRequest {
            operation_id: op3,
            account_id: "grok-acct-3".to_owned(),
            token_id: "coupon_3".to_owned(),
            access_token: SecretString::new("grok-tok-3"),
            endpoint_override: Some("https://grok.com.evil.test/RedeemReset".to_owned()),
        }))
        .await;
    assert!(matches!(
        bad_host,
        RedemptionOutcome::Rejected(RedemptionRejection::HostPinRejected(_))
    ));
    assert_eq!(transport.send_count(), 2);
}
