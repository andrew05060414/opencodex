use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ocx_host::combo::ManualClock;
use ocx_host::combo::jev::{
    DecisionProviderRow, DecisionTestConfig, JevBackendError, JevDecisionBackendClient,
    JevDecisionEngine, JevDecisionRequest, JevDispatchCounters, JevFuture, JevJudgmentRequest,
    JevResolveError, JevSessionPinConfig, JevSessionPinReason, JevSessionPinStore,
    handle_decision_test_request,
};
use ocx_host::combo::jev_pure::{
    JEV_DECISION_TIMEOUT_DEFAULT_MS, JEV_DECISION_TIMEOUT_MAX_MS, JEV_DECISION_TIMEOUT_MIN_MS,
    JevCandidate, JevDecisionBackend, JevGate, JevPacingPoint, JevPacingWindow, JevQuotaTier,
    JevQuotaTiers, JevSpeedTier, SubscriptionChannel, SubscriptionPair, SubscriptionPeerState,
    build_jev_state, choose_jev_paced_tier, is_system_one_endpoint, jev_quota_tier,
    jev_subscription_target_allowed, resolve_decision_timeout_ms, strip_protected_envelopes,
    validate_decision_timeout_ms, validate_self_hosted_api_key,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

struct MockJevBackend {
    kind: JevDecisionBackend,
    delay: Duration,
    result: Result<Value, JevBackendError>,
    captured_requests: Arc<Mutex<Vec<JevJudgmentRequest>>>,
}

impl JevDecisionBackendClient for MockJevBackend {
    fn backend_kind(&self) -> JevDecisionBackend {
        self.kind
    }

    fn judge<'a>(&'a self, req: JevJudgmentRequest) -> JevFuture<'a> {
        let delay = self.delay;
        let res = self.result.clone();
        let captured = self.captured_requests.clone();
        Box::pin(async move {
            captured.lock().unwrap().push(req);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            res
        })
    }
}

fn sample_candidates() -> Vec<JevCandidate> {
    vec![
        JevCandidate {
            key: "openai/gpt-5.6-luna".into(),
            provider: "openai".into(),
            model: "gpt-5.6-luna".into(),
            reasoning_efforts: vec!["low".into(), "medium".into(), "high".into()],
            model_profile: None,
            cost_tier: None,
            quota_tier: Some(JevQuotaTier::Healthy),
            metered: false,
        },
        JevCandidate {
            key: "anthropic/claude-opus".into(),
            provider: "anthropic".into(),
            model: "claude-opus".into(),
            reasoning_efforts: vec!["medium".into(), "high".into()],
            model_profile: None,
            cost_tier: None,
            quota_tier: Some(JevQuotaTier::Healthy),
            metered: false,
        },
    ]
}

#[test]
fn timeout_defaults_to_4s_and_falls_back_on_out_of_bounds() {
    assert_eq!(
        resolve_decision_timeout_ms(None),
        JEV_DECISION_TIMEOUT_DEFAULT_MS
    );
    assert_eq!(
        resolve_decision_timeout_ms(Some(0)),
        JEV_DECISION_TIMEOUT_DEFAULT_MS
    );
    assert_eq!(
        resolve_decision_timeout_ms(Some(500)),
        JEV_DECISION_TIMEOUT_DEFAULT_MS
    );
    assert_eq!(
        resolve_decision_timeout_ms(Some(JEV_DECISION_TIMEOUT_MIN_MS)),
        JEV_DECISION_TIMEOUT_MIN_MS
    );
    assert_eq!(resolve_decision_timeout_ms(Some(15_000)), 15_000);
    assert_eq!(
        resolve_decision_timeout_ms(Some(JEV_DECISION_TIMEOUT_MAX_MS)),
        JEV_DECISION_TIMEOUT_MAX_MS
    );
    assert_eq!(
        resolve_decision_timeout_ms(Some(500_000)),
        JEV_DECISION_TIMEOUT_DEFAULT_MS
    );

    assert_eq!(validate_decision_timeout_ms(None).unwrap(), 4_000);
    assert!(validate_decision_timeout_ms(Some(999)).is_err());
    assert!(validate_decision_timeout_ms(Some(120_001)).is_err());
    assert_eq!(validate_decision_timeout_ms(Some(1_000)).unwrap(), 1_000);
    assert_eq!(
        validate_decision_timeout_ms(Some(120_000)).unwrap(),
        120_000
    );
}

#[tokio::test]
async fn jev_timeout_malformed_and_counter_separation() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let pins = Arc::new(JevSessionPinStore::new(clock.clone()));
    let counters = Arc::new(JevDispatchCounters::new());
    let captured = Arc::new(Mutex::new(Vec::new()));

    // 1) Backend returns malformed/unknown choice -> falls back to first eligible with effort <= medium.
    let bad_backend = Arc::new(MockJevBackend {
        kind: JevDecisionBackend::Typesafe,
        delay: Duration::ZERO,
        result: Ok(json!({ "answers": { "route": { "choice": "evil/unlisted:high" } } })),
        captured_requests: captured.clone(),
    });
    let engine = JevDecisionEngine::new(clock.clone(), pins.clone(), counters.clone(), bad_backend);
    let decision = engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "Solve this bug" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: Some(2_000),
            session_pin: None,
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    assert_eq!(decision.gate, JevGate::Invalid);
    assert_eq!(decision.target_key, "openai/gpt-5.6-luna");
    assert_eq!(decision.effort.as_deref(), Some("medium"));
    assert_eq!(counters.judgment_count(), 1);
    assert_eq!(counters.turn_count(), 0);

    // 2) Backend times out -> falls back to first eligible, never touches turn_count.
    let timeout_backend = Arc::new(MockJevBackend {
        kind: JevDecisionBackend::Systemone,
        delay: Duration::ZERO,
        result: Err(JevBackendError::Timeout),
        captured_requests: captured.clone(),
    });
    let timeout_engine = JevDecisionEngine::new(
        clock.clone(),
        pins.clone(),
        counters.clone(),
        timeout_backend,
    );
    let td = timeout_engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "Quick task" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: Some(1_000),
            session_pin: None,
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    assert_eq!(td.gate, JevGate::Timeout);
    assert_eq!(td.target_key, "openai/gpt-5.6-luna");
    assert_eq!(counters.judgment_count(), 2);
    assert_eq!(counters.turn_count(), 0);

    // 3) Caller cancellation fails closed (never falls back).
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = timeout_engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "Quick task" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: None,
            session_pin: None,
            cancel,
        })
        .await;
    assert_eq!(cancelled, Err(JevResolveError::Cancelled));
    assert_eq!(counters.judgment_count(), 2);
}

#[test]
fn zero_secret_leakage_in_judgment_prompts_and_self_hosted_keys() {
    let bearer_hdr = concat!(
        "Authorization: ",
        "Bea",
        "rer ",
        "topsecret_jwt_token_12345"
    );
    let proj_tok = concat!("sk-", "proj-", "abcdefghijklmnop");
    let ghp_tok = concat!("ghp", "_", "1234567890abcdef1234567890");
    let raw_body = json!({
        "instructions": concat!("SUPER_SECRET_SYSTEM_PROMPT ", "sk-", "live-999999999999"),
        "metadata": { "api_key": concat!("sk-", "meta-111111111111") },
        "input": [
            {
                "role": "user",
                "content": format!(
                    "<system-reminder>hidden_token={}</system-reminder>Debug login with {bearer_hdr} and {proj_tok} and api_key=my_raw_secret_val",
                    concat!("sk-", "hidden-888888888")
                )
            },
            {
                "type": "function_call",
                "call_id": "c1",
                "name": "read_env"
            },
            {
                "type": "function_call_output",
                "call_id": "c1",
                "output": format!("<environment_context>SECRET_ENV=1</environment_context>Result: {ghp_tok}")
            }
        ]
    });

    let state = build_jev_state(&raw_body, &sample_candidates());
    let serialized = state.to_string();
    for forbidden in [
        "SUPER_SECRET_SYSTEM_PROMPT",
        concat!("sk-", "live-999999999999"),
        concat!("sk-", "meta-111111111111"),
        concat!("sk-", "hidden-888888888"),
        "topsecret_jwt_token_12345",
        proj_tok,
        "my_raw_secret_val",
        "SECRET_ENV",
        ghp_tok,
    ] {
        assert!(
            !serialized.contains(forbidden),
            "secret leaked into JEV judgment prompt: {forbidden} in {serialized}"
        );
    }
    assert!(serialized.contains("Debug login"));
    assert_eq!(
        strip_protected_envelopes("<codex_internal_context>fallback goal</codex_internal_context>"),
        "fallback goal"
    );
    assert_eq!(
        strip_protected_envelopes(
            "<system-reminder><codex_internal_context>nested</codex_internal_context></system-reminder>"
        ),
        ""
    );

    // Self-hosted rows cannot borrow TypeSafe env keys or cross-provider keychain refs.
    assert!(validate_self_hosted_api_key("ollama-jev", Some("$TYPESAFE_API_KEY")).is_err());
    assert!(validate_self_hosted_api_key("ollama-jev", Some("${JEV_API_KEY}")).is_err());
    assert!(validate_self_hosted_api_key("ollama-jev", Some("keychain:openai/main")).is_err());
    assert!(validate_self_hosted_api_key("ollama-jev", Some("keychain:ollama-jev:tok")).is_err());
    assert!(validate_self_hosted_api_key("ollama-jev", Some("keychain:ollama-jev/pool-1")).is_ok());
    assert!(validate_self_hosted_api_key("ollama-jev", Some("keychain:ollama-jev")).is_ok());
    assert!(is_system_one_endpoint("http://127.0.0.1:11434/systemone"));
    assert!(is_system_one_endpoint("http://[::1]:11434/systemone"));
    assert!(is_system_one_endpoint("http://[fc00::1]:8080/systemone"));
    assert!(is_system_one_endpoint(
        "http://[::ffff:127.0.0.1]:8080/systemone"
    ));
    assert!(!is_system_one_endpoint("http://evil.example/systemone"));
    assert!(!is_system_one_endpoint("http://127.evil.com/systemone"));
    assert!(!is_system_one_endpoint("http://10.attacker.org/systemone"));
    assert!(!is_system_one_endpoint("http://172.16.evil.com/systemone"));
    assert!(!is_system_one_endpoint("http://192.168.evil.com/systemone"));
    assert!(!is_system_one_endpoint("https://:443/v1/systemone"));
    assert!(!is_system_one_endpoint("https://foo bar/v1/systemone"));
    assert!(!is_system_one_endpoint(
        "https://user:pass@api.typesafe.ai/v1/systemone"
    ));
}

#[tokio::test]
async fn jev_session_pin_reuses_and_honors_ttl_quota_and_failure_fence() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let pins = Arc::new(JevSessionPinStore::new(clock.clone()));
    let counters = Arc::new(JevDispatchCounters::new());
    let captured = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(MockJevBackend {
        kind: JevDecisionBackend::Typesafe,
        delay: Duration::ZERO,
        result: Ok(json!({
            "answers": { "route": { "choice": "anthropic/claude-opus:high", "confidence": 0.91 } }
        })),
        captured_requests: captured,
    });
    let engine = JevDecisionEngine::new(clock.clone(), pins.clone(), counters.clone(), backend);
    let pin_cfg = JevSessionPinConfig::validated(120_000, false).unwrap();

    // Turn 1: decides and commits pin.
    let snap1 = pins.snapshot_for_request("loopback", "c1", "lane-1");
    let d1 = engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "complex refactor" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: None,
            session_pin: Some((pin_cfg, snap1.clone())),
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    assert_eq!(d1.gate, JevGate::Apply);
    assert_eq!(d1.target_key, "anthropic/claude-opus");
    assert_eq!(counters.judgment_count(), 1);
    engine.commit_pin_completion(&snap1, "anthropic/claude-opus", &d1);

    // Turn 2 (within TTL): hits pin with 0 additional judgment dispatches.
    let snap2 = pins.snapshot_for_request("loopback", "c1", "lane-1");
    let d2 = engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "follow-up" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: None,
            session_pin: Some((pin_cfg, snap2.clone())),
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    assert!(d2.pinned);
    assert_eq!(d2.pin_reason, Some(JevSessionPinReason::Session));
    assert_eq!(counters.judgment_count(), 1);

    // Failure fence: an in-flight turn started before a failure cannot write the pin back.
    let inflight_snap = pins.snapshot_for_request("loopback", "c1", "lane-1");
    pins.forget_on_failure(&snap2);
    engine.commit_pin_completion(&inflight_snap, "anthropic/claude-opus", &d1);

    // Next turn sees no pin (miss) and calls backend again.
    let snap3 = pins.snapshot_for_request("loopback", "c1", "lane-1");
    let d3 = engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "after failure" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: None,
            session_pin: Some((pin_cfg, snap3.clone())),
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    assert!(!d3.pinned);
    assert_eq!(counters.judgment_count(), 2);

    // Commit again, then expire TTL -> released with `Expired`.
    engine.commit_pin_completion(&snap3, "anthropic/claude-opus", &d3);
    clock.advance_ms(120_000);
    let snap4 = pins.snapshot_for_request("loopback", "c1", "lane-1");
    let d4 = engine
        .decide(&JevDecisionRequest {
            body: json!({ "input": "after ttl" }),
            candidates: sample_candidates(),
            subscription_fallback: false,
            timeout_ms: None,
            session_pin: Some((pin_cfg, snap4)),
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    assert!(!d4.pinned);
    assert_eq!(d4.pin_reason, Some(JevSessionPinReason::Expired));
}

#[test]
fn jev_quota_pacing_and_post_exhaustion_subscription_fallback() {
    let now = 1_700_003_600_000u64;
    let reset = now + 3_600_000;
    let win = JevPacingWindow {
        min_span_ms: 1_800_000,
        percent: 15.0,
        observed_at_ms: now,
        reset_at_ms: reset,
    };
    let history = [
        JevPacingPoint {
            at_ms: now - 3_600_000,
            percent: 5.0,
            reset_at_ms: reset,
            tier: Some(JevSpeedTier::Standard),
        },
        JevPacingPoint {
            at_ms: now - 1_800_000,
            percent: 10.0,
            reset_at_ms: reset,
            tier: Some(JevSpeedTier::Standard),
        },
        JevPacingPoint {
            at_ms: now,
            percent: 15.0,
            reset_at_ms: reset,
            tier: Some(JevSpeedTier::Standard),
        },
    ];
    // 10%/hr * 3 (fast) = 30% -> 15 + 30 = 45% <= 95% (sustainable Fast).
    // 10%/hr * 8 (ultrafast) = 80% -> 15 + 80 = 95% <= 95% (sustainable Ultrafast).
    assert_eq!(
        choose_jev_paced_tier(
            &[(win, &history)],
            &[JevSpeedTier::Fast, JevSpeedTier::Ultrafast],
            now
        ),
        JevSpeedTier::Ultrafast
    );
    // Insufficient history -> Standard.
    assert_eq!(
        choose_jev_paced_tier(&[(win, &history[2..])], &[JevSpeedTier::Fast], now),
        JevSpeedTier::Standard
    );
    assert_eq!(
        jev_quota_tier(92.0, JevQuotaTiers::default()),
        JevQuotaTier::NearlyExhausted
    );

    // Post-exhaustion subscription fallback.
    let sub_healthy = SubscriptionPeerState {
        model: "gpt-5.6".into(),
        channel: SubscriptionChannel::Subscription(SubscriptionPair::OpenAi),
        confirmed_exhausted: false,
        observed_at_ms: now,
        reset_at_ms: Some(reset),
    };
    let sub_exhausted = SubscriptionPeerState {
        confirmed_exhausted: true,
        ..sub_healthy.clone()
    };
    let paid_api = SubscriptionPeerState {
        model: "gpt-5.6".into(),
        channel: SubscriptionChannel::PaidApi(SubscriptionPair::OpenAi),
        confirmed_exhausted: false,
        observed_at_ms: now,
        reset_at_ms: None,
    };

    // Denied while subscription peer is healthy.
    assert!(!jev_subscription_target_allowed(
        &paid_api,
        &[sub_healthy],
        true,
        now
    ));
    // Denied without paid consent even if exhausted.
    assert!(!jev_subscription_target_allowed(
        &paid_api,
        std::slice::from_ref(&sub_exhausted),
        false,
        now
    ));
    // Admitted once consent == true AND matching peer has fresh confirmed exhaustion.
    assert!(jev_subscription_target_allowed(
        &paid_api,
        &[sub_exhausted],
        true,
        now
    ));
}

#[tokio::test]
async fn decision_test_endpoint_validates_inputs_and_runs_probe() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let pins = Arc::new(JevSessionPinStore::new(clock.clone()));
    let counters = Arc::new(JevDispatchCounters::new());
    let captured = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(MockJevBackend {
        kind: JevDecisionBackend::Systemone,
        delay: Duration::ZERO,
        result: Ok(json!({ "answers": { "route": { "choice": "probe/decision:low" } } })),
        captured_requests: captured,
    });
    let engine = JevDecisionEngine::new(clock, pins, counters.clone(), backend);

    let mut providers = HashMap::new();
    providers.insert(
        "local-jev".to_owned(),
        DecisionProviderRow {
            adapter: "jev-decision".into(),
            base_url: Some("http://127.0.0.1:11434/systemone".into()),
            default_model: Some("tev1".into()),
            api_key: None,
            disabled: false,
        },
    );
    providers.insert(
        "disabled-jev".to_owned(),
        DecisionProviderRow {
            adapter: "jev-decision".into(),
            base_url: Some("http://127.0.0.1:11434/systemone".into()),
            default_model: Some("tev1".into()),
            api_key: None,
            disabled: true,
        },
    );
    let cfg = DecisionTestConfig { providers };

    let (st_bad, _) = handle_decision_test_request(
        br#"{"decisionProvider":"local-jev","decisionModel":"openai/m1"}"#,
        &cfg,
        &engine,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(st_bad, 400);

    let (st_range, _) = handle_decision_test_request(
        br#"{"decisionProvider":"local-jev","decisionTimeoutMs":500}"#,
        &cfg,
        &engine,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(st_range, 400);

    let (st_dis, body_dis) = handle_decision_test_request(
        br#"{"decisionProvider":"disabled-jev"}"#,
        &cfg,
        &engine,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(st_dis, 400);
    assert_eq!(body_dis["issue"], "disabled");

    let (st_ok, body_ok) = handle_decision_test_request(
        br#"{"decisionProvider":"local-jev","decisionTimeoutMs":4000}"#,
        &cfg,
        &engine,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(st_ok, 200);
    assert_eq!(body_ok["ok"], true);
    assert_eq!(body_ok["gate"], "apply");
    assert_eq!(body_ok["effort"], "low");
    assert_eq!(counters.judgment_count(), 1);
    assert_eq!(counters.turn_count(), 0);
}

#[test]
fn jev_pacing_recent_burst_caps_speed_tier_to_standard() {
    let now = 1_700_000_000_000u64;
    let reset = now + 4 * 3_600_000;
    let win = JevPacingWindow {
        min_span_ms: 15 * 60_000,
        percent: 30.0,
        observed_at_ms: now,
        reset_at_ms: reset,
    };
    let burst_hist = vec![
        JevPacingPoint {
            at_ms: now - 4 * 3_600_000,
            percent: 10.0,
            reset_at_ms: reset,
            tier: Some(JevSpeedTier::Standard),
        },
        JevPacingPoint {
            at_ms: now - 3_600_000,
            percent: 10.0,
            reset_at_ms: reset,
            tier: Some(JevSpeedTier::Standard),
        },
        JevPacingPoint {
            at_ms: now,
            percent: 30.0,
            reset_at_ms: reset,
            tier: Some(JevSpeedTier::Standard),
        },
    ];
    assert_eq!(
        choose_jev_paced_tier(
            &[(win, &burst_hist)],
            &[JevSpeedTier::Fast, JevSpeedTier::Ultrafast],
            now
        ),
        JevSpeedTier::Standard
    );
}
