use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ocx_host::SecretString;
use ocx_host::hosted_media_and_ws::budget_guard::VideoFormat;
use ocx_host::hosted_media_and_ws::video_gen::openai_video_size;
use ocx_host::hosted_media_and_ws::{
    BoxFuture, HostedMediaBlockerTracker, ImageGenClient, ImageGenRequest, ImageProviderRoute,
    InMemorySpendGuard, MediaByteStream, MediaError, MediaHttpRequest, MediaHttpResponseMeta,
    MediaStreamError, MediaTransport, MediaTransportError, VideoGenClient, VideoGenRequest,
    VideoPollConfig, VideoProviderRoute,
};
use tokio_util::sync::CancellationToken;

const VALID_MP4_BYTES: &[u8] = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00";
const VALID_WEBM_BYTES: &[u8] = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81";

struct ScriptedStream {
    chunks: VecDeque<Result<Bytes, MediaStreamError>>,
    aborted: Arc<AtomicBool>,
}

impl ScriptedStream {
    fn from_bytes(bytes: Vec<u8>) -> (Box<dyn MediaByteStream>, Arc<AtomicBool>) {
        let aborted = Arc::new(AtomicBool::new(false));
        let stream = Box::new(Self {
            chunks: VecDeque::from(vec![Ok(Bytes::from(bytes))]),
            aborted: Arc::clone(&aborted),
        });
        (stream, aborted)
    }
}

impl MediaByteStream for ScriptedStream {
    fn next_chunk<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, MediaStreamError>> {
        let next = self.chunks.pop_front();
        Box::pin(async move {
            match next {
                Some(Ok(chunk)) => Ok(Some(chunk)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            }
        })
    }

    fn abort(&mut self) {
        self.aborted.store(true, Ordering::Release);
    }
}

type ScriptedResponse =
    Result<(MediaHttpResponseMeta, Box<dyn MediaByteStream>), MediaTransportError>;

struct ScriptedTransport {
    requests: Mutex<Vec<MediaHttpRequest>>,
    responses: Mutex<VecDeque<ScriptedResponse>>,
    delay: Duration,
}

impl ScriptedTransport {
    fn new(responses: Vec<ScriptedResponse>) -> Self {
        Self::with_delay(responses, Duration::ZERO)
    }

    fn with_delay(responses: Vec<ScriptedResponse>, delay: Duration) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from(responses)),
            delay,
        }
    }

    fn recorded(&self) -> Vec<MediaHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl MediaTransport for ScriptedTransport {
    fn send<'a>(
        &'a self,
        request: MediaHttpRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ScriptedResponse> {
        self.requests.lock().unwrap().push(request);
        let resp = self.responses.lock().unwrap().pop_front();
        let delay = self.delay;
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(MediaTransportError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            if cancel.is_cancelled() {
                return Err(MediaTransportError::Cancelled);
            }
            resp.unwrap_or_else(|| {
                Err(MediaTransportError::Protocol(
                    "no scripted response".to_owned(),
                ))
            })
        })
    }
}

fn json_ok(body: &str) -> ScriptedResponse {
    let bytes = body.as_bytes().to_vec();
    let len = bytes.len() as u64;
    let (stream, _) = ScriptedStream::from_bytes(bytes);
    Ok((
        MediaHttpResponseMeta {
            status: 200,
            content_type: Some("application/json".to_owned()),
            content_length: Some(len),
            headers: BTreeMap::new(),
        },
        stream,
    ))
}

#[tokio::test]
async fn zero_retry_on_uncertain_paid_generation_for_image_and_video() {
    let transport = Arc::new(ScriptedTransport::new(vec![
        Err(MediaTransportError::UncertainAfterSend(
            "timeout after write".to_owned(),
        )),
        Err(MediaTransportError::PreSendConnect("dns failed".to_owned())),
        Err(MediaTransportError::UncertainAfterSend(
            "reset after video submit".to_owned(),
        )),
    ]));
    let spend = Arc::new(InMemorySpendGuard::new(1_000));
    let blocker = Arc::new(HostedMediaBlockerTracker::new(true));

    let img_client = ImageGenClient::new(transport.clone(), spend.clone(), blocker.clone());
    let mut img_req = ImageGenRequest::new("img-uncertain", "expensive render");
    img_req.estimated_microdollars = 400;
    let route = ImageProviderRoute::OpenAiApi {
        base_url: "https://api.openai.com/v1".to_owned(),
        api_key: SecretString::new("sk-test"),
    };

    let err = img_client
        .generate(&route, &img_req, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, MediaError::UncertainPaidGeneration { .. }));
    assert!(!err.retry_allowed());
    assert_eq!(transport.recorded().len(), 1);
    assert_eq!(spend.snapshot().uncertain_microdollars, 400);
    assert_eq!(spend.snapshot().reserved_microdollars, 0);

    let pre_err = img_client
        .generate(&route, &img_req, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(pre_err, MediaError::PreSendTransport(_)));
    assert_eq!(transport.recorded().len(), 2);
    assert_eq!(spend.snapshot().uncertain_microdollars, 400);

    let vid_client = VideoGenClient::new(transport.clone(), spend.clone(), blocker);
    let mut vid_req = VideoGenRequest::new("vid-uncertain", "drone shot");
    vid_req.estimated_microdollars = 500;
    let vid_err = vid_client
        .generate_and_poll(
            &VideoProviderRoute::Xai {
                base_url: "https://api.x.ai/v1".to_owned(),
                bearer: SecretString::new("xai-tok"),
            },
            &vid_req,
            &VideoPollConfig::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        vid_err,
        MediaError::UncertainPaidGeneration { .. }
    ));
    assert!(!vid_err.retry_allowed());
    assert_eq!(transport.recorded().len(), 3);
    assert_eq!(spend.snapshot().uncertain_microdollars, 900);
}

#[tokio::test]
async fn video_polling_success_and_clean_cancellation_leaves_zero_orphaned_polls() {
    assert_eq!(
        openai_video_size(Some("720p"), Some("16:9"))
            .unwrap()
            .as_deref(),
        Some("1280x720")
    );

    let (mp4_stream, _) = ScriptedStream::from_bytes(VALID_MP4_BYTES.to_vec());
    let transport = Arc::new(ScriptedTransport::new(vec![
        json_ok(r#"{"request_id":"vid-job-1"}"#),
        json_ok(r#"{"status":"processing","progress":40}"#),
        json_ok(r#"{"status":"done","video":{"url":"https://cdn.x.ai/out.mp4"}}"#),
        Ok((
            MediaHttpResponseMeta {
                status: 200,
                content_type: Some("video/mp4".to_owned()),
                content_length: Some(VALID_MP4_BYTES.len() as u64),
                headers: BTreeMap::new(),
            },
            mp4_stream,
        )),
    ]));
    let spend = Arc::new(InMemorySpendGuard::new(5_000));
    let blocker = Arc::new(HostedMediaBlockerTracker::new(true));
    let client = VideoGenClient::new(transport.clone(), spend.clone(), blocker.clone());
    let poll_cfg = VideoPollConfig {
        initial_interval: Duration::from_millis(5),
        max_interval: Duration::from_millis(10),
        total_timeout: Duration::from_secs(5),
        ..VideoPollConfig::default()
    };
    let mut req = VideoGenRequest::new("v-ok", "ocean waves");
    req.estimated_microdollars = 250;
    let res = client
        .generate_and_poll(
            &VideoProviderRoute::Xai {
                base_url: "https://api.x.ai/v1".to_owned(),
                bearer: SecretString::new("xai-secret-token"),
            },
            &req,
            &poll_cfg,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.polls_executed, 2);
    assert_eq!(res.artifact.format, VideoFormat::Mp4);
    assert!(transport.recorded()[3].bearer.is_none());
    assert_eq!(blocker.active_jobs(), 0);

    let slow_transport = Arc::new(ScriptedTransport::with_delay(
        vec![
            json_ok(r#"{"id":"openai-vid-99"}"#),
            json_ok(r#"{"status":"in_progress","progress":10}"#),
            json_ok(r#"{"status":"in_progress","progress":20}"#),
            json_ok(r#"{"status":"completed"}"#),
        ],
        Duration::from_millis(5),
    ));
    let cancel_client = VideoGenClient::new(slow_transport.clone(), spend.clone(), blocker.clone());
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let long_poll_cfg = VideoPollConfig {
        initial_interval: Duration::from_secs(30),
        max_interval: Duration::from_secs(60),
        total_timeout: Duration::from_secs(120),
        ..VideoPollConfig::default()
    };
    let cancel_route = VideoProviderRoute::OpenAiCompatible {
        base_url: "https://api.openai.com/v1".to_owned(),
        bearer: SecretString::new("sk-openai"),
        allowlist: None,
    };
    let cancel_req = VideoGenRequest::new("v-cancel", "time lapse");
    let (res_cancel, _) = tokio::join!(
        cancel_client.generate_and_poll(&cancel_route, &cancel_req, &long_poll_cfg, cancel),
        async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            cancel_trigger.cancel();
        }
    );
    assert!(matches!(res_cancel, Err(MediaError::Cancelled)));
    assert!(slow_transport.recorded().len() <= 2);
    assert_eq!(blocker.active_jobs(), 0);

    // Reject path-traversal job id returned by malicious upstream before polling with bearer.
    let bad_id_transport = Arc::new(ScriptedTransport::new(vec![json_ok(
        r#"{"id":"../admin/secret"}"#,
    )]));
    let bad_id_client =
        VideoGenClient::new(bad_id_transport.clone(), spend.clone(), blocker.clone());
    let bad_id_err = bad_id_client
        .generate_and_poll(
            &VideoProviderRoute::OpenAiCompatible {
                base_url: "https://api.openai.com/v1".to_owned(),
                bearer: SecretString::new("sk-openai"),
                allowlist: None,
            },
            &VideoGenRequest::new("v-bad-id", "test"),
            &poll_cfg,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(bad_id_err, MediaError::InvalidRequest(_)));
    assert_eq!(bad_id_transport.recorded().len(), 1);

    let (webm_stream, _) = ScriptedStream::from_bytes(VALID_WEBM_BYTES.to_vec());
    let veo_transport = Arc::new(ScriptedTransport::new(vec![
        json_ok(r#"{"name":"models/veo-2.0-generate-001/operations/op-1"}"#),
        json_ok(
            r#"{"done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://generativelanguage.googleapis.com/v1beta/files/f1:download"}}]}}}"#,
        ),
        Ok((
            MediaHttpResponseMeta {
                status: 200,
                content_type: Some("video/webm".to_owned()),
                content_length: Some(VALID_WEBM_BYTES.len() as u64),
                headers: BTreeMap::new(),
            },
            webm_stream,
        )),
    ]));
    let veo_client = VideoGenClient::new(veo_transport, spend, blocker);
    let veo_res = veo_client
        .generate_and_poll(
            &VideoProviderRoute::GoogleVeo {
                base_url: "https://generativelanguage.googleapis.com".to_owned(),
                api_key: SecretString::new("goog-key"),
            },
            &VideoGenRequest::new("v-veo", "sunset"),
            &poll_cfg,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(veo_res.artifact.format, VideoFormat::Webm);
}
