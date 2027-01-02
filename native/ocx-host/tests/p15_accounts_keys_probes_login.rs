use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use http_body_util::BodyExt;
use hyper::{Method, StatusCode};
use ocx_host::accounts_and_keys::callback_server::{
    CallbackBinding, CallbackConfig, CallbackServerError, start_callback_server,
};
use ocx_host::accounts_and_keys::codex_auth_routes::{
    CodexAuthState, CodexPoolAccount, CodexQuotaObservation, handle_codex_auth_route,
};
use ocx_host::accounts_and_keys::login_flow::{
    AccountCollisionError, AccountTombstoneWal, CODE_LOGIN_TTL_MS, LoginCodeError,
    LoginFlowMachine, LoginHint, LoginMode, RefreshCommitError, check_account_collision,
    generate_pkce, normalize_optional_label, parse_callback_input,
};
use ocx_host::accounts_and_keys::oauth_routes::{
    OAuthAccountEntry, OAuthRoutesState, handle_oauth_route,
};
use ocx_host::auth::principal::ManagementPrincipal;
use ocx_host::secret::SecretString;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p15-login-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn read_json_and_text(
    resp: hyper::Response<ocx_host::management::RespBody>,
) -> (StatusCode, serde_json::Value, String) {
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let val = serde_json::from_slice(&bytes).expect("json body");
    (status, val, text)
}

async fn send_raw_http_get(port: u16, path_and_query: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect callback");
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    String::from_utf8_lossy(&buf).into_owned()
}

async fn start_listening(
    cfg: &CallbackConfig,
    state: &str,
) -> ocx_host::accounts_and_keys::callback_server::CallbackServerHandle {
    match start_callback_server(cfg, state.to_owned())
        .await
        .expect("start")
    {
        CallbackBinding::Listening(h) => h,
        CallbackBinding::ManualOnly { .. } => panic!("expected listening binding"),
    }
}

#[tokio::test]
async fn callback_server_pkce_state_check_cancel_port_in_use_and_timeout() {
    let pkce = generate_pkce().expect("pkce");
    assert_eq!(pkce.verifier.len(), 128);
    assert_eq!(pkce.method, "S256");

    // Happy path + wrong-state rejection before valid callback.
    let cfg = CallbackConfig {
        preferred_port: 0,
        callback_hostname: "127.0.0.1".to_owned(),
        bind_hostname: "127.0.0.1".to_owned(),
        timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let handle = start_listening(&cfg, "state-expected-abc").await;
    let port = handle.bound_port;

    let bad = send_raw_http_get(port, "/callback?code=evil&state=wrong-state").await;
    assert!(bad.starts_with("HTTP/1.1 400"));

    let ok_http =
        send_raw_http_get(port, "/callback?code=auth-code-99&state=state-expected-abc").await;
    assert!(ok_http.starts_with("HTTP/1.1 200"));
    let receipt = handle.wait(Duration::from_secs(5)).await.expect("receipt");
    assert_eq!(receipt.code.expose_secret(), "auth-code-99");
    assert_eq!(receipt.state, "state-expected-abc");

    // Port-in-use detection with fixed redirect URI and fallback disabled vs enabled.
    let occupied = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind");
    let busy_port = occupied.local_addr().expect("addr").port();
    let busy_cfg = CallbackConfig {
        preferred_port: busy_port,
        callback_hostname: "127.0.0.1".to_owned(),
        bind_hostname: "127.0.0.1".to_owned(),
        fixed_redirect_uri: Some(format!("http://127.0.0.1:{busy_port}/callback")),
        allow_manual_paste_fallback: false,
        ..Default::default()
    };
    assert!(matches!(
        start_callback_server(&busy_cfg, "st-busy".to_owned()).await,
        Err(CallbackServerError::PortInUse { port }) if port == busy_port
    ));

    let fallback_cfg = CallbackConfig {
        allow_manual_paste_fallback: true,
        ..busy_cfg
    };
    assert!(matches!(
        start_callback_server(&fallback_cfg, "st-busy".to_owned()).await,
        Ok(CallbackBinding::ManualOnly { .. })
    ));
    drop(occupied);

    // Cancel shuts down listener cleanly.
    let cancel_handle = start_listening(&cfg, "st-cancel").await;
    cancel_handle.cancel();
    assert_eq!(
        cancel_handle
            .wait(Duration::from_secs(5))
            .await
            .unwrap_err(),
        CallbackServerError::Cancelled
    );

    // Timeout fires when no callback arrives.
    let timeout_handle = start_listening(&cfg, "st-timeout").await;
    assert_eq!(
        timeout_handle
            .wait(Duration::from_millis(50))
            .await
            .unwrap_err(),
        CallbackServerError::Timeout
    );
}

#[test]
fn login_flow_machine_paste_timeout_collision_blank_label_and_tombstone_wal() {
    // D18: blank label allowed and normalized to None; control chars / >80 chars rejected.
    assert_eq!(normalize_optional_label("").expect("blank"), None);
    assert_eq!(normalize_optional_label("   ").expect("ws"), None);
    assert_eq!(
        normalize_optional_label("  Work Account  ")
            .expect("trimmed")
            .as_deref(),
        Some("Work Account")
    );
    assert!(normalize_optional_label("bad\nlabel").is_err());
    assert!(normalize_optional_label(&"a".repeat(81)).is_err());

    // Parse URL query vs fragment, query string, and raw code#state.
    let p1 = parse_callback_input(
        "http://localhost:1455/auth/callback?code=c1&state=s1#code=c2&state=s2",
    )
    .expect("url");
    assert_eq!((p1.code.as_str(), p1.state.as_deref()), ("c1", Some("s1")));
    let p2 = parse_callback_input("code-only#state-only").expect("raw");
    assert_eq!(
        (p2.code.as_str(), p2.state.as_deref()),
        ("code-only", Some("state-only"))
    );

    // Different-account reauth rejection.
    let pool_ids = HashSet::from(["acct-A".to_owned()]);
    let collision = check_account_collision(Some("acct-A"), "acct-B", None, &pool_ids);
    assert_eq!(
        collision,
        Err(AccountCollisionError::ReauthAccountMismatch {
            expected: "acct-A".to_owned(),
            actual: "acct-B".to_owned(),
        })
    );

    // Concurrency & timeout rules.
    let now = 1_700_000_000_000i64;
    let mut machine = LoginFlowMachine::new();
    let hint = LoginHint {
        url: "https://auth.example.invalid".to_owned(),
        instructions: None,
        device_code: None,
    };
    let (f1, _, _) = machine
        .start_flow(
            "chatgpt",
            LoginMode::Callback,
            hint.clone(),
            None,
            None,
            None,
            now,
        )
        .expect("start callback");
    assert!(
        machine
            .start_flow(
                "chatgpt",
                LoginMode::Callback,
                hint.clone(),
                None,
                None,
                None,
                now
            )
            .is_err()
    );
    assert!(machine.cancel_flow("chatgpt", Some(&f1)).expect("cancel"));

    // Two concurrent code flows are allowed; expired flow yields no_pending_login.
    let (c1, _, _) = machine
        .start_flow(
            "chatgpt",
            LoginMode::Code,
            hint.clone(),
            None,
            None,
            None,
            now,
        )
        .expect("code 1");
    let (_c2, _, _) = machine
        .start_flow("chatgpt", LoginMode::Code, hint, None, None, None, now)
        .expect("code 2");
    assert_eq!(
        machine.submit_paste_code(
            "chatgpt",
            Some(&c1),
            "abc#wrong",
            now + CODE_LOGIN_TTL_MS + 1
        ),
        Err(LoginCodeError::NoPendingLogin)
    );

    // Logout-during-refresh tombstone WAL: restart recovery must NEVER resurrect logged-out account.
    let dir = make_temp_dir("wal");
    let wal_path = dir.join("accounts.wal.jsonl");
    let mut wal = AccountTombstoneWal::new();
    let g1 = wal
        .upsert_explicit_login(
            &wal_path,
            "acct-1",
            Some("u@example.com".to_owned()),
            None,
            SecretString::new("tok-initial-secret"),
            None,
            now,
        )
        .expect("login");
    let g2 = wal
        .tombstone_account(&wal_path, "acct-1", now + 10)
        .expect("logout");
    assert_eq!(g2, g1 + 1);
    let late = wal.commit_refresh(
        &wal_path,
        "acct-1",
        g1,
        SecretString::new("tok-refreshed-stale"),
        None,
        now + 20,
    );
    assert_eq!(
        late,
        Err(RefreshCommitError::TombstonedDuringRefresh {
            tombstone_generation: g2
        })
    );

    // Simulate process restart and WAL replay: acct-1 stays tombstoned.
    let mut recovered = AccountTombstoneWal::recover_from_wal(&wal_path).expect("recover");
    assert!(recovered.is_tombstoned("acct-1"));
    assert!(!recovered.is_live("acct-1"));
    assert!(matches!(
        recovered.commit_refresh(
            &wal_path,
            "acct-1",
            g1,
            SecretString::new("tok-resurrect-attempt"),
            None,
            now + 30,
        ),
        Err(RefreshCommitError::TombstonedDuringRefresh { .. })
    ));

    // Explicit re-login supersedes tombstone with g2 + 1.
    let g3 = recovered
        .upsert_explicit_login(
            &wal_path,
            "acct-1",
            Some("u@example.com".to_owned()),
            None,
            SecretString::new("tok-relogin"),
            None,
            now + 40,
        )
        .expect("relogin");
    assert_eq!(g3, g2 + 1);
    assert!(!recovered.is_tombstoned("acct-1"));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn codex_auth_and_oauth_routes_contract_parity_and_zero_token_leak() {
    let dir = make_temp_dir("routes");
    let now = 1_700_000_000_000i64;
    let sentinel_access = concat!("sk-", "SENTINEL-ACCESS-TOKEN-DO-NOT-LEAK-98765");
    let sentinel_refresh = "rt-SENTINEL-REFRESH-TOKEN-DO-NOT-LEAK-54321";

    // --- /api/codex-auth ---
    let mut codex = CodexAuthState::new(dir.join("codex.wal.jsonl"));
    codex.accounts.insert(
        "acc-1".to_owned(),
        CodexPoolAccount {
            id: "acc-1".to_owned(),
            email: Some("a@example.com".to_owned()),
            alias: None,
            is_main: false,
            paused: false,
            credits_after_limit: false,
            priority: 50,
            cooldown_until_ms: Some(now + 60_000),
            access_token: SecretString::new(sentinel_access),
            refresh_token: Some(SecretString::new(sentinel_refresh)),
            reset_credits_available: 1,
            quota_observations: vec![CodexQuotaObservation {
                observed_at_ms: now,
                five_hour_used_pct: 42.0,
                weekly_used_pct: 15.0,
            }],
        },
    );
    codex.active_account_id = Some("acc-1".to_owned());

    struct Case<'a>(
        Method,
        &'a str,
        Option<&'a str>,
        &'a [u8],
        ManagementPrincipal,
        StatusCode,
    );
    let adm = ManagementPrincipal::AdminToken;
    let gui = ManagementPrincipal::GuiSession;
    let ok = StatusCode::OK;
    let fb = StatusCode::FORBIDDEN;

    let codex_checks = [
        Case(
            Method::GET,
            "/api/codex-auth/preserve-signed-in",
            None,
            b"",
            adm,
            ok,
        ),
        Case(
            Method::PUT,
            "/api/codex-auth/preserve-signed-in",
            None,
            br#"{"preserveSignedIn":true}"#,
            adm,
            ok,
        ),
        Case(Method::GET, "/api/codex-auth/accounts", None, b"", adm, ok),
        Case(
            Method::POST,
            "/api/codex-auth/accounts/refresh",
            None,
            b"",
            gui,
            ok,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/accounts/clear-cooldown",
            None,
            br#"{"id":"acc-1"}"#,
            adm,
            ok,
        ),
        Case(
            Method::PUT,
            "/api/codex-auth/accounts/credits",
            None,
            br#"{"id":"acc-1","creditsAfterLimit":true}"#,
            adm,
            ok,
        ),
        Case(
            Method::PUT,
            "/api/codex-auth/accounts/alias",
            None,
            br#"{"id":"acc-1","alias":""}"#,
            adm,
            ok,
        ),
        Case(Method::GET, "/api/codex-auth/active", None, b"", adm, ok),
        Case(
            Method::PUT,
            "/api/codex-auth/active",
            None,
            br#"{"accountId":"acc-1"}"#,
            adm,
            ok,
        ),
        Case(
            Method::GET,
            "/api/codex-auth/quota/history",
            Some("accountId=acc-1&limit=10"),
            b"",
            adm,
            ok,
        ),
        Case(
            Method::GET,
            "/api/codex-auth/quota/pool-windows",
            None,
            b"",
            adm,
            ok,
        ),
        Case(
            Method::GET,
            "/api/codex-auth/reset-credits",
            Some("accountId=acc-1"),
            b"",
            adm,
            ok,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/reset-credits/consume",
            None,
            br#"{"accountId":"acc-1"}"#,
            adm,
            fb,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/reset-credits/consume",
            None,
            br#"{"accountId":"acc-1","operationId":"op-1"}"#,
            gui,
            ok,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/reset-credits/consume",
            None,
            br#"{"accountId":"acc-1","operationId":"op-1"}"#,
            gui,
            ok,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/login",
            None,
            br#"{"device":true}"#,
            adm,
            ok,
        ),
        Case(
            Method::GET,
            "/api/codex-auth/login-status",
            None,
            b"",
            adm,
            ok,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/login/cancel",
            None,
            b"{}",
            adm,
            ok,
        ),
        Case(
            Method::GET,
            "/api/codex-auth/low-quota-events",
            Some("limit=5"),
            b"",
            adm,
            ok,
        ),
        Case(
            Method::POST,
            "/api/codex-auth/main/reauth-device",
            None,
            b"",
            adm,
            ok,
        ),
        Case(
            Method::DELETE,
            "/api/codex-auth/accounts",
            Some("id=acc-1"),
            b"",
            adm,
            ok,
        ),
    ];

    for Case(method, path, query, body, principal, expected) in codex_checks {
        let resp = handle_codex_auth_route(&method, path, query, body, principal, &mut codex, now)
            .unwrap_or_else(|| panic!("unhandled {method} {path}"));
        let (status, _, text) = read_json_and_text(resp).await;
        assert_eq!(status, expected, "{method} {path} body={text}");
        assert!(!text.contains(sentinel_access) && !text.contains(sentinel_refresh));
    }
    assert!(codex.wal.is_tombstoned("acc-1"));

    // --- /api/oauth/* ---
    let mut oauth = OAuthRoutesState::new(dir.join("oauth.wal.jsonl"));
    oauth
        .sets
        .entry("anthropic".to_owned())
        .or_default()
        .accounts
        .insert(
            "oa-1".to_owned(),
            OAuthAccountEntry {
                id: "oa-1".to_owned(),
                email: Some("oa@example.com".to_owned()),
                alias: None,
                paused: false,
                priority: 50,
                auto_switch_threshold_override: None,
                cooldown_until_ms: Some(now + 30_000),
                needs_reauth: false,
                access_token: SecretString::new(sentinel_access),
                refresh_token: Some(SecretString::new(sentinel_refresh)),
            },
        );
    oauth.sets.get_mut("anthropic").unwrap().active_account_id = Some("oa-1".to_owned());

    let oauth_checks = [
        Case(Method::GET, "/api/oauth/providers", None, b"", adm, ok),
        Case(Method::GET, "/api/oauth/status", Some("provider=kimi-responses"), b"", adm, ok),
        Case(Method::POST, "/api/oauth/login", None, br#"{"provider":"google-antigravity"}"#, adm, fb),
        Case(Method::POST, "/api/oauth/login", None, br#"{"provider":"meta-muse"}"#, adm, fb),
        Case(Method::POST, "/api/oauth/login", None, br#"{"provider":"anthropic","mode":"code"}"#, adm, ok),
        Case(Method::POST, "/api/oauth/login/cancel", None, br#"{"provider":"anthropic"}"#, adm, ok),
        Case(Method::GET, "/api/oauth/accounts", Some("provider=anthropic"), b"", adm, ok),
        Case(Method::PUT, "/api/oauth/accounts/active", None, br#"{"provider":"anthropic","accountId":"oa-1"}"#, adm, ok),
        Case(Method::PUT, "/api/oauth/accounts/alias", None, br#"{"provider":"anthropic","accountId":"oa-1","alias":""}"#, adm, ok),
        Case(Method::PUT, "/api/oauth/accounts/priority", None, br#"{"provider":"anthropic","accountId":"oa-1","priority":10}"#, adm, ok),
        Case(Method::PUT, "/api/oauth/accounts/auto-switch", None, br#"{"provider":"anthropic","accountId":"oa-1","threshold":75}"#, adm, ok),
        Case(Method::PUT, "/api/oauth/accounts/affinity-reset", None, br#"{"provider":"anthropic"}"#, adm, ok),
        Case(Method::POST, "/api/oauth/accounts/clear-cooldown", None, br#"{"provider":"anthropic","accountId":"oa-1"}"#, adm, ok),
        Case(Method::PUT, "/api/oauth/accounts/pause", None, br#"{"provider":"anthropic","accountId":"oa-1","paused":true}"#, adm, ok),
        Case(Method::POST, "/api/oauth/accounts/import", None, concat!(r#"{"provider":"google-antigravity","acknowledgeAccountRisk":true,"document":{"accounts":[{"id":"ag-1","accessToken":""#, "sk-", r#"SENTINEL-ACCESS-TOKEN-DO-NOT-LEAK-98765"}]}}"#).as_bytes(), adm, ok),
        Case(Method::POST, "/api/oauth/accounts/probe", None, br#"{"provider":"google-antigravity"}"#, adm, ok),
        Case(Method::GET, "/api/oauth/accounts/diagnostics", None, b"", adm, ok),
        Case(Method::GET, "/api/accounts/events", None, b"", adm, ok),
        Case(Method::DELETE, "/api/oauth/accounts", Some("provider=anthropic&id=oa-1"), b"", adm, ok),
        Case(Method::POST, "/api/oauth/logout", Some("provider=google-antigravity"), b"", adm, ok),
    ];

    for Case(method, path, query, body, principal, expected) in oauth_checks {
        let resp = handle_oauth_route(&method, path, query, body, principal, &mut oauth, now)
            .unwrap_or_else(|| panic!("unhandled {method} {path}"));
        let (status, _, text) = read_json_and_text(resp).await;
        assert_eq!(status, expected, "{method} {path} body={text}");
        assert!(
            !text.contains(sentinel_access),
            "access token leaked on {method} {path}"
        );
        assert!(
            !text.contains(sentinel_refresh),
            "refresh token leaked on {method} {path}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
