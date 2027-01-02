//! P15-15 Integration Tests: Unified Quota Polling Executor, Single-In-Flight Coalescing,
//! Host-Pinning, Redirect Blocking, Header Learning, Reset Detection, Auto-Pause & Events.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ocx_host::SecretString;
use ocx_host::quota_runtime::{
    AccountAutoPausePolicy, AccountEventKind, AccountPauseReason, AccountPauseTransition,
    AccountStateChange, FixedQuotaClock, QuotaAccountTarget, QuotaExecutorConfig, QuotaFailureCode,
    QuotaHttpError, QuotaHttpFuture, QuotaHttpRequest, QuotaHttpResponse, QuotaHttpTransport,
    QuotaPollOutcome, QuotaPollingExecutor, QuotaResetKind, QuotaUnavailableReason,
    QuotaWindowObservation, VendorCredential, classify_permanent_account_refusal,
    detect_quota_reset, is_conclusive_account_ban, parse_anthropic_ratelimit_headers,
    parse_codex_quota_headers,
};
use serde_json::json;
use tokio::sync::Notify;

type ResponderFn =
    Box<dyn Fn(&QuotaHttpRequest) -> Result<QuotaHttpResponse, QuotaHttpError> + Send + Sync>;

struct RecordingTransport {
    requests: Mutex<Vec<QuotaHttpRequest>>,
    responder: ResponderFn,
    gate: Option<Arc<Notify>>,
    entered: Arc<AtomicUsize>,
}

impl RecordingTransport {
    fn new(
        responder: impl Fn(&QuotaHttpRequest) -> Result<QuotaHttpResponse, QuotaHttpError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responder: Box::new(responder),
            gate: None,
            entered: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn with_gate(
        gate: Arc<Notify>,
        responder: impl Fn(&QuotaHttpRequest) -> Result<QuotaHttpResponse, QuotaHttpError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responder: Box::new(responder),
            gate: Some(gate),
            entered: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn sent_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl QuotaHttpTransport for RecordingTransport {
    fn send<'a>(&'a self, request: QuotaHttpRequest) -> QuotaHttpFuture<'a> {
        Box::pin(async move {
            self.entered.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            let res = (self.responder)(&request);
            self.requests.lock().unwrap().push(request);
            res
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
            access_token: SecretString::new(concat!("sk-", "test-secret-token-998877")),
            upstream_account_id: Some("acct_123".to_owned()),
            project_id: Some("proj_123".to_owned()),
            kiro_profile_arn: Some("arn:aws:codewhisperer:us-east-1:123:profile/abc".to_owned()),
            kiro_region: Some("us-east-1".to_owned()),
        },
        force_refresh: false,
        observed_headers: None,
        observed_sse_payload: None,
    }
}

#[tokio::test]
async fn disabled_polling_sends_zero_requests() {
    let transport = Arc::new(RecordingTransport::new(|_| {
        panic!("transport must never be called when polling is disabled")
    }));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let exec = QuotaPollingExecutor::new(
        Arc::clone(&transport),
        clock,
        QuotaExecutorConfig {
            polling_enabled: false,
            ..Default::default()
        },
    );
    let report = exec.poll_account(target("chatgpt", "acc-1", None)).await;
    assert_eq!(report.outcome, QuotaPollOutcome::Disabled);
    assert_eq!(transport.sent_count(), 0);
}

#[tokio::test]
async fn concurrent_polls_coalesce_to_single_in_flight_request() {
    let gate = Arc::new(Notify::new());
    let transport = Arc::new(RecordingTransport::with_gate(Arc::clone(&gate), |_| {
        Ok(QuotaHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: json!({
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 42.0,
                        "limit_window_seconds": 18000,
                        "reset_at": 1_700_018_000
                    }
                }
            })
            .to_string()
            .into_bytes(),
        })
    }));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let exec = Arc::new(QuotaPollingExecutor::new(
        Arc::clone(&transport),
        clock,
        QuotaExecutorConfig::default(),
    ));

    let e1 = Arc::clone(&exec);
    let e2 = Arc::clone(&exec);
    let e3 = Arc::clone(&exec);
    let g = Arc::clone(&gate);
    let entered = Arc::clone(&transport.entered);

    let (r1, r2, r3, _) = tokio::join!(
        e1.poll_account(target("chatgpt", "acc-shared", None)),
        e2.poll_account(target("chatgpt", "acc-shared", None)),
        e3.poll_account(target("chatgpt", "acc-shared", None)),
        async move {
            while entered.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            tokio::task::yield_now().await;
            g.notify_waiters();
        }
    );

    assert_eq!(transport.sent_count(), 1);
    let coalesced_count = [&r1, &r2, &r3]
        .iter()
        .filter(|r| {
            matches!(
                r.outcome,
                QuotaPollOutcome::Available {
                    coalesced: true,
                    ..
                }
            )
        })
        .count();
    assert_eq!(coalesced_count, 2);
}

#[tokio::test]
async fn host_pinning_and_redirects_leak_zero_credential_bytes_and_block_inference() {
    let transport = Arc::new(RecordingTransport::new(|req| {
        if req.url.contains("api.anthropic.com") {
            return Ok(QuotaHttpResponse {
                status: 302,
                headers: BTreeMap::from([(
                    "Location".to_owned(),
                    "https://evil.example/steal".to_owned(),
                )]),
                body: Vec::new(),
            });
        }
        panic!(
            "lookalike or inference request must never reach transport: {}",
            req.url
        );
    }));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let exec = QuotaPollingExecutor::new(
        Arc::clone(&transport),
        clock,
        QuotaExecutorConfig::default(),
    );

    // 1. Lookalike host, userinfo smuggling, non-HTTPS, IP literal, non-443 port -> 0 requests sent.
    for bad_url in [
        "https://chatgpt.com.evil.test/backend-api/wham/usage",
        "https://user:pass@chatgpt.com/backend-api/wham/usage",
        "http://chatgpt.com/backend-api/wham/usage",
        "https://chatgpt.com:8443/backend-api/wham/usage",
        "https://chatgpt.com\\@evil.test/backend-api/wham/usage",
        "https://127.0.0.1/backend-api/wham/usage",
    ] {
        let rep = exec
            .poll_account(target("chatgpt", "acc-pin", Some(bad_url)))
            .await;
        assert!(matches!(
            rep.outcome,
            QuotaPollOutcome::Unavailable {
                reason: QuotaUnavailableReason::HostPinRejected { .. },
                ..
            }
        ));
    }
    assert_eq!(transport.sent_count(), 0);

    // 2. Model inference path on canonical host -> forbidden (zero inference turns during polling!).
    let inf = exec
        .poll_account(target(
            "chatgpt",
            "acc-pin",
            Some("https://chatgpt.com/v1/responses"),
        ))
        .await;
    assert_eq!(
        inf.outcome,
        QuotaPollOutcome::Unavailable {
            reason: QuotaUnavailableReason::InferencePathForbidden,
            terminal: false,
            coalesced: false,
        }
    );
    assert_eq!(transport.sent_count(), 0);

    // 3. Cross-origin redirect on canonical host -> blocked, never followed (sent_count == 1).
    let redir = exec
        .poll_account(target("anthropic", "acc-redir", None))
        .await;
    assert_eq!(
        redir.outcome,
        QuotaPollOutcome::Unavailable {
            reason: QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::RedirectBlocked
            },
            terminal: false,
            coalesced: false,
        }
    );
    assert_eq!(transport.sent_count(), 1);
}

#[tokio::test]
async fn unknown_vendor_returns_typed_unavailable_never_zero_percent() {
    let transport = Arc::new(RecordingTransport::new(|_| {
        panic!("unknown vendor must never issue transport requests")
    }));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let exec = QuotaPollingExecutor::new(
        Arc::clone(&transport),
        clock,
        QuotaExecutorConfig::default(),
    );
    let rep = exec
        .poll_account(target("mystery-vendor-xyz", "acc-1", None))
        .await;
    assert_eq!(
        rep.outcome,
        QuotaPollOutcome::Unavailable {
            reason: QuotaUnavailableReason::UnsupportedVendor {
                vendor: "mystery-vendor-xyz".to_owned()
            },
            terminal: false,
            coalesced: false,
        }
    );
    assert_eq!(transport.sent_count(), 0);
}

#[test]
fn header_learning_and_reset_detection_match_ts_contracts() {
    let now = 1_700_000_000_000u64;
    let codex_headers = BTreeMap::from([
        ("x-codex-primary-used-percent".to_owned(), "68.5".to_owned()),
        (
            "x-codex-primary-window-minutes".to_owned(),
            "300".to_owned(),
        ),
        (
            "x-codex-primary-reset-at".to_owned(),
            "1700018000".to_owned(),
        ),
        ("x-codex-secondary-used-percent".to_owned(), "31".to_owned()),
        (
            "x-codex-secondary-reset-at".to_owned(),
            "1700600000".to_owned(),
        ),
    ]);
    let parsed = parse_codex_quota_headers(&codex_headers, now, Some("gpt-5")).unwrap();
    assert_eq!(parsed.five_hour_percent, Some(68.5));
    assert_eq!(parsed.short_window_seconds, Some(18_000));
    assert_eq!(parsed.weekly_percent, Some(31.0));
    // Retired spark model is ignored.
    assert!(
        parse_codex_quota_headers(&codex_headers, now, Some("openai/gpt-5.3-codex-spark"))
            .is_none()
    );

    let anth_headers = BTreeMap::from([
        (
            "anthropic-ratelimit-unified-5h-utilization".to_owned(),
            "0.725".to_owned(),
        ),
        (
            "anthropic-ratelimit-unified-5h-reset".to_owned(),
            "1700018000".to_owned(),
        ),
        (
            "anthropic-ratelimit-unified-7d_oi-status".to_owned(),
            "rejected".to_owned(),
        ),
    ]);
    let anth = parse_anthropic_ratelimit_headers(&anth_headers, now, Some(429)).unwrap();
    assert_eq!(anth.five_hour_percent, Some(72.5));
    assert_eq!(anth.custom_windows.len(), 1);
    assert_eq!(anth.custom_windows[0].label, "Fable");
    assert_eq!(anth.custom_windows[0].percent, 100.0);
    assert_eq!(anth.custom_windows[0].rejected, Some(true));

    // Scheduled rollover with corroboration fires; carried-forward identical snapshot stays silent.
    let prev = QuotaWindowObservation {
        window: "5h".to_owned(),
        percent: Some(90.0),
        reset_at: Some(1_700_010_000_000),
        window_seconds: Some(18_000),
        observed_at: Some(1_700_000_000_000),
    };
    let carried = prev.clone();
    assert!(
        detect_quota_reset(
            "codex",
            "abcd1234",
            Some(&prev),
            &carried,
            1_700_020_000_000
        )
        .is_none()
    );
    let rolled = QuotaWindowObservation {
        window: "5h".to_owned(),
        percent: Some(5.0),
        reset_at: Some(1_700_028_000_000),
        window_seconds: Some(18_000),
        observed_at: Some(1_700_020_000_000),
    };
    let ev =
        detect_quota_reset("codex", "abcd1234", Some(&prev), &rolled, 1_700_020_000_000).unwrap();
    assert_eq!(ev.kind, QuotaResetKind::Scheduled);

    // Rolling window creep (deadline shift <= 2x elapsed) is suppressed; genuine surprise reset fires.
    let creep = QuotaWindowObservation {
        window: "5h".to_owned(),
        percent: Some(60.0),
        reset_at: Some(1_700_013_600_000), // shifted +3.6Ms over 3.6Ms elapsed
        window_seconds: Some(18_000),
        observed_at: Some(1_700_003_600_000),
    };
    assert!(
        detect_quota_reset(
            "anthropic",
            "abcd1234",
            Some(&prev),
            &creep,
            1_700_003_600_000
        )
        .is_none()
    );
    let surprise = QuotaWindowObservation {
        window: "5h".to_owned(),
        percent: Some(10.0),
        reset_at: Some(1_700_010_000_000), // deadline stood still while usage plunged
        window_seconds: Some(18_000),
        observed_at: Some(1_700_001_000_000),
    };
    let sev = detect_quota_reset(
        "anthropic",
        "abcd1234",
        Some(&prev),
        &surprise,
        1_700_001_000_000,
    )
    .unwrap();
    assert_eq!(sev.kind, QuotaResetKind::Surprise);
}

#[tokio::test]
async fn auto_pause_unpause_and_account_events_sse_compatibility() {
    let transport = Arc::new(RecordingTransport::new(|_| {
        Ok(QuotaHttpResponse {
            status: 403,
            headers: BTreeMap::new(),
            body: json!({
                "error": {
                    "type": "permission_error",
                    "code": "subscription_expired",
                    "message": "Your Claude subscription has expired."
                }
            })
            .to_string()
            .into_bytes(),
        })
    }));
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let exec = QuotaPollingExecutor::new(
        Arc::clone(&transport),
        clock,
        QuotaExecutorConfig {
            auto_pause_policy: AccountAutoPausePolicy {
                threshold: 2,
                conclusive_only: false,
            },
            ..Default::default()
        },
    );

    // 1st permanent refusal: streak=1 (< threshold 2), not yet paused.
    let r1 = exec.poll_account(target("anthropic", "acc-p", None)).await;
    assert_eq!(r1.pause_transition, AccountPauseTransition::NoChange);
    // 2nd permanent refusal: hits threshold=2 -> auto-paused & emits `/api/accounts/events` frame!
    let r2 = exec.poll_account(target("anthropic", "acc-p", None)).await;
    assert!(matches!(
        r2.pause_transition,
        AccountPauseTransition::Paused(ref d) if d.reason == AccountPauseReason::SubscriptionExpired
    ));
    assert_eq!(r2.emitted_events.len(), 1);
    let sse = r2.emitted_events[0].to_sse_frame();
    assert!(sse.starts_with("event: account-selection\ndata: "));
    assert!(sse.contains("\"provider\":\"anthropic\""));
    assert!(sse.contains("\"kind\":\"oauth\""));
    assert!(sse.contains("\"revision\":1"));

    // While paused, subsequent polls make 0 transport requests.
    let before = transport.sent_count();
    let r3 = exec.poll_account(target("anthropic", "acc-p", None)).await;
    assert_eq!(
        r3.outcome,
        QuotaPollOutcome::Unavailable {
            reason: QuotaUnavailableReason::AccountPaused,
            terminal: false,
            coalesced: false,
        }
    );
    assert_eq!(transport.sent_count(), before);

    // Manual unpause emits an event and increments revision cleanly.
    let unpause_ev = exec
        .unpause_account("anthropic", "acc-p", AccountEventKind::Oauth, "inc-2")
        .expect("must emit unpause event");
    assert_eq!(unpause_ev.revision, 2);
    assert!(matches!(
        unpause_ev.change,
        Some(AccountStateChange::Unpaused { .. })
    ));
    assert_eq!(
        exec.event_bus().ready_sse_frame(),
        "event: ready\ndata: {\"revision\":2}\n\n"
    );

    // Conclusive Cloud Code Assist TOS ban classifier check + appeal URL extraction.
    let cca_ban = json!({
        "error": {
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "TOS_VIOLATION",
                "domain": "cloudcode-pa.googleapis.com",
                "metadata": {
                    "appeal_url": "https://support.google.com/code/contact/appeal",
                    "appeal_url_link_text": "Submit appeal"
                }
            }]
        }
    });
    assert!(is_conclusive_account_ban(403, &cca_ban));
    let refusal = classify_permanent_account_refusal(403, &cca_ban, true).unwrap();
    assert_eq!(refusal.reason, AccountPauseReason::AccountPermissionDenied);
    assert_eq!(
        refusal.evidence.appeal_url.as_deref(),
        Some("https://support.google.com/code/contact/appeal")
    );
}
