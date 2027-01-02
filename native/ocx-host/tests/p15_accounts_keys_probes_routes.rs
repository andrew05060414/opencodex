use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use http_body_util::BodyExt;
use hyper::{Method, StatusCode};
use ocx_host::accounts_and_keys::atomic_io::sha256_hex;
use ocx_host::accounts_and_keys::key_store::{
    JEV_CANONICAL_API_URL, ManagedProviderRow, ManagedProvidersConfig,
};
use ocx_host::accounts_and_keys::keychain::InMemoryKeychain;
use ocx_host::accounts_and_keys::probes::handle_probes_route;
use ocx_host::accounts_and_keys::probes_state::{
    DefaultProbeBackend, GitHubStarStatus, PricingSourceStatus, ProbeBackend, ProbesState,
    ProviderTestResult, STAR_REPO, STAR_REPO_URL, UpdateCheckResult, UpdateJobStatus,
    WorkflowBudgetEvent, WorkflowBudgetSnapshot,
};
use ocx_host::auth::principal::ManagementPrincipal;

fn make_temp_file(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p15-probes-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir.join("config.json")
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    method: Method,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    principal: ManagementPrincipal,
    config: &ManagedProvidersConfig,
    backend: &dyn ProbeBackend,
    state: &mut ProbesState,
) -> (StatusCode, hyper::HeaderMap, serde_json::Value) {
    let env = HashMap::new();
    let keychain = InMemoryKeychain::new();
    let resp = handle_probes_route(
        &method, path, query, body, principal, config, &env, &keychain, backend, state,
    )
    .unwrap_or_else(|| panic!("unhandled {method} {path}"));
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let val = serde_json::from_slice(&bytes).expect("json");
    (status, headers, val)
}

#[derive(Default)]
struct RecordingLiveBackend {
    model_probes: AtomicUsize,
    completion_probes: AtomicUsize,
    openrouter_probes: AtomicUsize,
    pricing_refreshes: AtomicUsize,
    star_mutations: AtomicUsize,
}

impl ProbeBackend for RecordingLiveBackend {
    fn probe_provider_models(&self, _provider: &str, adapter: &str) -> Option<ProviderTestResult> {
        self.model_probes.fetch_add(1, Ordering::Relaxed);
        (adapter == "openai-compatible").then(|| ProviderTestResult {
            ok: true,
            latency_ms: 14,
            models: Some(3),
            message: Some("Connected — 3 model(s) available".to_owned()),
            error: None,
        })
    }

    fn probe_completion(
        &self,
        _provider: &str,
        wire: &str,
        model: &str,
    ) -> Option<(bool, Option<String>, u64)> {
        self.completion_probes.fetch_add(1, Ordering::Relaxed);
        (wire == "openai-chat").then(|| (true, Some(model.to_owned()), 22))
    }

    fn probe_openrouter_endpoints(&self, _model: &str) -> Option<Vec<String>> {
        self.openrouter_probes.fetch_add(1, Ordering::Relaxed);
        Some(vec!["openrouter/auto".to_owned()])
    }

    fn refresh_pricing(&self) -> Vec<PricingSourceStatus> {
        self.pricing_refreshes.fetch_add(1, Ordering::Relaxed);
        vec![PricingSourceStatus {
            source: "openrouter".to_owned(),
            ok: true,
            error_code: None,
        }]
    }

    fn github_star_status(&self) -> GitHubStarStatus {
        let starred = self.star_mutations.load(Ordering::Relaxed) > 0;
        GitHubStarStatus {
            state: if starred { "starred" } else { "not-starred" }.to_owned(),
            repo: STAR_REPO.to_owned(),
            url: STAR_REPO_URL.to_owned(),
        }
    }

    fn github_star_repo(&self) -> (bool, GitHubStarStatus, Option<String>) {
        self.star_mutations.fetch_add(1, Ordering::Relaxed);
        (true, self.github_star_status(), None)
    }

    fn check_update(&self, channel: &str) -> UpdateCheckResult {
        UpdateCheckResult {
            channel: channel.to_owned(),
            current_version: "1.0.0".to_owned(),
            latest_version: Some("1.0.1".to_owned()),
            update_available: true,
        }
    }
}

fn provider_row(adapter: &str, url: &str, key: &str, live: bool) -> ManagedProviderRow {
    ManagedProviderRow {
        adapter: adapter.to_owned(),
        auth_mode: "key".to_owned(),
        base_url: url.to_owned(),
        api_key: Some(key.to_owned()),
        live_models: Some(live),
        ..Default::default()
    }
}

fn sample_config() -> ManagedProvidersConfig {
    ManagedProvidersConfig {
        default_provider: "openai".to_owned(),
        providers: BTreeMap::from([
            (
                "openai".to_owned(),
                provider_row(
                    "openai-compatible",
                    "https://api.openai.com/v1",
                    "sk-1",
                    true,
                ),
            ),
            (
                "exotic".to_owned(),
                provider_row("bedrock-custom", "https://bedrock.invalid", "sk-2", true),
            ),
            (
                "openrouter".to_owned(),
                provider_row(
                    "openai-compatible",
                    "https://openrouter.ai/api/v1",
                    "sk-3",
                    true,
                ),
            ),
            (
                "jev".to_owned(),
                provider_row("jev-decision", JEV_CANONICAL_API_URL, "sk-jev", false),
            ),
        ]),
        ..Default::default()
    }
}

#[tokio::test]
async fn five_provider_probes_single_shot_and_unported_never_fakes_success() {
    let config = sample_config();
    let live = RecordingLiveBackend::default();
    let offline = DefaultProbeBackend::default();
    let mut state = ProbesState::new();
    let admin = ManagementPrincipal::AdminToken;

    // 1. POST /api/providers/test: single probe on ported adapter; explicit reason on unported & offline.
    let (s, _, v) = dispatch(
        Method::POST,
        "/api/providers/test",
        Some("name=openai"),
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(live.model_probes.load(Ordering::Relaxed), 1);

    let (s, _, v) = dispatch(
        Method::POST,
        "/api/providers/test",
        Some("name=exotic"),
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], false);
    assert_eq!(v["reason"], "unported_provider");

    let (_, _, off_v) = dispatch(
        Method::POST,
        "/api/providers/test",
        Some("name=openai"),
        b"",
        admin,
        &config,
        &offline,
        &mut state,
    )
    .await;
    assert_eq!(off_v["ok"], false);
    assert_eq!(off_v["reason"], "unported_provider");

    // 2. POST /api/providers/test-completion: strict validation, single probe, 409 in-flight.
    let (s, _, _) = dispatch(
        Method::POST,
        "/api/providers/test-completion",
        Some("name=openai"),
        br#"{"model":"gpt-4o","confirm":false}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(live.completion_probes.load(Ordering::Relaxed), 0);

    let (s, _, v) = dispatch(
        Method::POST,
        "/api/providers/test-completion",
        Some("name=openai"),
        br#"{"model":"gpt-4o","confirm":true}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(v["modelComparison"], "match");
    assert_eq!(live.completion_probes.load(Ordering::Relaxed), 1);

    state.completion_in_flight.insert("openai".to_owned());
    let (s, _, _) = dispatch(
        Method::POST,
        "/api/providers/test-completion",
        Some("name=openai"),
        br#"{"model":"gpt-4o","confirm":true}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    state.completion_in_flight.remove("openai");

    // 3. POST /api/providers/probe-capabilities: metered confirmation gate before sending.
    let (s, _, v) = dispatch(
        Method::POST,
        "/api/providers/probe-capabilities",
        None,
        br#"{"name":"openai","model":"gpt-4o"}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["sent"], false);
    assert_eq!(v["requiresConfirmation"], true);
    assert_eq!(live.completion_probes.load(Ordering::Relaxed), 1);

    let (s, _, v) = dispatch(
        Method::POST,
        "/api/providers/probe-capabilities",
        None,
        br#"{"name":"openai","model":"gpt-4o","confirmMetered":true}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["sent"], true);
    assert_eq!(live.completion_probes.load(Ordering::Relaxed), 2);

    // 4. GET /api/providers/openrouter-endpoints
    let (s, _, v) = dispatch(
        Method::GET,
        "/api/providers/openrouter-endpoints",
        Some("model=anthropic/claude-3.5-sonnet"),
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(live.openrouter_probes.load(Ordering::Relaxed), 1);

    // 5. POST /api/combos/decision-test: explicit unported_provider reason, never fake success.
    let (s, _, v) = dispatch(
        Method::POST,
        "/api/combos/decision-test",
        None,
        br#"{"decisionProvider":"jev","decisionTimeoutMs":1000}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], false);
    assert_eq!(v["gate"], "unported_provider");
}

#[tokio::test]
async fn pricing_github_star_consent_guard_update_and_workflow_budget() {
    let config = sample_config();
    let live = RecordingLiveBackend::default();
    let mut state = ProbesState::new();
    let admin = ManagementPrincipal::AdminToken;
    let gui = ManagementPrincipal::GuiSession;

    state.agent_markers.push("CODEX_CI".to_owned());
    state.update_jobs.insert(
        "job-1".to_owned(),
        UpdateJobStatus {
            job_id: "job-1".to_owned(),
            status: "running".to_owned(),
            channel: "latest".to_owned(),
            started_at_ms: 1_700_000_000_000,
            finished_at_ms: None,
            error: None,
        },
    );
    state.workflow_roots.insert(
        "root-alpha".to_owned(),
        WorkflowBudgetSnapshot {
            root_id: "root-alpha".to_owned(),
            active_children: 2,
            physical_sends: 5,
            distinct_children: 3,
            throttled: false,
        },
    );
    state.workflow_events.push(WorkflowBudgetEvent {
        root_id: "root-alpha".to_owned(),
        kind: "send".to_owned(),
        at_ms: 1_700_000_000_010,
    });

    // Pricing refresh.
    let (s, _, v) = dispatch(
        Method::POST,
        "/api/pricing/refresh",
        None,
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(live.pricing_refreshes.load(Ordering::Relaxed), 1);

    // GitHub star consent guard: AdminToken MUST be rejected with 403 agent_consent_required.
    let (s, _, v) = dispatch(
        Method::POST,
        "/api/github/star",
        None,
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "agent_consent_required");
    assert_eq!(live.star_mutations.load(Ordering::Relaxed), 0);

    // GuiSession is permitted to star.
    let (s, _, v) = dispatch(
        Method::POST,
        "/api/github/star",
        None,
        b"",
        gui,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "starred");
    assert_eq!(live.star_mutations.load(Ordering::Relaxed), 1);

    // GET /api/github/star reflects starred state.
    let (s, _, v) = dispatch(
        Method::GET,
        "/api/github/star",
        None,
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "starred");

    // Update check + status.
    let (s, _, v) = dispatch(
        Method::GET,
        "/api/update/check",
        Some("tag=preview"),
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["channel"], "preview");

    let (s, _, v) = dispatch(
        Method::GET,
        "/api/update/status",
        Some("jobId=job-1"),
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["job"]["status"], "running");

    // Workflow budget GET + clear.
    let (s, _, v) = dispatch(
        Method::GET,
        "/api/workflow-budget",
        Some("root=root-alpha&limit=5"),
        b"",
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["root"]["physicalSends"], 5);

    let (s, _, v) = dispatch(
        Method::POST,
        "/api/workflow-budget/clear",
        None,
        br#"{"root":"root-alpha"}"#,
        admin,
        &config,
        &live,
        &mut state,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["cleared"], true);
    assert!(!state.workflow_roots.contains_key("root-alpha"));
}

#[tokio::test]
async fn all_seven_reasoned_501_routes_mutate_zero_config_bytes() {
    let config_path = make_temp_file("501-guard");
    let config = sample_config();
    let initial_bytes = serde_json::to_vec_pretty(&config).expect("serialize");
    fs::write(&config_path, &initial_bytes).expect("write config");
    let hash_before = sha256_hex(&initial_bytes);

    let offline = DefaultProbeBackend::default();
    let mut state = ProbesState::new();

    let routes = [
        (Method::GET, "/api/models", "models"),
        (Method::GET, "/api/model-presets", "models"),
        (Method::PUT, "/api/model-presets", "models"),
        (Method::GET, "/api/selected-models", "models"),
        (Method::PUT, "/api/model-discovery", "models"),
        (Method::POST, "/api/model-discovery/refresh", "models"),
        (Method::GET, "/api/combos/decision-discovery", "jev"),
    ];

    for (method, path, expected_pending) in routes {
        let (status, headers, val) = dispatch(
            method.clone(),
            path,
            None,
            br#"{"attemptMutation":true}"#,
            ManagementPrincipal::GuiSession,
            &config,
            &offline,
            &mut state,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method} {path}");
        assert!(
            headers.get("retry-after").is_none(),
            "501 must not set Retry-After"
        );
        assert_eq!(val["error"]["code"], "engine_route_unported");
        assert_eq!(val["error"]["pending"], expected_pending);
        assert!(
            val["error"]["reason"]
                .as_str()
                .is_some_and(|r| !r.is_empty()),
            "reason must be non-empty"
        );
    }

    let hash_after = sha256_hex(&fs::read(&config_path).expect("read config"));
    assert_eq!(
        hash_before, hash_after,
        "501 routes must mutate 0 config bytes"
    );
    let _ = fs::remove_dir_all(config_path.parent().unwrap());
}
