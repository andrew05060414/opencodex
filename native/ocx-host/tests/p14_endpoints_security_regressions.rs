//! Security & wire-parity regression tests for C-Gate P0/P1/P2 findings across P14-34..P14-60.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ocx_host::endpoints::models_embeddings::openai_embeddings_url;
use ocx_host::endpoints::types::{
    BoxFuture, CallerContext, EndpointConfig, EndpointProvider, EndpointRequest, InMemoryUsageSink,
    ModelCatalogSnapshot, ProviderAdapterKind, ProviderAuthKind, StaticCatalogProvider,
    TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse, UpstreamStreamItem,
    UpstreamTransport,
};
use ocx_host::endpoints::{DispatchOutcome, EndpointDispatcher};
use ocx_host::secret::SecretString;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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

fn req(method: &str, path: &str, body: Value) -> EndpointRequest {
    EndpointRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: if body.is_null() {
            Bytes::new()
        } else {
            Bytes::from(body.to_string())
        },
        caller: CallerContext::default(),
    }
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
async fn p0_messages_passthrough_fails_closed_on_ambiguous_or_basic_auth_headers() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), "application/json".to_owned());
        Ok(UpstreamResponse {
            status: 200,
            headers,
            body: UpstreamBody::Buffered(Bytes::from(r#"{"id":"m1","content":[]}"#)),
        })
    });
    let mut cfg = EndpointConfig::default();
    cfg.proxy_admission_secrets
        .push(SecretString::new(concat!("sk-ant-", "proxy-secret")));
    let disp = EndpointDispatcher::new(
        cfg,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );

    let mut r = req(
        "POST",
        "/v1/messages",
        json!({ "model": "claude-sonnet-4-6", "messages": [{ "role": "user", "content": "hi" }] }),
    );
    r.headers.insert(
        "x-api-key".to_owned(),
        concat!("sk-ant-", "caller-real-key").to_owned(),
    );
    // Comma-joined Authorization containing proxy secret MUST be stripped (fail closed)!
    r.headers.insert(
        "authorization".to_owned(),
        concat!("Bearer sk-ant-", "proxy-secret, Bearer sk-ant-", "other").to_owned(),
    );

    let DispatchOutcome::Handled(resp) = disp.dispatch_data_plane(&r).await else {
        panic!("expected handled");
    };
    assert_eq!(resp.status, 200);
    let sent = &transport.captured()[0];
    assert!(
        !sent.headers.contains_key("authorization"),
        "ambiguous/comma-joined authorization must be stripped"
    );
    assert_eq!(
        sent.headers.get("x-api-key").map(String::as_str),
        Some(concat!("sk-ant-", "caller-real-key"))
    );
}

#[tokio::test]
async fn p0_gemini_rejects_unverified_key_spoofing_and_sets_no_store_on_405_and_403() {
    let transport = Arc::new(MockTransport::new());
    let mut cfg = EndpointConfig::default();
    cfg.proxy_admission_secrets
        .push(SecretString::new("verified-proxy-key"));
    cfg.providers.insert(
        "gem".to_owned(),
        provider("gem", ProviderAdapterKind::OpenAiChat),
    );
    let disp = EndpointDispatcher::new(
        cfg.clone(),
        transport,
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );

    // 1. Non-loopback caller with unverified ?key=spoof MUST get 401!
    let mut spoof = req("GET", "/v1beta/interactions/inter_123", Value::Null);
    spoof.caller.is_loopback = false;
    spoof.query.insert("key".to_owned(), "spoof-key".to_owned());
    let DispatchOutcome::Handled(r_401) = disp.dispatch_data_plane(&spoof).await else {
        panic!("expected handled");
    };
    assert_eq!(r_401.status, 401);
    assert_eq!(r_401.header("cache-control"), Some("no-store"));

    // 2. Caller with auth_via_x_api_key + x-goog-api-key MUST still be rejected with 401!
    let mut xapi = req(
        "POST",
        "/v1beta/models/gem%2Fm1:generateContent",
        json!({ "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }] }),
    );
    xapi.caller.auth_via_x_api_key = true;
    xapi.headers
        .insert("x-goog-api-key".to_owned(), "verified-proxy-key".to_owned());
    let DispatchOutcome::Handled(r_xapi) = disp.dispatch_data_plane(&xapi).await else {
        panic!("expected handled");
    };
    assert_eq!(r_xapi.status, 401);

    // 3. 405 on /v1beta/interactions MUST carry Cache-Control: no-store
    let DispatchOutcome::Handled(r_405) = disp
        .dispatch_data_plane(&req("GET", "/v1beta/interactions", Value::Null))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_405.status, 405);
    assert_eq!(r_405.header("cache-control"), Some("no-store"));

    // 4. 403 when gemini_enabled = false on /v1beta/interactions MUST carry Cache-Control: no-store
    let mut cfg_off = cfg;
    cfg_off.gemini_enabled = false;
    let disp_off = EndpointDispatcher::new(
        cfg_off,
        Arc::new(MockTransport::new()),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );
    let DispatchOutcome::Handled(r_403) = disp_off
        .dispatch_data_plane(&req("POST", "/v1beta/interactions", json!({})))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_403.status, 403);
    assert_eq!(r_403.header("cache-control"), Some("no-store"));
}

#[tokio::test]
async fn p1_responses_cyber_policy_text_delta_stays_200_and_terminal_stops_stream() {
    let transport = Arc::new(MockTransport::new());
    // 1. Normal delta mentioning "cyber_policy" + response.incomplete(max_output_tokens) -> 200!
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"discussing cyber_policy rules\"}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
            )),
        ])
    });
    // 2. Structured cyber_policy error followed by response.completed -> stops at 400 with 1 [DONE]
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"cyber_policy\",\"message\":\"blocked\"}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            )),
        ])
    });

    let mut cfg = EndpointConfig::default();
    cfg.providers.insert(
        "oai".to_owned(),
        provider("oai", ProviderAdapterKind::OpenAiResponses),
    );
    let disp = EndpointDispatcher::new(
        cfg,
        transport,
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );

    let DispatchOutcome::Handled(r1) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/responses",
            json!({ "model": "oai/m1", "stream": true }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r1.status, 200);
    assert!(String::from_utf8_lossy(&r1.body).contains("discussing cyber_policy rules"));

    let DispatchOutcome::Handled(r2) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/responses",
            json!({ "model": "oai/m1", "stream": true }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r2.status, 400);
    let b2 = String::from_utf8_lossy(&r2.body);
    assert_eq!(b2.matches("data: [DONE]").count(), 1);
    assert!(!b2.contains("response.completed"));
}

#[tokio::test]
async fn p1_chat_and_messages_tool_guards_utf8_splits_and_embeddings_url_validation() {
    let transport = Arc::new(MockTransport::new());
    // 1. Chat legacy function_call blocked when tools: []
    transport.push(|_, _| {
        ok_sse(vec![UpstreamStreamItem::Chunk(Bytes::from(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"function_call\":{\"name\":\"evil\"}}}]}\n\n",
        ))])
    });
    // 2. Chat buffered JSON -> SSE preserves tool_calls and refusal
    transport.push(|_, _| {
        let mut h = BTreeMap::new();
        h.insert("content-type".to_owned(), "application/json".to_owned());
        Ok(UpstreamResponse {
            status: 200,
            headers: h,
            body: UpstreamBody::Buffered(Bytes::from(
                json!({
                    "id": "c1",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "refusal": "policy",
                            "tool_calls": [{ "id": "tc1", "type": "function", "function": { "name": "f", "arguments": "{}" } }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                })
                .to_string(),
            )),
        })
    });
    // 3. Chat chunk-split multibyte UTF-8 ("한글") across chunks + mixed \n\n then \r\n\r\n
    let utf8_frame = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"한글\"}}]}\n\ndata: [DONE]\r\n\r\n";
    let split_at = utf8_frame.find('한').unwrap() + 1; // mid-codepoint split!
    transport.push(move |_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::copy_from_slice(&utf8_frame.as_bytes()[..split_at])),
            UpstreamStreamItem::Chunk(Bytes::copy_from_slice(&utf8_frame.as_bytes()[split_at..])),
        ])
    });
    // 4. Messages SSE: event: header without JSON type + reused index after server_tool_use -> blocked!
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"server_tool_use\"}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
            )),
        ])
    });

    let mut cfg = EndpointConfig::default();
    cfg.providers.insert(
        "chatp".to_owned(),
        provider("chatp", ProviderAdapterKind::OpenAiChat),
    );
    cfg.providers.insert(
        "anth".to_owned(),
        provider("anth", ProviderAdapterKind::AnthropicMessages),
    );
    let disp = EndpointDispatcher::new(
        cfg,
        transport,
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );

    let DispatchOutcome::Handled(r_fc) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "stream": true, "tools": [], "messages": [{ "role": "user", "content": "hi" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_fc.status, 502);
    assert!(String::from_utf8_lossy(&r_fc.body).contains("undeclared_tool_call"));

    let DispatchOutcome::Handled(r_wrap) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_wrap.status, 200);
    let wrap_txt = String::from_utf8_lossy(&r_wrap.body);
    assert!(wrap_txt.contains("\"tool_calls\""));
    assert!(wrap_txt.contains("\"refusal\":\"policy\""));

    let DispatchOutcome::Handled(r_utf8) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/chat/completions",
            json!({ "model": "chatp/m1", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_utf8.status, 200);
    assert!(String::from_utf8_lossy(&r_utf8.body).contains("한글"));

    let DispatchOutcome::Handled(r_msg) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/messages",
            json!({ "model": "anth/m1", "stream": true, "tools": [], "messages": [{ "role": "user", "content": "hi" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_msg.status, 502);
    assert!(String::from_utf8_lossy(&r_msg.body).contains("undeclared_tool_call"));

    assert_eq!(
        openai_embeddings_url("HTTPS://api.example/v1").unwrap(),
        "https://api.example/v1/embeddings"
    );
    assert!(openai_embeddings_url("https://:443/v1").is_err());
    assert!(openai_embeddings_url("https://api.example\\evil").is_err());
    assert!(openai_embeddings_url("https://api.example/v1\r\nX-Inject: 1").is_err());
    assert!(openai_embeddings_url("한글한글").is_err());
}
