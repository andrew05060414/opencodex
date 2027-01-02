//! Integration tests for P16-27b: live multi-provider model gathering,
//! partial-failure resilience, single-flight deduplication, selection preservation,
//! and all 6 `pending: models` management routes.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use ocx_host::catalog::gather::{CatalogGatherer, ProviderGatherInput, ProviderOutcomeState};
use ocx_host::catalog::provider_fetch::{
    BoxFetchFuture, ProviderFetchError, ProviderFetchRequest, ProviderFetchResult, ProviderFetcher,
};
use ocx_host::catalog::routes::{
    CatalogRouteConfig, CatalogRouteRuntime, RouteProviderEntry, dispatch_catalog_route,
};
use ocx_host::catalog::{CatalogModel, SingleFlight};

#[path = "p16_catalog_cases/gather_authority.rs"]
mod gather_authority;

struct TestHttpServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_mock_server<F, Fut>(handler: F) -> TestHttpServer
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<Full<Bytes>>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let handler = Arc::new(handler);
    #[expect(
        clippy::disallowed_methods,
        reason = "TestHttpServer owns and aborts this test listener task on drop"
    )]
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&handler);
            #[expect(
                clippy::disallowed_methods,
                reason = "TestHttpServer test connection task terminates with listener"
            )]
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let h = Arc::clone(&h);
                    async move { Ok::<_, Infallible>(h(req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    TestHttpServer { addr, task }
}

async fn read_json_body(resp: Response<ocx_host::management::RespBody>) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).expect("valid JSON response");
    (status, json)
}

#[tokio::test]
async fn partial_failure_resilience_returns_healthy_providers_and_preserves_degraded_fallbacks() {
    let ok_server = start_mock_server(|_req| async {
        let body = json!({
            "data": [
                { "id": "claude-sonnet-4", "owned_by": "anthropic", "context_window": 200000 },
                { "id": "claude-haiku-4", "owned_by": "anthropic" }
            ]
        });
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    })
    .await;

    let err_server = start_mock_server(|_req| async {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Full::new(Bytes::from("upstream boom")))
            .unwrap()
    })
    .await;

    let slow_server = start_mock_server(|_req| async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Response::builder()
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from(r#"{"data":[]}"#)))
            .unwrap()
    })
    .await;

    let malformed_server = start_mock_server(|_req| async {
        Response::builder()
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from("{not-valid-json")))
            .unwrap()
    })
    .await;

    let mut healthy = ProviderGatherInput::new(
        "anthropic",
        "anthropic",
        format!("http://{}/v1", ok_server.addr),
    );
    healthy.allow_private_network = true;

    let mut failing = ProviderGatherInput::new(
        "broken",
        "openai-responses",
        format!("http://{}/v1", err_server.addr),
    );
    failing.allow_private_network = true;
    failing.selected_models = vec!["kept-selected-1".to_owned()];

    let mut timed_out = ProviderGatherInput::new(
        "slow",
        "openai-responses",
        format!("http://{}/v1", slow_server.addr),
    );
    timed_out.allow_private_network = true;
    timed_out.timeout_ms = 200;
    timed_out.configured_models = vec!["slow-fallback".to_owned()];

    let mut bad_json = ProviderGatherInput::new(
        "malformed",
        "openai-responses",
        format!("http://{}/v1", malformed_server.addr),
    );
    bad_json.allow_private_network = true;
    bad_json.selected_models = vec!["malformed-kept".to_owned()];

    let gatherer = CatalogGatherer::with_http_fetcher();
    let cancel = CancellationToken::new();
    let result = gatherer
        .gather_routed_models(&[healthy, failing, timed_out, bad_json], &cancel)
        .await
        .expect("gather completes despite partial failures");

    assert!(!result.all_providers_degraded);
    let ids: Vec<String> = result
        .models
        .iter()
        .map(|m| format!("{}/{}", m.provider, m.id))
        .collect();
    assert!(ids.contains(&"anthropic/claude-sonnet-4".to_owned()));
    assert!(ids.contains(&"anthropic/claude-haiku-4".to_owned()));
    assert!(ids.contains(&"broken/kept-selected-1".to_owned()));
    assert!(ids.contains(&"slow/slow-fallback".to_owned()));
    assert!(ids.contains(&"malformed/malformed-kept".to_owned()));

    let outcome_of = |name: &str| {
        result
            .provider_outcomes
            .iter()
            .find(|o| o.provider == name)
            .expect("outcome present")
            .state
    };
    assert_eq!(outcome_of("anthropic"), ProviderOutcomeState::Authoritative);
    assert_eq!(outcome_of("broken"), ProviderOutcomeState::Degraded);
    assert_eq!(outcome_of("slow"), ProviderOutcomeState::Degraded);
    assert_eq!(outcome_of("malformed"), ProviderOutcomeState::Degraded);
}

#[tokio::test]
async fn single_flight_deduplicates_sixteen_concurrent_callers_into_one_probe() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let server = start_mock_server(move |_req| {
        let hits = Arc::clone(&hits_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(80)).await;
            let body = json!({ "data": [{ "id": "gpt-5" }, { "id": "gpt-5-mini" }] });
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body.to_string())))
                .unwrap()
        }
    })
    .await;

    let mut prov = ProviderGatherInput::new(
        "openrouter",
        "openai-responses",
        format!("http://{}/v1", server.addr),
    );
    prov.allow_private_network = true;

    let gatherer = Arc::new(CatalogGatherer::with_http_fetcher());
    let cancel = CancellationToken::new();
    let mut handles = Vec::new();
    for _ in 0..16 {
        let g = Arc::clone(&gatherer);
        let p = vec![prov.clone()];
        let c = cancel.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "Test spawns 16 concurrent callers and awaits every handle before return"
        )]
        let h = tokio::spawn(async move { g.gather_routed_models(&p, &c).await.expect("gather") });
        handles.push(h);
    }

    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.expect("join"));
    }

    assert_eq!(hits.load(Ordering::SeqCst), 1, "expected 1 upstream probe");
    assert_eq!(results.len(), 16);
    for res in &results {
        assert_eq!(res.models.len(), 2);
    }
    let metrics = gatherer.single_flight_metrics();
    assert_eq!(metrics.leader_executions, 1);
    assert_eq!(metrics.coalesced_waiters, 15);
}

#[tokio::test]
async fn single_flight_leader_cancellation_elects_waiting_follower() {
    let sf: Arc<SingleFlight<String, usize>> = Arc::new(SingleFlight::new(4));
    let started = Arc::new(Notify::new());
    let attempts = Arc::new(AtomicUsize::new(0));

    let sf_leader = Arc::clone(&sf);
    let started_leader = Arc::clone(&started);
    let attempts_leader = Arc::clone(&attempts);
    let mut leader_fut = Box::pin(async move {
        sf_leader
            .run("k1".to_owned(), || {
                let s = Arc::clone(&started_leader);
                let a = Arc::clone(&attempts_leader);
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    s.notify_one();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    1usize
                }
            })
            .await
    });

    // Poll leader once until it enters `make_work`.
    tokio::select! {
        _ = &mut leader_fut => panic!("leader should not finish"),
        _ = started.notified() => {}
    }

    let sf_follower = Arc::clone(&sf);
    let attempts_follower = Arc::clone(&attempts);
    #[expect(
        clippy::disallowed_methods,
        reason = "Test spawns follower and awaits it before returning"
    )]
    let follower_handle = tokio::spawn(async move {
        sf_follower
            .run("k1".to_owned(), || {
                let a = Arc::clone(&attempts_follower);
                async move {
                    let n = a.fetch_add(1, Ordering::SeqCst) + 1;
                    n * 10
                }
            })
            .await
            .expect("follower completes after failover")
    });

    tokio::time::sleep(Duration::from_millis(25)).await;
    drop(leader_fut);

    let (val, shared) = follower_handle.await.expect("follower joined");
    assert_eq!(val, 20);
    assert!(!shared);
    assert_eq!(sf.metrics().leader_failovers, 1);
}

struct AlwaysFailFetcher;
impl ProviderFetcher for AlwaysFailFetcher {
    fn fetch_models<'a>(
        &'a self,
        _request: &'a ProviderFetchRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFetchFuture<'a> {
        Box::pin(async { Err(ProviderFetchError::Network("all down".to_owned())) })
    }
}

#[tokio::test]
async fn total_upstream_outage_never_clobbers_user_selected_models() {
    let gatherer = CatalogGatherer::new(Arc::new(AlwaysFailFetcher));
    let mut p1 = ProviderGatherInput::new("anthropic", "anthropic", "https://api.anthropic.com/v1");
    p1.selected_models = vec!["claude-opus-4-6".to_owned(), "claude-sonnet-4-6".to_owned()];

    let mut p2 =
        ProviderGatherInput::new("openrouter", "openai-chat", "https://openrouter.ai/api/v1");
    p2.selected_models = vec!["openai/gpt-5".to_owned()];
    p2.configured_models = vec!["deepseek/deepseek-v4".to_owned()];

    let cancel = CancellationToken::new();
    let result = gatherer
        .gather_routed_models(&[p1, p2], &cancel)
        .await
        .expect("gather completes");

    assert!(result.all_providers_degraded);
    let ids: Vec<String> = result
        .models
        .iter()
        .map(|m| format!("{}/{}", m.provider, m.id))
        .collect();
    assert_eq!(
        ids,
        vec![
            "anthropic/claude-opus-4-6",
            "anthropic/claude-sonnet-4-6",
            "openrouter/deepseek/deepseek-v4",
            "openrouter/openai/gpt-5",
        ]
    );
}

struct StaticMockFetcher {
    models_by_provider: BTreeMap<String, Vec<CatalogModel>>,
}

impl ProviderFetcher for StaticMockFetcher {
    fn fetch_models<'a>(
        &'a self,
        request: &'a ProviderFetchRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFetchFuture<'a> {
        let rows = self
            .models_by_provider
            .get(&request.provider_name)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move {
            let raw_count = rows.len();
            Ok(ProviderFetchResult {
                models: rows,
                raw_count,
                skipped_invalid_rows: 0,
            })
        })
    }
}

#[tokio::test]
async fn six_pending_model_management_routes_enforce_contracts() {
    let mut map = BTreeMap::new();
    map.insert(
        "openrouter".to_owned(),
        vec![
            CatalogModel::minimal("openrouter", "anthropic/claude-sonnet-4-6"),
            CatalogModel::minimal("openrouter", "openai/gpt-5"),
            CatalogModel::minimal("openrouter", "legacy/old-model-1"),
            CatalogModel::minimal("openrouter", "jev-router-v1"),
        ],
    );
    map.insert(
        "anthropic".to_owned(),
        vec![CatalogModel::minimal("anthropic", "legacy-unmatched-only")],
    );

    let fetcher = Arc::new(StaticMockFetcher {
        models_by_provider: map,
    });
    let gatherer = Arc::new(CatalogGatherer::new(fetcher));

    let temp_home = std::env::temp_dir().join(format!("ocx-p16-routes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_home);
    std::fs::create_dir_all(temp_home.join("agents")).unwrap();
    std::fs::write(
        temp_home.join("agents/auditor.toml"),
        "model = \"openai/gpt-5\"\nmodel_reasoning_effort = \"high\"\ndescription = \"Security architecture release audit\"\n",
    )
    .unwrap();

    let mut providers = BTreeMap::new();
    let mut or_gather =
        ProviderGatherInput::new("openrouter", "openai-chat", "https://openrouter.ai/api/v1");
    or_gather.selected_models = vec!["legacy/old-model-1".to_owned()];
    providers.insert(
        "openrouter".to_owned(),
        RouteProviderEntry {
            gather: or_gather,
            default_model: None,
            new_model_policy: None,
            model_preset: None,
            initial_model_selection_pending: false,
        },
    );
    let mut ant_gather =
        ProviderGatherInput::new("anthropic", "anthropic", "https://api.anthropic.com/v1");
    ant_gather.selected_models = vec!["user-pinned-model".to_owned()];
    providers.insert(
        "anthropic".to_owned(),
        RouteProviderEntry {
            gather: ant_gather,
            default_model: None,
            new_model_policy: None,
            model_preset: None,
            initial_model_selection_pending: false,
        },
    );
    let mut static_gather =
        ProviderGatherInput::new("static-prov", "openai-chat", "https://example.test/v1");
    static_gather.live_models = false;
    providers.insert(
        "static-prov".to_owned(),
        RouteProviderEntry {
            gather: static_gather,
            default_model: None,
            new_model_policy: None,
            model_preset: None,
            initial_model_selection_pending: false,
        },
    );
    let mut jev_gather = ProviderGatherInput::new(
        "custom-dec",
        "jev-decision",
        "https://ai-gateway.vercel.sh/v1/decisions",
    );
    jev_gather.live_models = false;
    providers.insert(
        "custom-dec".to_owned(),
        RouteProviderEntry {
            gather: jev_gather,
            default_model: Some("dec-1".to_owned()),
            new_model_policy: None,
            model_preset: None,
            initial_model_selection_pending: false,
        },
    );

    let runtime = CatalogRouteRuntime::new(
        gatherer,
        CatalogRouteConfig {
            providers,
            default_codex_model: Some("openai/gpt-5".to_owned()),
            codex_home: Some(temp_home.clone()),
            lazycodex_detected: true,
            ..CatalogRouteConfig::default()
        },
    );
    let cancel = CancellationToken::new();

    // 1. PUT /api/model-discovery
    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::PUT,
            "/api/model-discovery",
            None,
            br#"{"policy":"off"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["policy"], "off");
    assert_eq!(j["baselineBootstrapped"], true);

    let (st_bad, _) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::PUT,
            "/api/model-discovery",
            None,
            br#"{"policy":"invalid"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    // 2. POST /api/model-discovery/refresh
    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::POST,
            "/api/model-discovery/refresh",
            None,
            br#"{"provider":"static-prov"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["ok"], false);
    assert_eq!(j["reason"], "static_catalog");

    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::POST,
            "/api/model-discovery/refresh",
            None,
            br#"{"provider":"openrouter"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["ok"], true);
    assert_eq!(j["liveModelCount"], 4);

    // 3. PUT /api/model-presets (curated match + preset-empty fallback preserving user selection)
    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::PUT,
            "/api/model-presets",
            None,
            br#"{"provider":"openrouter","mode":"preset"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["mode"], "preset");
    assert_eq!(
        j["selected"],
        json!(["anthropic/claude-sonnet-4-6", "openai/gpt-5"])
    );

    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::PUT,
            "/api/model-presets",
            None,
            br#"{"provider":"anthropic","mode":"preset"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["mode"], "all");
    assert_eq!(j["fallback"], "preset-empty");
    assert_eq!(j["selected"], json!(["user-pinned-model"]));

    // 4. GET /api/combos/decision-discovery
    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::GET,
            "/api/combos/decision-discovery",
            None,
            b"",
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["configured"][0]["id"], "custom-dec");
    assert_eq!(j["configured"][0]["usable"], true);
    assert_eq!(j["discovered"][0]["model"], "jev-router-v1");
    assert_eq!(
        j["discovered"][0]["endpoint"],
        "https://openrouter.ai/api/v1/systemone"
    );

    // 5. POST /api/injection-model/suggest (including model: null 400 + 6-field capability + per-candidate tiers)
    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::POST,
            "/api/injection-model/suggest",
            None,
            br#"{"work":"Perform security architecture review","model":null}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "invalid_model");

    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::POST,
            "/api/injection-model/suggest",
            None,
            br#"{"work":"Perform security architecture review"}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["proposal"]["tier"], "frontier");
    assert_eq!(j["proposal"]["status"], "proposed");
    assert!(j["capability"].get("url").is_some());
    assert!(j["capability"].get("license").is_some());
    assert!(j["capability"].get("publishedAt").is_some());
    assert!(j["capability"].get("error").is_some());

    // 6. POST /api/codex-agent-roles/auto-assign (bounded no-follow TOML parsing)
    let (st, j) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::POST,
            "/api/codex-agent-roles/auto-assign",
            None,
            br#"{}"#,
            &cancel,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["proposals"][0]["role"], "auditor");
    assert_eq!(j["proposals"][0]["model"], "openai/gpt-5");
    assert_eq!(j["proposals"][0]["effort"], "high");
    assert_eq!(j["proposals"][0]["tier"], "frontier");
    assert!(j["capability"].get("publishedAt").is_some());

    // Unconditional IMDS / metadata SSRF protection holds even with allow_private_network = true.
    let fetcher = ocx_host::catalog::provider_fetch::HttpProviderFetcher::new();
    for blocked_url in [
        "http://169.254.169.254/latest/meta-data",
        "http://metadata.google.internal/computeMetadata/v1",
        "http://100.100.100.200/latest/meta-data",
        "http://[fd00:ec2::254]/latest/meta-data",
        "http://0.0.0.0:8080/v1",
    ] {
        let mut req = ProviderFetchRequest::new("imds", "openai", blocked_url);
        req.allow_private_network = true;
        let err = fetcher.fetch_models(&req, &cancel).await.unwrap_err();
        assert!(
            matches!(err, ProviderFetchError::Blocked(_)),
            "expected Blocked for {blocked_url}, got {err:?}"
        );
    }

    // All-invalid rows with skip_invalid_rows=true must fail instead of returning empty; duplicates deduped.
    let invalid_err = ocx_host::catalog::payload_parse::parse_models_payload(
        "prov",
        br#"{"data":[{"id":""},{"not_id":"x"}]}"#,
        100,
        true,
    );
    assert!(invalid_err.is_err());
    let deduped = ocx_host::catalog::payload_parse::parse_models_payload(
        "prov",
        br#"{"data":[{"id":"gpt-5"},{"id":"gpt-5"},{"id":"claude-4"}]}"#,
        100,
        true,
    )
    .unwrap();
    assert_eq!(deduped.models.len(), 2);

    // Cancelled POST /api/model-discovery/refresh on a previously-healthy provider must fail closed (503).
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let (st, _) = read_json_body(
        dispatch_catalog_route(
            &runtime,
            &Method::POST,
            "/api/model-discovery/refresh",
            None,
            br#"{"provider":"openrouter"}"#,
            &cancelled,
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

    let _ = std::fs::remove_dir_all(&temp_home);
}

#[tokio::test]
async fn cold_concurrent_two_provider_gather_populates_both_caches_and_statuses() {
    struct YieldingTwoProviderFetcher;
    impl ProviderFetcher for YieldingTwoProviderFetcher {
        fn fetch_models<'a>(
            &'a self,
            request: &'a ProviderFetchRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFetchFuture<'a> {
            let prov = request.provider_name.clone();
            Box::pin(async move {
                if prov == "prov-b" {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Ok(ProviderFetchResult {
                    models: vec![CatalogModel::minimal(&prov, format!("{prov}-model-1"))],
                    raw_count: 1,
                    skipped_invalid_rows: 0,
                })
            })
        }
    }

    let gatherer = CatalogGatherer::new(Arc::new(YieldingTwoProviderFetcher));
    let providers = vec![
        ProviderGatherInput::new("prov-a", "openai-chat", "https://a.example.test/v1"),
        ProviderGatherInput::new("prov-b", "openai-chat", "https://b.example.test/v1"),
    ];
    let cancel = CancellationToken::new();
    let res = gatherer
        .gather_routed_models(&providers, &cancel)
        .await
        .unwrap();
    assert_eq!(res.models.len(), 2);
    assert_eq!(
        gatherer.cache().discovery_status("prov-a"),
        Some(ocx_host::catalog::CatalogDiscoveryStatus::Ok)
    );
    assert_eq!(
        gatherer.cache().discovery_status("prov-b"),
        Some(ocx_host::catalog::CatalogDiscoveryStatus::Ok)
    );
    assert_eq!(gatherer.cache().live_model_count("prov-a"), Some(1));
    assert_eq!(gatherer.cache().live_model_count("prov-b"), Some(1));
    assert!(gatherer.cache().get_stale("prov-a").is_some());
    assert!(gatherer.cache().get_stale("prov-b").is_some());
}
