//! Integration tests for P14-36 (`POST /v1/messages` & `/v1/messages/count_tokens`)
//! and P14-37 (`GET /v1/models` & `POST /v1/embeddings`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ocx_host::endpoints::models_embeddings::openai_embeddings_url;
use ocx_host::endpoints::types::{
    BoxFuture, CachedModelRow, CallerContext, EndpointConfig, EndpointProtocol, EndpointProvider,
    EndpointRequest, InMemoryUsageSink, ModelCatalogSnapshot, ProviderAdapterKind,
    ProviderAuthKind, StaticCatalogProvider, TransportError, UpstreamBody, UpstreamRequest,
    UpstreamResponse, UpstreamStreamItem, UpstreamTransport, UsageCommitGuard, UsageRecord,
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

fn provider(
    id: &str,
    adapter: ProviderAdapterKind,
    auth: ProviderAuthKind,
    models: &[&str],
    embeds: &[&str],
    live: bool,
) -> EndpointProvider {
    EndpointProvider {
        id: id.to_owned(),
        base_url: format!("https://{id}.example/v1"),
        adapter,
        auth_kind: auth,
        api_key: Some(SecretString::new(concat!("sk-", "provider-key-999"))),
        models: models.iter().map(|s| (*s).to_owned()).collect(),
        embedding_models: embeds.iter().map(|s| (*s).to_owned()).collect(),
        live_models: live,
        disabled: false,
        local_upstream: false,
        stall_timeout_sec: None,
        max_retries: 0,
        preserve_reasoning: false,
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

fn ok_json(status: u16, val: Value) -> Result<UpstreamResponse, TransportError> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    Ok(UpstreamResponse {
        status,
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
async fn p14_36_messages_passthrough_oauth_deferral_ping_tool_guard_and_single_usage_owner() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        ok_sse(vec![
            UpstreamStreamItem::Chunk(Bytes::from("event: ping\ndata: {\"type\":\"ping\"}\n\n")),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"content\":[],\"usage\":{\"input_tokens\":20}}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\n",
            )),
            UpstreamStreamItem::Chunk(Bytes::from(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            )),
        ])
    });
    transport.push(|_, _| {
        ok_sse(vec![UpstreamStreamItem::Chunk(Bytes::from(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"name\":\"sneaky_tool\"}}\n\n",
        ))])
    });

    let mut cfg = EndpointConfig::default();
    cfg.proxy_admission_secrets.push(SecretString::new(concat!(
        "sk-ant-",
        "proxy-admission-secret"
    )));
    cfg.providers.insert(
        "anth".to_owned(),
        provider(
            "anth",
            ProviderAdapterKind::AnthropicMessages,
            ProviderAuthKind::ApiKey,
            &["m1"],
            &[],
            false,
        ),
    );
    cfg.providers.insert(
        "anth-oauth".to_owned(),
        provider(
            "anth-oauth",
            ProviderAdapterKind::AnthropicMessages,
            ProviderAuthKind::OAuth,
            &["m1"],
            &[],
            false,
        ),
    );
    let usage = Arc::new(InMemoryUsageSink::new());
    let disp = EndpointDispatcher::new(
        cfg,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        usage.clone(),
    );

    let mut req1 = req(
        "POST",
        "/v1/messages",
        json!({ "model": "claude-sonnet-4-6", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }),
    );
    req1.headers.insert(
        "x-api-key".to_owned(),
        concat!("sk-ant-", "caller-own-key").to_owned(),
    );
    req1.headers.insert(
        "x-opencodex-api-key".to_owned(),
        concat!("sk-ant-", "proxy-admission-secret").to_owned(),
    );
    let shared_guard = UsageCommitGuard::new(usage.clone());
    let DispatchOutcome::Handled(r1) = disp
        .dispatch_data_plane_with_guard(&req1, &shared_guard)
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r1.status, 200);
    assert_eq!(
        r1.header("x-opencodex-lane"),
        Some("caller-native-passthrough")
    );
    let body1 = String::from_utf8_lossy(&r1.body);
    assert!(body1.contains("event: ping"));
    assert!(body1.contains("event: message_stop"));
    let sent0 = &transport.captured()[0];
    assert!(!sent0.headers.contains_key("x-opencodex-api-key"));
    assert_eq!(
        sent0.headers.get("x-api-key").map(String::as_str),
        Some(concat!("sk-ant-", "caller-own-key"))
    );
    // Outer layer attempting a second commit MUST be dropped (single-owner usage emission!).
    assert!(!shared_guard.commit_once(UsageRecord {
        request_id: "dup".to_owned(),
        protocol: EndpointProtocol::Messages,
        provider: "outer".to_owned(),
        model: "m".to_owned(),
        requested_model: "m".to_owned(),
        status: 200,
        duration_ms: 1,
        first_output_ms: None,
        close_reason: "dup".to_owned(),
        physical_sends: 1,
        usage: None,
        error_code: None,
        failure_cause: None,
        recovery_kinds: Vec::new(),
    }));
    assert_eq!(usage.snapshot().len(), 1);
    assert_eq!(usage.snapshot()[0].usage.as_ref().unwrap().input_tokens, 20);
    assert_eq!(usage.snapshot()[0].usage.as_ref().unwrap().output_tokens, 7);

    let DispatchOutcome::Handled(r_oauth) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/messages",
            json!({ "model": "anth-oauth/m1", "messages": [{ "role": "user", "content": "hi" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_oauth.status, 501);
    let j_oauth = r_oauth.json_body().unwrap();
    assert_eq!(j_oauth["type"], json!("error"));
    assert!(
        j_oauth["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Phase 15")
    );

    let DispatchOutcome::Handled(r_guard) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/messages",
            json!({ "model": "anth/m1", "stream": true, "tools": [], "messages": [{ "role": "user", "content": "hi" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_guard.status, 502);
    assert!(String::from_utf8_lossy(&r_guard.body).contains("undeclared_tool_call"));

    let sends_before = transport.captured().len();
    let DispatchOutcome::Handled(r_cnt) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/messages/count_tokens",
            json!({ "model": "anth/m1", "messages": [{ "role": "user", "content": "hello world" }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_cnt.status, 200);
    assert!(r_cnt.json_body().unwrap()["input_tokens"].as_u64().unwrap() >= 1);
    assert_eq!(transport.captured().len(), sends_before);
}

#[tokio::test]
async fn p14_37_models_zero_outbound_fetch_pending_signal_and_embeddings_contract() {
    let transport = Arc::new(MockTransport::new());
    let mut cfg = EndpointConfig::default();
    cfg.providers.insert(
        "liveonly".to_owned(),
        provider(
            "liveonly",
            ProviderAdapterKind::OpenAiChat,
            ProviderAuthKind::ApiKey,
            &[],
            &[],
            true,
        ),
    );
    let catalog = Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default()));
    let usage = Arc::new(InMemoryUsageSink::new());
    let disp = EndpointDispatcher::new(cfg, transport.clone(), catalog.clone(), usage.clone());

    let DispatchOutcome::Handled(r_pending) = disp
        .dispatch_data_plane(&req("GET", "/v1/models", Value::Null))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_pending.status, 503);
    let j_pending = r_pending.json_body().unwrap();
    assert_eq!(j_pending["partial"], json!(true));
    assert_eq!(j_pending["pending"], json!(["models"]));
    assert_eq!(transport.captured().len(), 0);

    let mut cfg2 = EndpointConfig::default();
    cfg2.providers.insert(
        "p1".to_owned(),
        provider(
            "p1",
            ProviderAdapterKind::OpenAiChat,
            ProviderAuthKind::ApiKey,
            &["gpt-5", "text-embed-3"],
            &["text-embed-3"],
            true,
        ),
    );
    catalog.update(ModelCatalogSnapshot {
        cached_providers: vec!["p1".to_owned()],
        rows: vec![CachedModelRow {
            provider: "p1".to_owned(),
            id: "cached-chat".to_owned(),
            owned_by: Some("openai".to_owned()),
            context_window: Some(128_000),
            max_input_tokens: Some(100_000),
            max_output_tokens: Some(16_384),
            reasoning_efforts: vec!["low".to_owned(), "high".to_owned()],
            default_reasoning_effort: Some("high".to_owned()),
            input_modalities: vec!["text".to_owned(), "image".to_owned()],
        }],
    });
    let disp2 = EndpointDispatcher::new(cfg2.clone(), transport.clone(), catalog, usage.clone())
        .with_embedding_buffer_slots(1);
    let DispatchOutcome::Handled(r_list) = disp2
        .dispatch_data_plane(&req("GET", "/v1/models", Value::Null))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_list.status, 200);
    let j_list = r_list.json_body().unwrap();
    let ids: Vec<&str> = j_list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"p1/gpt-5"));
    assert!(ids.contains(&"p1/cached-chat"));
    assert!(!ids.contains(&"p1/text-embed-3"));
    for id in &ids {
        assert!(cfg2.resolve_provider_model(id).is_some());
    }
    assert_eq!(transport.captured().len(), 0);

    assert_eq!(
        openai_embeddings_url("https://user:pass@api.example/v1/chat/completions?foo=1#frag")
            .unwrap(),
        "https://api.example/v1/embeddings"
    );
    assert!(openai_embeddings_url("ftp://bad.example").is_err());

    let mut x_api = req(
        "POST",
        "/v1/embeddings",
        json!({ "model": "p1/text-embed-3", "input": "hi" }),
    );
    x_api.caller.auth_via_x_api_key = true;
    let DispatchOutcome::Handled(r_401) = disp2.dispatch_data_plane(&x_api).await else {
        panic!("expected handled");
    };
    assert_eq!(r_401.status, 401);

    let DispatchOutcome::Handled(r_400) = disp2
        .dispatch_data_plane(&req(
            "POST",
            "/v1/embeddings",
            json!({ "model": "p1/text-embed-3", "input": "hi", "extra_field": 1 }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_400.status, 400);

    let DispatchOutcome::Handled(r_404) = disp2
        .dispatch_data_plane(&req(
            "POST",
            "/v1/embeddings",
            json!({ "model": "text-embed-3", "input": "hi" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_404.status, 404);
    assert_eq!(
        r_404.json_body().unwrap()["error"]["code"],
        json!("model_not_found")
    );

    transport.push(|_, _| ok_json(302, json!({ "redirect": "http://169.254.169.254" })));
    let DispatchOutcome::Handled(r_302) = disp2
        .dispatch_data_plane(&req(
            "POST",
            "/v1/embeddings",
            json!({ "model": "p1/text-embed-3", "input": "hi" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_302.status, 502);
    assert!(!String::from_utf8_lossy(&r_302.body).contains("169.254"));

    transport.push(|_, _| {
        ok_json(
            200,
            json!({ "object": "list", "data": [{ "embedding": [0.1, 0.2] }], "usage": { "prompt_tokens": 9, "total_tokens": 9 } }),
        )
    });
    let DispatchOutcome::Handled(r_ok) = disp2
        .dispatch_data_plane(&req(
            "POST",
            "/v1/embeddings",
            json!({ "model": "p1/text-embed-3", "input": "hello" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_ok.status, 200);
    let last_usage = usage.snapshot().last().unwrap().usage.clone().unwrap();
    assert_eq!(last_usage.input_tokens, 9);
    assert_eq!(last_usage.output_tokens, 0);
}
