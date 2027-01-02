//! Integration tests for P14-34 (`POST /v1/responses`) and P14-35 (`POST /v1/chat/completions`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ocx_host::endpoints::types::{
    BoxFuture, CallerContext, Clock, EndpointConfig, EndpointProvider, EndpointRequest,
    InMemoryUsageSink, ModelCatalogSnapshot, ProviderAdapterKind, ProviderAuthKind,
    StaticCatalogProvider, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
    UpstreamStreamItem, UpstreamTransport,
};
use ocx_host::endpoints::{DispatchOutcome, EndpointDispatcher};
use ocx_host::secret::SecretString;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct FakeClock(AtomicI64);
impl FakeClock {
    fn new(ms: i64) -> Self {
        Self(AtomicI64::new(ms))
    }
    fn advance(&self, delta: i64) {
        self.0.fetch_add(delta, Ordering::SeqCst);
    }
}
impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

type MockFn = Box<
    dyn Fn(UpstreamRequest, CancellationToken) -> Result<UpstreamResponse, TransportError>
        + Send
        + Sync,
>;

struct MockTransport {
    captured: Mutex<Vec<UpstreamRequest>>,
    queue: Mutex<VecDeque<MockFn>>,
}

impl MockTransport {
    fn new() -> Self {
        Self {
            captured: Mutex::new(Vec::new()),
            queue: Mutex::new(VecDeque::new()),
        }
    }
    fn push<F>(&self, f: F)
    where
        F: Fn(UpstreamRequest, CancellationToken) -> Result<UpstreamResponse, TransportError>
            + Send
            + Sync
            + 'static,
    {
        self.queue.lock().unwrap().push_back(Box::new(f));
    }
    fn captured(&self) -> Vec<UpstreamRequest> {
        self.captured.lock().unwrap().clone()
    }
}

impl UpstreamTransport for MockTransport {
    fn send<'a>(
        &'a self,
        req: UpstreamRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UpstreamResponse, TransportError>> {
        self.captured.lock().unwrap().push(req.clone());
        let h = self.queue.lock().unwrap().pop_front();
        Box::pin(async move {
            match h {
                Some(f) => f(req, cancel),
                None => Err(TransportError::Connect("no mock response".to_owned())),
            }
        })
    }
}

fn provider(id: &str, adapter: ProviderAdapterKind) -> EndpointProvider {
    EndpointProvider {
        id: id.to_owned(),
        base_url: format!("https://{id}.example/v1"),
        adapter,
        auth_kind: ProviderAuthKind::ApiKey,
        api_key: Some(SecretString::new(concat!("sk-", "provider-secret-9999"))),
        models: vec!["m1".to_owned()],
        embedding_models: Vec::new(),
        live_models: false,
        disabled: false,
        local_upstream: false,
        stall_timeout_sec: None,
        max_retries: 0,
        preserve_reasoning: true,
    }
}

fn post(path: &str, body: Value) -> EndpointRequest {
    EndpointRequest {
        method: "POST".to_owned(),
        path: path.to_owned(),
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: Bytes::from(body.to_string()),
        caller: CallerContext::default(),
    }
}

fn ok_json(val: Value) -> Result<UpstreamResponse, TransportError> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    Ok(UpstreamResponse {
        status: 200,
        headers,
        body: UpstreamBody::Buffered(Bytes::from(val.to_string())),
    })
}

fn ok_sse(items: Vec<UpstreamStreamItem>) -> Result<UpstreamResponse, TransportError> {
    let (tx, rx) = mpsc::channel(items.len().max(1) + 1);
    for item in items {
        let _ = tx.try_send(item);
    }
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
    Ok(UpstreamResponse {
        status: 200,
        headers,
        body: UpstreamBody::Stream(rx),
    })
}

#[tokio::test]
async fn p14_34_tool_result_turn_never_inherits_prior_seal_and_propagates_affinity() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        let mut headers = BTreeMap::new();
        headers.insert("x-should-retry".to_owned(), "false".to_owned());
        Ok(UpstreamResponse {
            status: 429,
            headers,
            body: UpstreamBody::Buffered(Bytes::from(r#"{"error":{"message":"rate limited"}}"#)),
        })
    });
    transport.push(|_, _| {
        ok_json(json!({
            "id": "resp_2",
            "status": "completed",
            "output": [{ "type": "message", "content": "done" }],
            "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 }
        }))
    });

    let mut cfg = EndpointConfig::default();
    cfg.providers.insert(
        "oai".to_owned(),
        provider("oai", ProviderAdapterKind::OpenAiResponses),
    );
    let usage = Arc::new(InMemoryUsageSink::new());
    let disp = EndpointDispatcher::new(
        cfg,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        usage.clone(),
    );

    let mut req1 = post(
        "/v1/responses",
        json!({ "model": "oai/m1", "input": [{ "role": "user", "content": "hi" }] }),
    );
    req1.headers
        .insert("session-id".to_owned(), "sess-abc-123".to_owned());
    req1.headers.insert(
        "x-claude-code-session-id".to_owned(),
        "shared-subagent".to_owned(),
    );
    let DispatchOutcome::Handled(resp1) = disp.dispatch_data_plane(&req1).await else {
        panic!("expected handled");
    };
    assert_eq!(resp1.status, 429);
    assert_eq!(resp1.header("x-should-retry"), Some("false"));
    assert_eq!(resp1.header("x-session-affinity"), Some("sess-abc-123"));
    assert_eq!(resp1.header("x-opencodex-lane"), Some("native-passthrough"));

    let mut req2 = post(
        "/v1/responses",
        json!({
            "model": "oai/m1",
            "input": [{ "type": "function_call_output", "call_id": "call_1", "output": "ok" }]
        }),
    );
    req2.headers.insert(
        "x-claude-code-session-id".to_owned(),
        "shared-subagent".to_owned(),
    );
    let DispatchOutcome::Handled(resp2) = disp.dispatch_data_plane(&req2).await else {
        panic!("expected handled");
    };
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.header("x-opencodex-turn-seal-fresh"), Some("true"));
    assert_eq!(resp2.header("x-opencodex-tool-result-turn"), Some("true"));
    assert_eq!(resp2.header("x-session-affinity"), None);

    let sent = transport.captured();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0]
            .headers
            .get("x-session-affinity")
            .map(String::as_str),
        Some("sess-abc-123")
    );
    assert!(!sent[1].headers.contains_key("x-session-affinity"));
    assert_eq!(usage.snapshot().len(), 2);
}

#[tokio::test]
async fn p14_34_sse_terminal_cyber_policy_stall_abort_and_translated_lane() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from("data: [DONE]\n\n")),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            )),
        ])
    });
    transport.push(|_, _| {
        ok_sse(vec![UpstreamStreamItem::Chunk(Bytes::from(
            "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"sequence_number\":3,\"response\":{\"id\":\"r9\",\"model\":\"m1\",\"status\":\"incomplete\",\"output\":[],\"incomplete_details\":{\"reason\":\"cyber_policy Bearer sk-leak-123456789\"}}}\n\n",
        ))])
    });
    transport.push(|_, _| ok_sse(vec![UpstreamStreamItem::Delay(Duration::from_secs(2))]));
    transport.push(|_, _| ok_json(json!({ "id": "chat_1", "choices": [] })));

    let mut p_resp = provider("oai", ProviderAdapterKind::OpenAiResponses);
    p_resp.stall_timeout_sec = Some(1);
    let mut cfg = EndpointConfig::default();
    cfg.providers.insert("oai".to_owned(), p_resp);
    cfg.providers.insert(
        "chatp".to_owned(),
        provider("chatp", ProviderAdapterKind::OpenAiChat),
    );
    let usage = Arc::new(InMemoryUsageSink::new());
    let disp = EndpointDispatcher::new(
        cfg,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        usage.clone(),
    );

    let DispatchOutcome::Handled(r1) = disp
        .dispatch_data_plane(&post(
            "/v1/responses",
            json!({ "model": "oai/m1", "stream": true }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r1.status, 502);
    let t1 = String::from_utf8_lossy(&r1.body);
    assert!(t1.contains("adapter_eof"));
    assert_eq!(t1.matches("data: [DONE]").count(), 1);

    let DispatchOutcome::Handled(r2) = disp
        .dispatch_data_plane(&post(
            "/v1/responses",
            json!({ "model": "oai/m1", "stream": true }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r2.status, 400);
    let t2 = String::from_utf8_lossy(&r2.body);
    assert!(t2.contains("event: response.failed"));
    assert!(t2.contains("cyber_policy"));
    assert!(!t2.contains("sk-leak-123456789"));

    let DispatchOutcome::Handled(r3) = disp
        .dispatch_data_plane(&post(
            "/v1/responses",
            json!({ "model": "oai/m1", "stream": true }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r3.status, 504);
    assert!(String::from_utf8_lossy(&r3.body).contains("upstream_stall_timeout"));

    let DispatchOutcome::Handled(r4) = disp
        .dispatch_data_plane(&post(
            "/v1/responses",
            json!({ "model": "chatp/m1", "input": [] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r4.status, 200);
    assert_eq!(r4.header("x-opencodex-lane"), Some("translated"));
    assert!(transport.captured()[3].url.ends_with("/chat/completions"));

    transport.push(|_, _| Err(TransportError::Cancelled));
    let aborted = post("/v1/responses", json!({ "model": "oai/m1" }));
    aborted.caller.cancel.cancel();
    let DispatchOutcome::Handled(r5) = disp.dispatch_data_plane(&aborted).await else {
        panic!("expected handled");
    };
    assert_eq!(r5.status, 499);
    assert_eq!(
        usage.snapshot().last().unwrap().close_reason,
        "client_cancel"
    );
}

#[tokio::test]
async fn p14_35_chat_spend_single_usage_stall_lenient_finish_and_reasoning() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        Ok(UpstreamResponse {
            status: 503,
            headers: BTreeMap::new(),
            body: UpstreamBody::Buffered(Bytes::from(r#"{"error":{"message":"busy"}}"#)),
        })
    });
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think-step\",\"tool_calls\":[{\"index\":0,\"id\":\"call_42\",\"function\":{\"name\":\"search\",\"arguments\":\"{}\"}}]}}]}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from("data: [DONE]\n\n")),
        ])
    });
    transport.push(|_, _| {
        ok_sse(vec![UpstreamStreamItem::Chunk(Bytes::from(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n",
        ))])
    });
    transport.push(|_, _| {
        ok_sse(vec![UpstreamStreamItem::Chunk(Bytes::from(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_cut\",\"function\":{\"name\":\"run\",\"arguments\":\"{\\\"a\"}}]}}]}\n\n",
        ))])
    });
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from(": keepalive\n\n")),
            UpstreamStreamItem::Delay(Duration::from_secs(2)),
        ])
    });

    let mut p = provider("chatp", ProviderAdapterKind::OpenAiChat);
    p.max_retries = 1;
    p.stall_timeout_sec = Some(1);
    let mut cfg = EndpointConfig::default();
    cfg.providers.insert("chatp".to_owned(), p);
    cfg.max_workflow_sends = Some(6);
    let usage = Arc::new(InMemoryUsageSink::new());
    let clock = Arc::new(FakeClock::new(10_000));
    let disp = EndpointDispatcher::new(
        cfg,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        usage.clone(),
    )
    .with_clock(clock.clone());

    let mut req1 = post(
        "/v1/chat/completions",
        json!({ "model": "chatp/m1", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }),
    );
    req1.headers
        .insert("thread-id".to_owned(), "thr_1".to_owned());
    let DispatchOutcome::Handled(r1) = disp.dispatch_data_plane(&req1).await else {
        panic!("expected handled");
    };
    assert_eq!(r1.status, 200);
    assert_eq!(r1.header("x-opencodex-lane"), Some("native-edit-plan"));
    assert_eq!(usage.snapshot().len(), 1);
    assert_eq!(usage.snapshot()[0].physical_sends, 2);
    let sent0: Value = serde_json::from_slice(&transport.captured()[0].body).unwrap();
    assert_eq!(sent0["stream_options"]["include_usage"], json!(true));
    assert_eq!(sent0["model"], json!("m1"));

    let scope_ok = disp
        .reasoning_cache()
        .derive_scope_id(
            None,
            true,
            "thr_1",
            "chatp",
            "https://chatp.example/v1",
            "m1",
            Some(&SecretString::new(concat!("sk-", "provider-secret-9999"))),
        )
        .unwrap();
    let scope_rotated_same_len = disp
        .reasoning_cache()
        .derive_scope_id(
            None,
            true,
            "thr_1",
            "chatp",
            "https://chatp.example/v1",
            "m1",
            Some(&SecretString::new(concat!("sk-", "provider-secret-8888"))),
        )
        .unwrap();
    let scope_other_caller = disp
        .reasoning_cache()
        .derive_scope_id(
            Some(&SecretString::new("tenant-b-key")),
            true,
            "thr_1",
            "chatp",
            "https://chatp.example/v1",
            "m1",
            Some(&SecretString::new(concat!("sk-", "provider-secret-9999"))),
        )
        .unwrap();
    assert_eq!(
        disp.reasoning_cache()
            .recall(&scope_ok, "call_42")
            .as_deref(),
        Some("think-step")
    );
    assert_eq!(
        disp.reasoning_cache()
            .recall(&scope_rotated_same_len, "call_42"),
        None
    );
    assert_eq!(
        disp.reasoning_cache()
            .recall(&scope_other_caller, "call_42"),
        None
    );

    let DispatchOutcome::Handled(r2) = disp
        .dispatch_data_plane(&post(
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "stream": true, "messages": [{ "role": "user", "content": "a" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r2.status, 200);
    assert!(String::from_utf8_lossy(&r2.body).contains("data: [DONE]"));

    let DispatchOutcome::Handled(r3) = disp
        .dispatch_data_plane(&post(
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "stream": true, "messages": [{ "role": "user", "content": "b" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r3.status, 502);
    assert!(String::from_utf8_lossy(&r3.body).contains("upstream_sse_truncated"));

    clock.advance(50);
    let DispatchOutcome::Handled(r4) = disp
        .dispatch_data_plane(&post(
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "stream": true, "messages": [{ "role": "user", "content": "c" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r4.status, 502);
    assert!(String::from_utf8_lossy(&r4.body).contains("upstream_stall_timeout"));
    assert_eq!(usage.snapshot().len(), 4);

    let mut cfg_spend = EndpointConfig {
        max_pool_tokens: Some(1),
        ..Default::default()
    };
    cfg_spend.providers.insert(
        "chatp".to_owned(),
        provider("chatp", ProviderAdapterKind::OpenAiChat),
    );
    let disp_spend = EndpointDispatcher::new(
        cfg_spend,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        usage.clone(),
    );
    let before = transport.captured().len();
    let DispatchOutcome::Handled(r5) = disp_spend
        .dispatch_data_plane(&post(
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "messages": [{ "role": "user", "content": "spend limit hit" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r5.status, 429);
    assert_eq!(
        r5.header("x-opencodex-local-refusal"),
        Some("workflow_spend_exhausted")
    );
    assert_eq!(transport.captured().len(), before);
}
