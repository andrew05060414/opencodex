use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ocx_host::SecretString;
use ocx_host::hosted_media_and_ws::ws_account_binding::BoxFuture;
use ocx_host::hosted_media_and_ws::{
    CODEX_RESPONSES_HTTP_URL, DEFAULT_CREATE_FRAME_LIMIT_BYTES, MAX_CLIENT_SSE_FRAME_BYTES,
    OPENAI_API_RESPONSES_HTTP_URL, PreSendFallbackReason, WsAccountPoolConfig,
    WsAccountSessionPool, WsBindingError, WsBindingRequest, WsDestination, WsDialError,
    WsDialRequest, WsExchangeOutcome, WsFailureStage, WsFallbackError, WsInboundFrame, WsRecvError,
    WsSendError, WsSessionDialer, WsSessionHandle, execute_ws_with_strict_fallback,
    frame_exceeds_send_limit,
};
use tokio_util::sync::CancellationToken;

struct FakeWsHandle {
    id: u64,
    open: AtomicBool,
    close_calls: AtomicUsize,
    advertised_limit: Option<usize>,
    send_behavior: Mutex<Result<(), WsSendError>>,
    inbound: Mutex<VecDeque<Result<Option<WsInboundFrame>, WsRecvError>>>,
}

impl FakeWsHandle {
    fn new(
        id: u64,
        advertised_limit: Option<usize>,
        send_behavior: Result<(), WsSendError>,
        inbound: Vec<Result<Option<WsInboundFrame>, WsRecvError>>,
    ) -> Self {
        Self {
            id,
            open: AtomicBool::new(true),
            close_calls: AtomicUsize::new(0),
            advertised_limit,
            send_behavior: Mutex::new(send_behavior),
            inbound: Mutex::new(VecDeque::from(inbound)),
        }
    }

    fn push_inbound(&self, item: Result<Option<WsInboundFrame>, WsRecvError>) {
        self.inbound.lock().unwrap().push_back(item);
    }

    fn close_count(&self) -> usize {
        self.close_calls.load(Ordering::Acquire)
    }
}

impl WsSessionHandle for FakeWsHandle {
    fn session_id(&self) -> u64 {
        self.id
    }

    fn advertised_message_limit(&self) -> Option<usize> {
        self.advertised_limit
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    fn close_immediately(&self) {
        self.open.store(false, Ordering::Release);
        self.close_calls.fetch_add(1, Ordering::AcqRel);
    }

    fn send_frame<'a>(&'a self, _frame: &'a str) -> BoxFuture<'a, Result<(), WsSendError>> {
        let res = self.send_behavior.lock().unwrap().clone();
        Box::pin(async move { res })
    }

    fn recv_frame<'a>(&'a self) -> BoxFuture<'a, Result<Option<WsInboundFrame>, WsRecvError>> {
        let next = self.inbound.lock().unwrap().pop_front().unwrap_or(Ok(None));
        Box::pin(async move { next })
    }
}

struct ScriptedDialer {
    next_id: AtomicU64,
    dial_count: AtomicUsize,
    responses: Mutex<VecDeque<Result<Arc<FakeWsHandle>, WsDialError>>>,
}

impl ScriptedDialer {
    fn new(responses: Vec<Result<Arc<FakeWsHandle>, WsDialError>>) -> Self {
        Self {
            next_id: AtomicU64::new(100),
            dial_count: AtomicUsize::new(0),
            responses: Mutex::new(VecDeque::from(responses)),
        }
    }

    fn dials(&self) -> usize {
        self.dial_count.load(Ordering::Acquire)
    }
}

impl WsSessionDialer for ScriptedDialer {
    fn dial<'a>(
        &'a self,
        _request: &'a WsDialRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn WsSessionHandle>, WsDialError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(WsDialError::Cancelled);
            }
            self.dial_count.fetch_add(1, Ordering::AcqRel);
            match self.responses.lock().unwrap().pop_front() {
                Some(Ok(handle)) => Ok(handle as Arc<dyn WsSessionHandle>),
                Some(Err(err)) => Err(err),
                None => {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    Ok(Arc::new(FakeWsHandle::new(id, None, Ok(()), Vec::new()))
                        as Arc<dyn WsSessionHandle>)
                }
            }
        })
    }
}

fn make_request(account_id: &str, auth_epoch: u64, token: &str) -> WsBindingRequest {
    let destination =
        WsDestination::parse_and_pin(CODEX_RESPONSES_HTTP_URL, None, false, false, false).unwrap();
    WsBindingRequest {
        destination,
        account_id: account_id.to_owned(),
        auth_epoch,
        bearer: SecretString::new(token),
        caller_scope: Some("caller-1".to_owned()),
        provider_name: Some("openai".to_owned()),
        thread_id: "thread-1".to_owned(),
        header_thread_id: Some("thread-1".to_owned()),
        turn_id: "turn-1".to_owned(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        headers: BTreeMap::new(),
        reuse_eligible: true,
    }
}

fn completed_frame(response_id: &str) -> Result<Option<WsInboundFrame>, WsRecvError> {
    Ok(Some(WsInboundFrame::Text(format!(
        r#"{{"type":"response.done","response":{{"id":"{response_id}","status":"completed"}}}}"#
    ))))
}

async fn run_ws(
    pool: &WsAccountSessionPool,
    req: &WsBindingRequest,
    frame: &str,
    max_inbound: usize,
    http_calls: &Arc<AtomicUsize>,
) -> Result<WsExchangeOutcome<&'static str>, WsFallbackError> {
    let calls = Arc::clone(http_calls);
    execute_ws_with_strict_fallback(
        pool,
        req,
        frame,
        max_inbound,
        CancellationToken::new(),
        || Ok(()),
        move |_| {
            calls.fetch_add(1, Ordering::AcqRel);
            Box::pin(async { Ok("sse-ok") })
        },
    )
    .await
}

#[tokio::test]
async fn account_isolation_never_reuses_another_accounts_socket() {
    let h_a = Arc::new(FakeWsHandle::new(
        1,
        None,
        Ok(()),
        vec![completed_frame("resp-a1")],
    ));
    let h_b = Arc::new(FakeWsHandle::new(
        2,
        None,
        Ok(()),
        vec![completed_frame("resp-b1")],
    ));
    let dialer = Arc::new(ScriptedDialer::new(vec![
        Ok(Arc::clone(&h_a)),
        Ok(Arc::clone(&h_b)),
    ]));
    let pool = WsAccountSessionPool::new(dialer.clone(), WsAccountPoolConfig::default());
    let req_a = make_request("acct-a", 1, "tok-a");
    let req_b = make_request("acct-b", 1, "tok-b");
    let calls = Arc::new(AtomicUsize::new(0));

    let out_a1 = run_ws(
        &pool,
        &req_a,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &calls,
    )
    .await
    .unwrap();
    assert!(matches!(
        out_a1,
        WsExchangeOutcome::ServedByWs {
            reused_socket: false,
            ..
        }
    ));

    let out_b1 = run_ws(
        &pool,
        &req_b,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &calls,
    )
    .await
    .unwrap();
    assert!(matches!(
        out_b1,
        WsExchangeOutcome::ServedByWs {
            reused_socket: false,
            ..
        }
    ));
    assert_eq!(dialer.dials(), 2);

    h_a.push_inbound(completed_frame("resp-a2"));
    let out_a2 = run_ws(
        &pool,
        &req_a,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &calls,
    )
    .await
    .unwrap();
    assert!(matches!(
        out_a2,
        WsExchangeOutcome::ServedByWs {
            reused_socket: true,
            ..
        }
    ));
    assert_eq!(dialer.dials(), 2);
}

#[tokio::test]
async fn token_rotation_and_logout_immediately_invalidate_and_close_sockets() {
    let h_a_idle = Arc::new(FakeWsHandle::new(10, None, Ok(()), vec![]));
    let h_a_busy = Arc::new(FakeWsHandle::new(11, None, Ok(()), vec![]));
    let h_b_idle = Arc::new(FakeWsHandle::new(12, None, Ok(()), vec![]));
    let dialer = Arc::new(ScriptedDialer::new(vec![
        Ok(Arc::clone(&h_a_idle)),
        Ok(Arc::clone(&h_b_idle)),
        Ok(Arc::clone(&h_a_busy)),
    ]));
    let pool = WsAccountSessionPool::new(dialer, WsAccountPoolConfig::default());

    let req_a1 = make_request("acct-a", 1, "tok-a1");
    let req_b1 = make_request("acct-b", 1, "tok-b1");

    let lease_a = pool
        .acquire(&req_a1, CancellationToken::new())
        .await
        .unwrap();
    lease_a.release_clean(Some("resp-1".to_owned()));
    let lease_b = pool
        .acquire(&req_b1, CancellationToken::new())
        .await
        .unwrap();
    lease_b.release_clean(Some("resp-b1".to_owned()));

    // Token rotation closes acct-a idle socket immediately, leaves acct-b untouched.
    let epoch_2 = pool.rotate_account_token("acct-a");
    assert_eq!(epoch_2, 2);
    assert!(!h_a_idle.is_open());
    assert_eq!(h_a_idle.close_count(), 1);
    assert!(h_b_idle.is_open());

    // Old epoch is rejected fail-closed.
    let stale_err = pool
        .acquire(&req_a1, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        stale_err,
        WsBindingError::StaleAuthEpoch {
            requested: 1,
            current: 2,
            ..
        }
    ));

    // Busy socket on epoch 2 is immediately cancelled & closed on logout.
    let req_a2 = make_request("acct-a", 2, "tok-a2");
    let busy_lease = pool
        .acquire(&req_a2, CancellationToken::new())
        .await
        .unwrap();
    pool.logout_account("acct-a");
    assert!(busy_lease.cancel_token().is_cancelled());
    assert!(!h_a_busy.is_open());
    assert_eq!(h_a_busy.close_count(), 1);
    busy_lease.dispose();

    // Logged-out account cannot acquire until fresh login.
    let logged_out = pool
        .acquire(&req_a2, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        logged_out,
        WsBindingError::AccountLoggedOut { .. }
    ));
    let fresh_epoch = pool.login_account("acct-a");
    assert!(fresh_epoch > 2);
    assert!(h_b_idle.is_open());
    pool.shutdown();
    assert_eq!(pool.snapshot(), (0, 0, 0));
    assert!(!h_b_idle.is_open());
}

#[tokio::test]
async fn pre_send_failures_fall_back_to_http_exactly_once() {
    // 1. Upgrade timeout -> HTTP fallback
    let dialer = Arc::new(ScriptedDialer::new(vec![
        Err(WsDialError::UpgradeTimeout),
        Err(WsDialError::UpgradeRefused { status: 429 }),
        Ok(Arc::new(FakeWsHandle::new(20, Some(16), Ok(()), vec![]))),
        Ok(Arc::new(FakeWsHandle::new(
            21,
            None,
            Err(WsSendError::ProvablyUnsent(
                "socket not connected".to_owned(),
            )),
            vec![],
        ))),
    ]));
    let pool = WsAccountSessionPool::new(dialer, WsAccountPoolConfig::default());
    let req = make_request("acct-a", 1, "tok-a");

    let cases = [
        (r#"{"a":1}"#, PreSendFallbackReason::UpgradeTimeout),
        (
            r#"{"a":1}"#,
            PreSendFallbackReason::UpgradeRefused { status: 429 },
        ),
        (
            r#"{"payload":"too-large-for-16"}"#,
            PreSendFallbackReason::FrameTooLarge,
        ),
        (r#"{"a":1}"#, PreSendFallbackReason::ProvablyUnsentWrite),
    ];

    for (frame, expected_reason) in cases {
        let http_calls = Arc::new(AtomicUsize::new(0));
        let outcome = run_ws(&pool, &req, frame, MAX_CLIENT_SSE_FRAME_BYTES, &http_calls)
            .await
            .unwrap();
        assert_eq!(http_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            outcome,
            WsExchangeOutcome::ServedByHttpFallback {
                reason: expected_reason,
                response: "sse-ok",
            }
        );
    }
}

#[tokio::test]
async fn post_send_uncertain_and_disconnects_never_fall_back_to_http() {
    let h_uncertain = Arc::new(FakeWsHandle::new(
        30,
        None,
        Err(WsSendError::UncertainWrite(
            "tcp reset mid-write".to_owned(),
        )),
        vec![],
    ));
    let h_disconnect_before_frame = Arc::new(FakeWsHandle::new(
        31,
        None,
        Ok(()),
        vec![Ok(Some(WsInboundFrame::Close {
            code: Some(1006),
            reason: "abnormal closure".to_owned(),
        }))],
    ));
    let h_disconnect_after_output = Arc::new(FakeWsHandle::new(
        32,
        None,
        Ok(()),
        vec![
            Ok(Some(WsInboundFrame::Text(
                r#"{"type":"response.output_text.delta","delta":"hi"}"#.to_owned(),
            ))),
            Err(WsRecvError::Timeout),
        ],
    ));
    let h_local_refusal = Arc::new(FakeWsHandle::new(33, None, Ok(()), vec![]));

    let dialer = Arc::new(ScriptedDialer::new(vec![
        Ok(h_uncertain),
        Ok(h_disconnect_before_frame),
        Ok(h_disconnect_after_output),
        Ok(h_local_refusal),
    ]));
    let pool = WsAccountSessionPool::new(dialer, WsAccountPoolConfig::default());
    let req = make_request("acct-a", 1, "tok-a");
    let http_calls = Arc::new(AtomicUsize::new(0));

    let err1 = run_ws(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &http_calls,
    )
    .await
    .unwrap_err();
    assert!(matches!(err1, WsFallbackError::PostSendUncertain { .. }));
    assert!(!err1.allows_http_fallback());
    assert!(err1.is_non_replayable());

    let err2 = run_ws(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &http_calls,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err2,
        WsFallbackError::PostSendDisconnect {
            stage: WsFailureStage::NoUpstreamFrame,
            close_code: Some(1006),
            ..
        }
    ));

    let err3 = run_ws(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &http_calls,
    )
    .await
    .unwrap_err();
    assert_eq!(err3.status_code(), 504);
    assert!(matches!(
        err3,
        WsFallbackError::PostSendTimeout {
            stage: WsFailureStage::AfterResponseStarted
        }
    ));

    let c4 = Arc::clone(&http_calls);
    let err4 = execute_ws_with_strict_fallback(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        CancellationToken::new(),
        || Err("turn admission denied".to_owned()),
        move |_| {
            c4.fetch_add(1, Ordering::AcqRel);
            Box::pin(async { Ok(()) })
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err4, WsFallbackError::LocalAdmissionRefused(_)));
    assert_eq!(http_calls.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn framing_caps_proxy_pinning_duplicate_id_and_zero_leak_teardown() {
    // Advertised 101 limit is inclusive; default fallback limit is exclusive.
    assert!(!frame_exceeds_send_limit("1234", Some(4)));
    assert!(frame_exceeds_send_limit("12345", Some(4)));
    assert!(!frame_exceeds_send_limit(
        &"a".repeat(DEFAULT_CREATE_FRAME_LIMIT_BYTES - 1),
        None
    ));
    assert!(frame_exceeds_send_limit(
        &"a".repeat(DEFAULT_CREATE_FRAME_LIMIT_BYTES),
        None
    ));

    // Destination & proxy pinning
    assert!(
        WsDestination::parse_and_pin(
            "https://evil.example.com/v1/responses",
            None,
            true,
            false,
            false
        )
        .is_err()
    );
    assert!(
        WsDestination::parse_and_pin(OPENAI_API_RESPONSES_HTTP_URL, None, false, false, false)
            .is_err()
    );
    assert!(
        WsDestination::parse_and_pin(OPENAI_API_RESPONSES_HTTP_URL, None, true, false, false)
            .is_ok()
    );
    assert!(matches!(
        WsDestination::parse_and_pin(
            CODEX_RESPONSES_HTTP_URL,
            Some("http://proxy.local:8080"),
            false,
            true,
            false
        ),
        Err(WsBindingError::ProxyPolicyRequiresHttpFallback(_))
    ));
    assert!(matches!(
        WsDestination::parse_and_pin(CODEX_RESPONSES_HTTP_URL, None, false, false, true),
        Err(WsBindingError::ProxyPolicyRequiresHttpFallback(_))
    ));

    // Inbound frame cap + duplicate completed response id rejection + zero-leak teardown
    let h_cap = Arc::new(FakeWsHandle::new(
        40,
        None,
        Ok(()),
        vec![Ok(Some(WsInboundFrame::Text("x".repeat(128))))],
    ));
    let h_dup = Arc::new(FakeWsHandle::new(
        41,
        None,
        Ok(()),
        vec![completed_frame("resp-dup")],
    ));
    let dialer = Arc::new(ScriptedDialer::new(vec![
        Ok(Arc::clone(&h_cap)),
        Ok(Arc::clone(&h_dup)),
    ]));
    let pool = WsAccountSessionPool::new(
        dialer,
        WsAccountPoolConfig {
            wait_timeout: Duration::from_millis(20),
            ..WsAccountPoolConfig::default()
        },
    );
    let req = make_request("acct-a", 1, "tok-a");

    let calls = Arc::new(AtomicUsize::new(0));
    let cap_err = run_ws(&pool, &req, r#"{"type":"response.create"}"#, 64, &calls)
        .await
        .unwrap_err();
    assert!(matches!(
        cap_err,
        WsFallbackError::InboundFrameTooLarge {
            bytes: 128,
            limit: 64
        }
    ));
    assert!(!h_cap.is_open());

    let _ = run_ws(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &calls,
    )
    .await
    .unwrap();
    h_dup.push_inbound(completed_frame("resp-dup"));
    let dup_err = run_ws(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        &calls,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        dup_err,
        WsFallbackError::DuplicateCompletedResponseId { .. }
    ));
    assert!(!h_dup.is_open());
    assert_eq!(pool.snapshot(), (0, 0, 0));
}
