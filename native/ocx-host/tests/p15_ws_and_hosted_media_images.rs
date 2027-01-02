use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ocx_host::SecretString;
use ocx_host::hosted_media_and_ws::budget_guard::ImageFormat;
use ocx_host::hosted_media_and_ws::{
    BoxFuture, CompatibleHostAllowlist, HOSTED_MEDIA_ACTIVE_BLOCKER_ID, HostedMediaBlockerTracker,
    ImageGenClient, ImageGenRequest, ImageProviderRoute, InMemorySpendGuard, MediaByteStream,
    MediaError, MediaHttpRequest, MediaHttpResponseMeta, MediaStreamError, MediaTransport,
    MediaTransportError, MediaVendor,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

const VALID_PNG_B64: &str = "iVBORw0KGgoAAAANSUhE";

struct ScriptedStream {
    chunks: VecDeque<Result<Bytes, MediaStreamError>>,
    read_count: Arc<AtomicUsize>,
    aborted: Arc<AtomicBool>,
}

impl ScriptedStream {
    fn from_chunks(
        chunks: Vec<Result<Bytes, MediaStreamError>>,
    ) -> (Box<dyn MediaByteStream>, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let read_count = Arc::new(AtomicUsize::new(0));
        let aborted = Arc::new(AtomicBool::new(false));
        let stream = Box::new(Self {
            chunks: VecDeque::from(chunks),
            read_count: Arc::clone(&read_count),
            aborted: Arc::clone(&aborted),
        });
        (stream, read_count, aborted)
    }
}

impl MediaByteStream for ScriptedStream {
    fn next_chunk<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, MediaStreamError>> {
        let next = self.chunks.pop_front();
        let reads = Arc::clone(&self.read_count);
        Box::pin(async move {
            match next {
                Some(Ok(chunk)) => {
                    reads.fetch_add(1, Ordering::AcqRel);
                    Ok(Some(chunk))
                }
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
}

impl ScriptedTransport {
    fn new(responses: Vec<ScriptedResponse>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from(responses)),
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
        Box::pin(async move {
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
    let (stream, _, _) = ScriptedStream::from_chunks(vec![Ok(Bytes::from(bytes))]);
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
async fn vendor_image_codecs_openai_xai_gemini_imagen_and_anthropic_compat() {
    let openai_body =
        format!(r#"{{"data":[{{"b64_json":"{VALID_PNG_B64}","revised_prompt":"a cat"}}]}}"#);
    let xai_body = format!(r#"{{"data":[{{"b64_json":"{VALID_PNG_B64}"}}]}}"#);
    let gemini_body = format!(
        r#"{{"response":{{"candidates":[{{"content":{{"parts":[{{"inlineData":{{"mimeType":"image/png","data":"{VALID_PNG_B64}"}}}}]}}}}]}}}}"#
    );
    let gemini_blocked = r#"{"response":{"candidates":[{"finishReason":"SAFETY"}]}}"#;
    let imagen_body = format!(r#"{{"predictions":[{{"bytesBase64Encoded":"{VALID_PNG_B64}"}}]}}"#);
    let compat_body = format!(r#"{{"data":[{{"b64_json":"{VALID_PNG_B64}"}}]}}"#);

    let transport = Arc::new(ScriptedTransport::new(vec![
        json_ok(&openai_body),
        json_ok(&xai_body),
        json_ok(&gemini_body),
        json_ok(gemini_blocked),
        json_ok(&imagen_body),
        json_ok(&compat_body),
    ]));
    let spend = Arc::new(InMemorySpendGuard::new(10_000));
    let blocker = Arc::new(HostedMediaBlockerTracker::new(true));
    let client = ImageGenClient::new(transport.clone(), spend.clone(), blocker);

    let mut req = ImageGenRequest::new("r1", "a watercolor cat");
    req.estimated_microdollars = 100;
    let res = client
        .generate(
            &ImageProviderRoute::OpenAiApi {
                base_url: "https://api.openai.com/v1".to_owned(),
                api_key: SecretString::new("sk-openai-test"),
            },
            &req,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.vendor, MediaVendor::OpenAi);
    assert_eq!(res.images[0].format, Some(ImageFormat::Png));
    assert_eq!(res.images[0].revised_prompt.as_deref(), Some("a cat"));

    let mut xai_req = ImageGenRequest::new("r2", "neon skyline");
    xai_req.size = Some("1920x1080".to_owned());
    xai_req.quality = Some("hd".to_owned());
    xai_req.estimated_microdollars = 100;
    let res_xai = client
        .generate(
            &ImageProviderRoute::Xai {
                base_url: "https://api.x.ai/v1".to_owned(),
                bearer: SecretString::new("xai-key"),
            },
            &xai_req,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res_xai.images.len(), 1);
    let sent_xai: Value =
        serde_json::from_slice(transport.recorded()[1].body.as_ref().unwrap()).unwrap();
    assert_eq!(sent_xai["aspect_ratio"], "16:9");
    assert_eq!(sent_xai["resolution"], "2k");
    assert_eq!(sent_xai["quality"], "medium");

    let cca_route = ImageProviderRoute::GoogleGeminiCca {
        base_url: "https://daily-cloudcode-pa.googleapis.com".to_owned(),
        bearer: SecretString::new("cca-tok"),
        project_id: "proj-1".to_owned(),
    };
    let mut cca_req = ImageGenRequest::new("r3", "mountain lake");
    cca_req.estimated_microdollars = 100;
    let res_cca = client
        .generate(&cca_route, &cca_req, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res_cca.images[0].format, Some(ImageFormat::Png));

    let blocked = client
        .generate(&cca_route, &cca_req, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(blocked, MediaError::SafetyBlocked { .. }));
    assert_eq!(blocked.status_code(), 400);
    assert!(!blocked.retry_allowed());

    let res_imagen = client
        .generate(
            &ImageProviderRoute::GoogleImagen {
                base_url: "https://generativelanguage.googleapis.com".to_owned(),
                api_key: SecretString::new("goog-key"),
            },
            &ImageGenRequest::new("r5", "studio portrait"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res_imagen.images.len(), 1);

    let allowlist = CompatibleHostAllowlist::new(["media.compat.example"]).unwrap();
    let anthropic_err = client
        .generate(
            &ImageProviderRoute::AnthropicOrCompatible {
                base_url: "https://api.anthropic.com".to_owned(),
                api_key: SecretString::new("ant-key"),
                allowlist: allowlist.clone(),
            },
            &ImageGenRequest::new("r6", "test"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        anthropic_err,
        MediaError::UnsupportedVendorCapability { .. }
    ));

    let compat_res = client
        .generate(
            &ImageProviderRoute::AnthropicOrCompatible {
                base_url: "https://media.compat.example/v1".to_owned(),
                api_key: SecretString::new("compat-key"),
                allowlist,
            },
            &ImageGenRequest::new("r7", "test"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(compat_res.images.len(), 1);
    assert_eq!(spend.snapshot().committed_microdollars, 300);
    assert_eq!(spend.snapshot().reserved_microdollars, 0);
}

#[tokio::test]
async fn streaming_artifact_byte_cap_enforced_before_full_allocation() {
    let (stream_declared, reads_declared, aborted_declared) =
        ScriptedStream::from_chunks(vec![Ok(Bytes::from_static(b"should-never-read"))]);
    let (stream_chunked, reads_chunked, aborted_chunked) = ScriptedStream::from_chunks(vec![
        Ok(Bytes::from(vec![b'a'; 64])),
        Ok(Bytes::from(vec![b'b'; 64])),
        Ok(Bytes::from(vec![b'c'; 64])),
    ]);

    let transport = Arc::new(ScriptedTransport::new(vec![
        Ok((
            MediaHttpResponseMeta {
                status: 200,
                content_type: Some("application/json".to_owned()),
                content_length: Some(500),
                headers: BTreeMap::new(),
            },
            stream_declared,
        )),
        Ok((
            MediaHttpResponseMeta {
                status: 200,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                headers: BTreeMap::new(),
            },
            stream_chunked,
        )),
    ]));
    let spend = Arc::new(InMemorySpendGuard::new(1_000));
    let blocker = Arc::new(HostedMediaBlockerTracker::new(true));
    let client = ImageGenClient::new(transport, spend, blocker);
    let route = ImageProviderRoute::OpenAiApi {
        base_url: "https://api.openai.com/v1".to_owned(),
        api_key: SecretString::new("sk-test"),
    };

    let mut req = ImageGenRequest::new("cap-1", "test");
    req.max_artifact_bytes = 100;

    let err1 = client
        .generate(&route, &req, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        err1,
        MediaError::ArtifactTooLarge {
            limit: 100,
            observed: 500
        }
    ));
    assert_eq!(reads_declared.load(Ordering::Acquire), 0);
    assert!(aborted_declared.load(Ordering::Acquire));

    let err2 = client
        .generate(&route, &req, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        err2,
        MediaError::ArtifactTooLarge {
            limit: 100,
            observed: 128
        }
    ));
    assert_eq!(reads_chunked.load(Ordering::Acquire), 2);
    assert!(aborted_chunked.load(Ordering::Acquire));
}

#[tokio::test]
async fn canonical_host_pinning_redirect_blocking_and_engine_blocker_metadata() {
    let (redir_stream, _, redir_aborted) = ScriptedStream::from_chunks(vec![]);
    let transport = Arc::new(ScriptedTransport::new(vec![Ok((
        MediaHttpResponseMeta {
            status: 302,
            content_type: None,
            content_length: Some(0),
            headers: BTreeMap::from([(
                "location".to_owned(),
                "https://evil.example/steal".to_owned(),
            )]),
        },
        redir_stream,
    ))]));
    let spend = Arc::new(InMemorySpendGuard::new(5_000));
    let default_blocker = Arc::new(HostedMediaBlockerTracker::default());
    let client = ImageGenClient::new(transport.clone(), spend, default_blocker.clone());

    assert!(default_blocker.is_blocked());
    let blockers = default_blocker.engine_blockers();
    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0].kind, "provider");
    assert_eq!(blockers[0].id, HOSTED_MEDIA_ACTIVE_BLOCKER_ID);

    let cutover_tracker = HostedMediaBlockerTracker::new(true);
    assert!(!cutover_tracker.is_blocked());
    {
        let _guard = cutover_tracker.enter_job();
        assert!(cutover_tracker.is_blocked());
        assert_eq!(
            cutover_tracker.engine_blockers()[0].id,
            HOSTED_MEDIA_ACTIVE_BLOCKER_ID
        );
    }
    assert!(!cutover_tracker.is_blocked());

    for bad in [
        "http://api.x.ai/v1",
        "https://evil.example.com/v1",
        "https://user:pass@api.x.ai/v1",
        "https://api.x.ai:8443/v1",
        "https://api.x.ai./v1",
        "https://127.0.0.1/v1",
    ] {
        let err = client
            .generate(
                &ImageProviderRoute::Xai {
                    base_url: bad.to_owned(),
                    bearer: SecretString::new("xai-secret"),
                },
                &ImageGenRequest::new("pin-check", "test"),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                MediaError::UnpinnedHost { .. } | MediaError::InvalidRequest(_)
            ),
            "expected UnpinnedHost for {bad}, got {err:?}"
        );
    }
    assert_eq!(transport.recorded().len(), 0);

    let redir_err = client
        .generate(
            &ImageProviderRoute::Xai {
                base_url: "https://api.x.ai/v1".to_owned(),
                bearer: SecretString::new("xai-secret"),
            },
            &ImageGenRequest::new("redir-check", "test"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(redir_err, MediaError::RedirectBlocked { status: 302 });
    assert!(redir_aborted.load(Ordering::Acquire));
    assert_eq!(transport.recorded().len(), 1);
}
