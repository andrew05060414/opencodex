use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ocx_host::SecretString;
use ocx_host::hosted_media_and_ws::budget_guard::{
    CanonicalEndpoint, CompatibleHostAllowlist, HostedMediaBlockerTracker, InMemorySpendGuard,
    MediaByteStream, MediaError, MediaHttpRequest, MediaHttpResponseMeta, MediaStreamError,
    MediaTransport, MediaTransportError, MediaVendor, validate_public_https_download_url,
};
use ocx_host::hosted_media_and_ws::{
    BoxFuture, CODEX_RESPONSES_HTTP_URL, MAX_CLIENT_SSE_FRAME_BYTES, VideoGenClient,
    VideoGenRequest, VideoPollConfig, VideoProviderRoute, WsAccountPoolConfig,
    WsAccountSessionPool, WsBindingRequest, WsDestination, WsDialError, WsDialRequest,
    WsFallbackError, WsInboundFrame, WsRecvError, WsSendError, WsSessionDialer, WsSessionHandle,
    execute_ws_with_strict_fallback,
};
use tokio_util::sync::CancellationToken;

struct RegressionHandle {
    id: u64,
    open: AtomicBool,
    close_calls: AtomicUsize,
    inbound: Mutex<VecDeque<Result<Option<WsInboundFrame>, WsRecvError>>>,
}

impl RegressionHandle {
    fn new(id: u64, inbound: Vec<Result<Option<WsInboundFrame>, WsRecvError>>) -> Self {
        Self {
            id,
            open: AtomicBool::new(true),
            close_calls: AtomicUsize::new(0),
            inbound: Mutex::new(VecDeque::from(inbound)),
        }
    }
}

impl WsSessionHandle for RegressionHandle {
    fn session_id(&self) -> u64 {
        self.id
    }
    fn advertised_message_limit(&self) -> Option<usize> {
        None
    }
    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
    fn close_immediately(&self) {
        self.open.store(false, Ordering::Release);
        self.close_calls.fetch_add(1, Ordering::AcqRel);
    }
    fn send_frame<'a>(&'a self, _frame: &'a str) -> BoxFuture<'a, Result<(), WsSendError>> {
        Box::pin(async { Ok(()) })
    }
    fn recv_frame<'a>(&'a self) -> BoxFuture<'a, Result<Option<WsInboundFrame>, WsRecvError>> {
        let next = self.inbound.lock().unwrap().pop_front().unwrap_or(Ok(None));
        Box::pin(async move { next })
    }
}

struct QueueDialer {
    items: Mutex<VecDeque<Result<Arc<RegressionHandle>, WsDialError>>>,
}

impl QueueDialer {
    fn new(items: Vec<Result<Arc<RegressionHandle>, WsDialError>>) -> Self {
        Self {
            items: Mutex::new(VecDeque::from(items)),
        }
    }
}

impl WsSessionDialer for QueueDialer {
    fn dial<'a>(
        &'a self,
        _request: &'a WsDialRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn WsSessionHandle>, WsDialError>> {
        let next = self.items.lock().unwrap().pop_front();
        Box::pin(async move {
            match next {
                Some(Ok(h)) => Ok(h as Arc<dyn WsSessionHandle>),
                Some(Err(e)) => Err(e),
                None => Err(WsDialError::SocketError("empty".to_owned())),
            }
        })
    }
}

fn binding_req(account: &str, epoch: u64, reuse: bool, proxy: Option<&str>) -> WsBindingRequest {
    let dest =
        WsDestination::parse_and_pin(CODEX_RESPONSES_HTTP_URL, proxy, false, false, false).unwrap();
    WsBindingRequest {
        destination: dest,
        account_id: account.to_owned(),
        auth_epoch: epoch,
        bearer: SecretString::new("tok-secret"),
        caller_scope: Some("caller-1".to_owned()),
        provider_name: Some("openai".to_owned()),
        thread_id: "thread-1".to_owned(),
        header_thread_id: Some("thread-1".to_owned()),
        turn_id: "turn-1".to_owned(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        headers: BTreeMap::new(),
        reuse_eligible: reuse,
    }
}

#[tokio::test]
async fn p0_1_dropped_waiter_never_deadlocks_release_clean_or_leaks_slot() {
    let h1 = Arc::new(RegressionHandle::new(1, vec![]));
    let pool = Arc::new(WsAccountSessionPool::new(
        Arc::new(QueueDialer::new(vec![Ok(Arc::clone(&h1))])),
        WsAccountPoolConfig {
            wait_timeout: Duration::from_secs(5),
            ..WsAccountPoolConfig::default()
        },
    ));
    let req = binding_req("acct-a", 1, true, None);
    let lease1 = pool.acquire(&req, CancellationToken::new()).await.unwrap();

    // Queue a waiter then drop its future immediately before lease1 releases.
    let pool2 = Arc::clone(&pool);
    let req2 = req.clone();
    let waiter_future = async move { pool2.acquire(&req2, CancellationToken::new()).await };
    let timed = tokio::time::timeout(Duration::from_millis(15), waiter_future).await;
    assert!(timed.is_err());
    assert_eq!(pool.snapshot(), (1, 0, 0));

    // Must complete promptly without self-deadlocking on PoolState mutex.
    lease1.release_clean(Some("resp-1".to_owned()));
    assert_eq!(pool.snapshot(), (0, 1, 0));
    assert!(h1.is_open());
}

#[tokio::test]
async fn p0_2_one_shot_sessions_are_invalidated_on_rotation_logout_and_shutdown() {
    let h1 = Arc::new(RegressionHandle::new(10, vec![]));
    let h2 = Arc::new(RegressionHandle::new(11, vec![]));
    let pool = WsAccountSessionPool::new(
        Arc::new(QueueDialer::new(vec![
            Ok(Arc::clone(&h1)),
            Ok(Arc::clone(&h2)),
        ])),
        WsAccountPoolConfig::default(),
    );

    let req1 = binding_req("acct-a", 1, false, None);
    let lease1 = pool.acquire(&req1, CancellationToken::new()).await.unwrap();
    assert_eq!(pool.snapshot(), (1, 0, 0));

    let epoch2 = pool.rotate_account_token("acct-a");
    assert_eq!(epoch2, 2);
    assert!(lease1.cancel_token().is_cancelled());
    assert!(!h1.is_open());
    lease1.dispose();
    assert_eq!(pool.snapshot(), (0, 0, 0));

    let req2 = binding_req("acct-a", 2, false, None);
    let lease2 = pool.acquire(&req2, CancellationToken::new()).await.unwrap();
    pool.shutdown();
    assert!(lease2.cancel_token().is_cancelled());
    assert!(!h2.is_open());
    lease2.dispose();
    assert_eq!(pool.snapshot(), (0, 0, 0));
}

#[test]
fn p0_3_and_p1_4_block_ssrf_obfuscated_hosts_and_path_traversal() {
    for ssrf_url in [
        "https://0177.0.0.1/admin",
        "https://0251.0376.0251.0376/latest/meta-data",
        "https://0x7f000001/admin",
        "https://0x7f.0.0.1/admin",
        "https://2130706433/admin",
        "https://127.1/admin",
        "https://127.0.0.1\\cdn.x.ai/video.mp4",
        "https://metadata/computeMetadata/v1/",
    ] {
        assert!(
            validate_public_https_download_url(ssrf_url).is_err(),
            "expected SSRF rejection for {ssrf_url}"
        );
    }

    assert!(CompatibleHostAllowlist::new(["0177.0.0.1"]).is_err());
    assert!(CompatibleHostAllowlist::new(["metadata"]).is_err());
    assert!(CompatibleHostAllowlist::new(["0x7f.0.0.1"]).is_err());

    for bad_base in [
        "https://api.openai.com/v1/../../admin",
        "https://api.x.ai/v1/..%2fadmin",
        "https://api.x.ai/v1\\admin",
        "https://api.openai.com/v1//images",
    ] {
        assert!(
            CanonicalEndpoint::parse_and_pin(MediaVendor::OpenAi, bad_base, None).is_err()
                && CanonicalEndpoint::parse_and_pin(MediaVendor::Xai, bad_base, None).is_err(),
            "expected path traversal rejection for {bad_base}"
        );
    }
}

#[tokio::test]
async fn p1_1_p1_2_p1_5_and_p2_5_ws_security_regressions() {
    // P1-5: proxy credentials are redacted in Debug of WsDestination & WsAccountBindingKey.
    let req_proxy = binding_req(
        "acct-a",
        1,
        true,
        Some("http://proxyuser:super-secret-proxy-pw@proxy.example.com:8080"),
    );
    let dest_dbg = format!("{:?}", req_proxy.destination);
    let key_dbg = format!("{:?}", req_proxy.build_binding_key().unwrap());
    assert!(!dest_dbg.contains("super-secret-proxy-pw"));
    assert!(!key_dbg.contains("super-secret-proxy-pw"));

    // P1-1: raw response.done fits limit, but normalized SSE frame exceeds limit -> rejected.
    let raw_done = r#"{"type":"response.done","response":{"id":"r1","status":"completed"}}"#;
    let max_inbound = raw_done.len() + 4;
    let h_sse = Arc::new(RegressionHandle::new(
        20,
        vec![Ok(Some(WsInboundFrame::Text(raw_done.to_owned())))],
    ));
    let pool = WsAccountSessionPool::new(
        Arc::new(QueueDialer::new(vec![
            Ok(h_sse),
            Err(WsDialError::SocketError("boom".to_owned())),
        ])),
        WsAccountPoolConfig::default(),
    );
    let req = binding_req("acct-a", 1, true, None);
    let err = execute_ws_with_strict_fallback(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        max_inbound,
        CancellationToken::new(),
        || Ok(()),
        |_| Box::pin(async { Ok(()) }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, WsFallbackError::InboundFrameTooLarge { .. }));

    // P1-2: pre-cancelled token never invokes HTTP fallback even on dial error.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let http_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&http_calls);
    let cancel_err = execute_ws_with_strict_fallback(
        &pool,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        cancelled,
        || Ok(()),
        move |_| {
            calls_ref.fetch_add(1, Ordering::AcqRel);
            Box::pin(async { Ok(()) })
        },
    )
    .await
    .unwrap_err();
    assert_eq!(cancel_err, WsFallbackError::Cancelled);
    assert_eq!(http_calls.load(Ordering::Acquire), 0);

    // P2-5: WS event type containing CR/LF is dropped rather than relayed into SSE framing.
    let h_crlf = Arc::new(RegressionHandle::new(
        21,
        vec![
            Ok(Some(WsInboundFrame::Text(
                r#"{"type":"response.delta\ndata: evil"}"#.to_owned(),
            ))),
            Ok(Some(WsInboundFrame::Text(raw_done.to_owned()))),
        ],
    ));
    let pool_crlf = WsAccountSessionPool::new(
        Arc::new(QueueDialer::new(vec![Ok(h_crlf)])),
        WsAccountPoolConfig::default(),
    );
    let outcome = execute_ws_with_strict_fallback(
        &pool_crlf,
        &req,
        r#"{"type":"response.create"}"#,
        MAX_CLIENT_SSE_FRAME_BYTES,
        CancellationToken::new(),
        || Ok(()),
        |_| Box::pin(async { Ok(()) }),
    )
    .await
    .unwrap();
    match outcome {
        ocx_host::hosted_media_and_ws::WsExchangeOutcome::ServedByWs { events, .. } => {
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event_type, "response.completed");
        }
        _ => panic!("expected ServedByWs"),
    }

    // P1-3: retry_allowed() allowlist permits only PreSendTransport.
    assert!(MediaError::PreSendTransport("dns".to_owned()).retry_allowed());
    assert!(
        !MediaError::UpstreamStatus {
            status: 502,
            detail: "bad gw".to_owned()
        }
        .retry_allowed()
    );
    assert!(!MediaError::PollTimeout.retry_allowed());
    assert!(!MediaError::PollExpired.retry_allowed());
    assert!(!MediaError::InvalidResponse("bad json".to_owned()).retry_allowed());
    assert!(!MediaError::InvalidArtifactFormat("bad magic".to_owned()).retry_allowed());
}

struct SimpleStream(Option<Bytes>);

impl MediaByteStream for SimpleStream {
    fn next_chunk<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, MediaStreamError>> {
        let item = self.0.take();
        Box::pin(async move { Ok(item) })
    }
    fn abort(&mut self) {}
}

type MediaStep = Result<(MediaHttpResponseMeta, Box<dyn MediaByteStream>), MediaTransportError>;

struct MediaQueueTransport(Mutex<VecDeque<MediaStep>>);

impl MediaTransport for MediaQueueTransport {
    fn send<'a>(
        &'a self,
        _request: MediaHttpRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, MediaStep> {
        let next = self.0.lock().unwrap().pop_front();
        Box::pin(async move {
            next.unwrap_or_else(|| Err(MediaTransportError::Protocol("empty".to_owned())))
        })
    }
}

fn ok_json_step(body: &str) -> MediaStep {
    let bytes = Bytes::from(body.as_bytes().to_vec());
    Ok((
        MediaHttpResponseMeta {
            status: 200,
            content_type: Some("application/json".to_owned()),
            content_length: Some(bytes.len() as u64),
            headers: BTreeMap::new(),
        },
        Box::new(SimpleStream(Some(bytes))),
    ))
}

#[tokio::test]
async fn r2_p0_1_and_p1_1_video_download_pre_connect_not_retryable_and_poll_errors_scrubbed() {
    let transport = Arc::new(MediaQueueTransport(Mutex::new(VecDeque::from(vec![
        ok_json_step(r#"{"request_id":"vid-paid-1"}"#),
        ok_json_step(r#"{"status":"done","video":{"url":"https://cdn.x.ai/v.mp4"}}"#),
        Err(MediaTransportError::PreSendConnect(
            "dns failed for cdn".to_owned(),
        )),
        ok_json_step(r#"{"request_id":"vid-poll-err"}"#),
        ok_json_step(
            r#"{"status":"failed","error":{"code":"internal_error","message":"Bearer sk-live-secret987654 https://u:pw@host/x"}}"#,
        ),
    ]))));
    let spend = Arc::new(InMemorySpendGuard::new(2_000));
    let blocker = Arc::new(HostedMediaBlockerTracker::new(true));
    let client = VideoGenClient::new(transport, spend.clone(), blocker);
    let route = VideoProviderRoute::Xai {
        base_url: "https://api.x.ai/v1".to_owned(),
        bearer: SecretString::new("xai-tok"),
    };
    let poll_cfg = VideoPollConfig {
        initial_interval: Duration::from_millis(1),
        max_interval: Duration::from_millis(5),
        total_timeout: Duration::from_secs(5),
        ..VideoPollConfig::default()
    };

    // R2 P0-1: PreSendConnect during download after paid submit must NEVER be retry_allowed().
    let mut req = VideoGenRequest::new("r2-p0", "cinematic");
    req.estimated_microdollars = 400;
    let dl_err = client
        .generate_and_poll(&route, &req, &poll_cfg, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(!dl_err.retry_allowed());
    assert!(matches!(dl_err, MediaError::UncertainPaidGeneration { .. }));
    assert_eq!(spend.snapshot().uncertain_microdollars, 400);

    // R2 P1-1: PollFailed scrubs secrets and userinfo in both struct fields and Debug.
    let poll_err = client
        .generate_and_poll(
            &route,
            &VideoGenRequest::new("r2-p1", "test"),
            &poll_cfg,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    let dbg = format!("{poll_err:?}");
    assert!(!dbg.contains("sk-live-secret987654"));
    assert!(!dbg.contains("u:pw@"));
    assert!(matches!(poll_err, MediaError::PollFailed { .. }));
}
