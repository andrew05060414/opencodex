//! Integration tests for P14-38 (`Gemini Native`), P14-60 (`Interactions LRU Store & Ownership`),
//! P14-39 (`Ollama 5 exact data paths`), and P14-56 (`Data-Plane Diagnostics Snapshot`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ocx_host::endpoints::diagnostics::{KiroQuotaMetricRow, UsageDebugRecord};
use ocx_host::endpoints::interactions::InteractionsStoreLimits;
use ocx_host::endpoints::types::{
    BoxFuture, CallerContext, Clock, EndpointConfig, EndpointProvider, EndpointRequest,
    InMemoryUsageSink, ModelCatalogSnapshot, ProviderAdapterKind, ProviderAuthKind,
    StaticCatalogProvider, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
    UpstreamTransport,
};
use ocx_host::endpoints::{DispatchOutcome, EndpointDispatcher};
use ocx_host::secret::SecretString;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

struct FakeClock(AtomicI64);
impl FakeClock {
    fn new(ms: i64) -> Self {
        Self(AtomicI64::new(ms))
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

fn chat_provider(id: &str, models: &[&str]) -> EndpointProvider {
    EndpointProvider {
        id: id.to_owned(),
        base_url: format!("https://{id}.example/v1"),
        adapter: ProviderAdapterKind::OpenAiChat,
        auth_kind: ProviderAuthKind::ApiKey,
        api_key: Some(SecretString::new(concat!("sk-", "provider-key-999"))),
        models: models.iter().map(|s| (*s).to_owned()).collect(),
        embedding_models: Vec::new(),
        live_models: false,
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

#[tokio::test]
async fn p14_38_and_p14_60_gemini_embed_501_count_tokens_and_interactions_lru_ownership() {
    let transport = Arc::new(MockTransport::new());
    let mut cfg = EndpointConfig::default();
    cfg.providers
        .insert("gem".to_owned(), chat_provider("gem", &["flash"]));
    let disp = EndpointDispatcher::new(
        cfg,
        transport.clone(),
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    )
    .with_clock(Arc::new(FakeClock::new(1_000_000)))
    .with_interactions_limits(InteractionsStoreLimits {
        max_entries: 2,
        max_owner_entries: 2,
        ..InteractionsStoreLimits::default()
    });

    for m in ["embedContent", "batchEmbedContents"] {
        let DispatchOutcome::Handled(r) = disp
            .dispatch_data_plane(&req(
                "POST",
                &format!("/v1beta/models/gem%2Fflash:{m}"),
                json!({}),
            ))
            .await
        else {
            panic!("expected handled");
        };
        assert_eq!(r.status, 501);
        assert_eq!(
            r.json_body().unwrap()["error"]["status"],
            json!("UNIMPLEMENTED")
        );
    }
    assert_eq!(transport.captured().len(), 0);

    let DispatchOutcome::Handled(r_ct) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1beta/models/gem%2Fflash:countTokens",
            json!({ "contents": [{ "role": "user", "parts": [{ "text": "hello world" }] }] }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(r_ct.status, 200);
    assert!(r_ct.json_body().unwrap()["totalTokens"].as_u64().unwrap() >= 1);
    assert_eq!(transport.captured().len(), 0);

    transport.push(|_, _| {
        ok_json(
            200,
            json!({ "choices": [{ "message": { "role": "assistant", "content": "pong" } }], "usage": { "prompt_tokens": 3, "completion_tokens": 2 } }),
        )
    });
    let mut gen_req = req(
        "POST",
        "/v1beta/models/gem%2Fflash:streamGenerateContent",
        json!({ "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }] }),
    );
    gen_req.query.insert("alt".to_owned(), "sse".to_owned());
    gen_req
        .headers
        .insert("x-goog-api-key".to_owned(), "key-owner-a".to_owned());
    let DispatchOutcome::Handled(r_gen) = disp.dispatch_data_plane(&gen_req).await else {
        panic!("expected handled");
    };
    assert_eq!(r_gen.status, 200);
    assert_eq!(r_gen.header("content-type"), Some("text/event-stream"));
    assert!(String::from_utf8_lossy(&r_gen.body).contains("pong"));

    for reply in ["first", "second", "third"] {
        let r = reply.to_owned();
        transport.push(move |_, _| {
            ok_json(
                200,
                json!({ "choices": [{ "message": { "role": "assistant", "content": r } }] }),
            )
        });
    }
    let keyed = |method: &str, path: &str, key: &str, body: Value| {
        let mut r = req(method, path, body);
        r.caller.api_key_presented = Some(SecretString::new(key));
        r
    };

    let DispatchOutcome::Handled(c1) = disp
        .dispatch_data_plane(&keyed(
            "POST",
            "/v1beta/interactions",
            "key-A",
            json!({ "model": "gem/flash", "input": "turn 1" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(c1.status, 200);
    assert_eq!(c1.header("cache-control"), Some("no-store"));
    assert_eq!(c1.header("x-opencodex-interaction-stored"), Some("true"));
    let id1 = c1.json_body().unwrap()["id"].as_str().unwrap().to_owned();

    // Foreign key (key-B) MUST receive 404 on GET, DELETE, CANCEL, and previous_interaction_id!
    for (m, p, b) in [
        ("GET", format!("/v1beta/interactions/{id1}"), Value::Null),
        ("DELETE", format!("/v1beta/interactions/{id1}"), Value::Null),
        (
            "POST",
            format!("/v1beta/interactions/{id1}/cancel"),
            Value::Null,
        ),
        (
            "POST",
            "/v1beta/interactions".to_owned(),
            json!({ "model": "gem/flash", "input": "steal", "previous_interaction_id": id1 }),
        ),
    ] {
        let DispatchOutcome::Handled(resp) =
            disp.dispatch_data_plane(&keyed(m, &p, "key-B", b)).await
        else {
            panic!("expected handled");
        };
        assert_eq!(resp.status, 404, "foreign key must fail {m} {p} with 404");
        assert_eq!(resp.header("cache-control"), Some("no-store"));
    }

    let DispatchOutcome::Handled(a_cancel) = disp
        .dispatch_data_plane(&keyed(
            "POST",
            &format!("/v1beta/interactions/{id1}/cancel"),
            "key-A",
            Value::Null,
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(a_cancel.status, 400);

    // Bounded LRU eviction: store [id1, id2], touch id1, then insert id3 -> id2 evicted!
    let DispatchOutcome::Handled(c2) = disp
        .dispatch_data_plane(&keyed(
            "POST",
            "/v1beta/interactions",
            "key-A",
            json!({ "model": "gem/flash", "input": "turn 2" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    let id2 = c2.json_body().unwrap()["id"].as_str().unwrap().to_owned();
    let DispatchOutcome::Handled(touch1) = disp
        .dispatch_data_plane(&keyed(
            "GET",
            &format!("/v1beta/interactions/{id1}"),
            "key-A",
            Value::Null,
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(touch1.status, 200);

    let DispatchOutcome::Handled(c3) = disp
        .dispatch_data_plane(&keyed(
            "POST",
            "/v1beta/interactions",
            "key-A",
            json!({ "model": "gem/flash", "input": "turn 3" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    let id3 = c3.json_body().unwrap()["id"].as_str().unwrap().to_owned();
    assert_eq!(disp.interactions().len(), 2);

    let DispatchOutcome::Handled(evicted) = disp
        .dispatch_data_plane(&keyed(
            "GET",
            &format!("/v1beta/interactions/{id2}"),
            "key-A",
            Value::Null,
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(evicted.status, 404);

    let DispatchOutcome::Handled(kept1) = disp
        .dispatch_data_plane(&keyed(
            "GET",
            &format!("/v1beta/interactions/{id1}"),
            "key-A",
            Value::Null,
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(kept1.status, 200);

    let DispatchOutcome::Handled(del3) = disp
        .dispatch_data_plane(&keyed(
            "DELETE",
            &format!("/v1beta/interactions/{id3}"),
            "key-A",
            Value::Null,
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(del3.status, 200);
    assert_eq!(disp.interactions().len(), 1);
}

#[tokio::test]
async fn p14_39_ollama_exact_five_paths_and_management_fallthrough() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        ok_json(
            200,
            json!({ "choices": [{ "message": { "role": "assistant", "content": "hi ollama" } }], "usage": { "prompt_tokens": 4, "completion_tokens": 2 } }),
        )
    });
    let mut cfg = EndpointConfig::default();
    cfg.providers
        .insert("loc".to_owned(), chat_provider("loc", &["llama3"]));
    let disp = EndpointDispatcher::new(
        cfg,
        transport,
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );

    let DispatchOutcome::Handled(v) = disp
        .dispatch_data_plane(&req("GET", "/api/version", Value::Null))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(v.status, 200);
    assert!(v.json_body().unwrap()["version"].is_string());

    let DispatchOutcome::Handled(t) = disp
        .dispatch_data_plane(&req("GET", "/api/tags", Value::Null))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(t.status, 200);
    assert_eq!(
        t.json_body().unwrap()["models"][0]["name"],
        json!("loc/llama3")
    );

    let DispatchOutcome::Handled(s) = disp
        .dispatch_data_plane(&req("POST", "/api/show", json!({ "model": "loc/llama3" })))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(s.status, 200);
    assert_eq!(
        s.json_body().unwrap()["capabilities"],
        json!(["completion"])
    );

    let DispatchOutcome::Handled(m405) = disp
        .dispatch_data_plane(&req("POST", "/api/tags", Value::Null))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(m405.status, 405);
    assert_eq!(m405.header("allow"), Some("GET"));

    let DispatchOutcome::Handled(g) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/api/generate",
            json!({ "model": "loc/llama3", "prompt": "hi" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(g.status, 200);
    assert_eq!(g.header("content-type"), Some("application/x-ndjson"));
    let lines: Vec<Value> = String::from_utf8_lossy(&g.body)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["done"], json!(false));
    assert_eq!(lines[1]["done"], json!(true));

    let DispatchOutcome::Handled(bad) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/api/chat",
            json!({ "model": "loc/llama3", "messages": [], "keep_alive": "5m" }),
        ))
        .await
    else {
        panic!("expected handled");
    };
    assert_eq!(bad.status, 400);

    for mgmt_path in [
        "/api/config",
        "/api/logs",
        "/api/metrics",
        "/api/ps",
        "/api/pull",
        "/api/claude/inbound-debug",
    ] {
        assert!(matches!(
            disp.dispatch_data_plane(&req("GET", mgmt_path, Value::Null))
                .await,
            DispatchOutcome::FallthroughToManagement
        ));
    }
}

#[tokio::test]
async fn p14_56_diagnostics_four_routes_zero_prompt_zero_credentials() {
    let transport = Arc::new(MockTransport::new());
    transport.push(|_, _| {
        ok_json(
            200,
            json!({ "id": "m1", "content": [{ "type": "text", "text": "ok" }], "usage": { "input_tokens": 5, "output_tokens": 3 } }),
        )
    });
    let mut cfg = EndpointConfig::default();
    cfg.providers.insert(
        "anth".to_owned(),
        EndpointProvider {
            adapter: ProviderAdapterKind::AnthropicMessages,
            ..chat_provider("anth", &["claude-1"])
        },
    );
    let disp = EndpointDispatcher::new(
        cfg,
        transport,
        Arc::new(StaticCatalogProvider::new(ModelCatalogSnapshot::default())),
        Arc::new(InMemoryUsageSink::new()),
    );

    let diag = disp.diagnostics();
    diag.set_claude_debug_enabled(true);
    let secret_prompt = "TOP_SECRET_USER_PROMPT_998877";
    let secret_cred = concat!("sk-", "live-secret-token-abcdef1234");

    let DispatchOutcome::Handled(_) = disp
        .dispatch_data_plane(&req(
            "POST",
            "/v1/messages",
            json!({
                "model": "anth/claude-1",
                "system": secret_prompt,
                "metadata": { "user_id": "raw-user-id-xyz" },
                "thread": { "type": "continue", "previous_message_id": "msg_secret_id" },
                "messages": [{ "role": "user", "content": secret_prompt }]
            }),
        ))
        .await
    else {
        panic!("expected handled");
    };

    let r_claude = disp
        .dispatch_diagnostics(&req("GET", "/api/claude/inbound-debug", Value::Null))
        .unwrap();
    assert_eq!(r_claude.status, 200);
    let txt_claude = String::from_utf8_lossy(&r_claude.body);
    assert!(!txt_claude.contains(secret_prompt));
    assert!(!txt_claude.contains("raw-user-id-xyz"));
    assert!(!txt_claude.contains("msg_secret_id"));
    let j_claude = r_claude.json_body().unwrap();
    assert_eq!(j_claude["enabled"], json!(true));
    assert_eq!(
        j_claude["entries"][0]["userIdTag"].as_str().unwrap().len(),
        8
    );

    diag.set_claude_debug_enabled(false);
    let r_cleared = disp
        .dispatch_diagnostics(&req("GET", "/api/claude/inbound-debug", Value::Null))
        .unwrap();
    assert_eq!(
        r_cleared.json_body().unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    diag.record_injection_log(&format!("Authorization: Bearer {secret_cred}"), 1234);
    let r_inj = disp
        .dispatch_diagnostics(&req("GET", "/api/debug/injection-logs", Value::Null))
        .unwrap();
    assert!(!String::from_utf8_lossy(&r_inj.body).contains(secret_cred));
    assert!(String::from_utf8_lossy(&r_inj.body).contains("[REDACTED]"));

    diag.record_usage_debug(UsageDebugRecord {
        ts: 1235,
        request_id: "r1".to_owned(),
        provider: "anth".to_owned(),
        model: "claude-1".to_owned(),
        upstream_content_type: Some("application/json".to_owned()),
        upstream_status: 200,
        body_kind: "json".to_owned(),
        body_sample: format!("Bearer {secret_cred}"),
        extracted_usage: None,
    });
    let r_usg = disp
        .dispatch_diagnostics(&req("GET", "/api/debug/usage-logs", Value::Null))
        .unwrap();
    assert!(!String::from_utf8_lossy(&r_usg.body).contains(secret_cred));

    diag.set_kiro_quota_rows(vec![
        KiroQuotaMetricRow {
            account: "o1a2b3c".to_owned(),
            used: 12.0,
            limit: 100.0,
            percent: 12.0,
            seconds_to_reset: Some(3600.0),
        },
        KiroQuotaMetricRow {
            account: "bad_acct_label".to_owned(),
            used: 1.0,
            limit: 10.0,
            percent: 10.0,
            seconds_to_reset: None,
        },
    ]);
    let r_met = disp
        .dispatch_diagnostics(&req("GET", "/api/metrics", Value::Null))
        .unwrap();
    assert_eq!(r_met.status, 200);
    assert_eq!(
        r_met.header("content-type"),
        Some("text/plain;version=0.0.4")
    );
    let met_txt = String::from_utf8_lossy(&r_met.body);
    assert!(met_txt.contains(
        "opencodex_logical_requests_total{protocol=\"messages\",result=\"completed\"} 1"
    ));
    assert!(met_txt.contains("opencodex_kiro_quota_used_credits{account=\"o1a2b3c\"} 12"));
    assert!(!met_txt.contains("bad_acct_label"));
    assert!(!met_txt.contains(secret_prompt));
    assert!(!met_txt.contains(secret_cred));

    diag.set_metrics_enabled(false);
    let r_off = disp
        .dispatch_diagnostics(&req("GET", "/api/metrics", Value::Null))
        .unwrap();
    assert_eq!(r_off.status, 404);
    assert_eq!(r_off.header("cache-control"), Some("no-store"));
}
