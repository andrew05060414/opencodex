use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::{Method, StatusCode};
use ocx_host::accounts_and_keys::callback_server::{
    CallbackBinding, CallbackConfig, start_callback_server,
};
use ocx_host::accounts_and_keys::key_failover::{
    ApiKeyFailoverStore, CooldownReason, KeySelectionError,
};
use ocx_host::accounts_and_keys::key_store::{
    ApiKeyPoolEntry, ManagedProviderRow, ManagedProvidersConfig, ProviderKeyStoreKind,
    resolve_jev_api_key, single_key_store_kind, store_provider_key_in_keychain,
};
use ocx_host::accounts_and_keys::keychain::{InMemoryKeychain, KeychainBackend};
use ocx_host::accounts_and_keys::native_profiles::NativeProfileManager;
use ocx_host::accounts_and_keys::probes::handle_probes_route;
use ocx_host::accounts_and_keys::probes_state::{DefaultProbeBackend, ProbesState};
use ocx_host::accounts_and_keys::provider_delete::{
    InMemoryOAuthSlotReleaser, ProviderDeleteError, delete_provider_crash_safe,
};
use ocx_host::auth::principal::ManagementPrincipal;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p15-reg-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

async fn send_get(port: u16, path_and_query: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn callback_server_stress_no_cancel_race_csrf_error_blocked_and_no_hol_blocking() {
    let cfg = CallbackConfig {
        preferred_port: 0,
        callback_hostname: "127.0.0.1".to_owned(),
        bind_hostname: "127.0.0.1".to_owned(),
        timeout: Duration::from_secs(5),
        ..Default::default()
    };

    for i in 0..20 {
        let state = format!("state-stress-{i}");
        let CallbackBinding::Listening(handle) = start_callback_server(&cfg, state.clone())
            .await
            .expect("start")
        else {
            panic!("expected listening");
        };
        let port = handle.bound_port;
        let _idle_socket = TcpStream::connect(("127.0.0.1", port)).await.expect("idle");

        // Unauthenticated CSRF ?error=access_denied without matching state must NOT kill flow.
        assert!(
            send_get(port, "/callback?error=access_denied")
                .await
                .starts_with("HTTP/1.1 400")
        );
        assert!(
            send_get(port, "/callback?error=access_denied&state=wrong")
                .await
                .starts_with("HTTP/1.1 400")
        );

        let started = Instant::now();
        let ok = send_get(port, &format!("/callback?code=code-{i}&state={state}")).await;
        assert!(ok.starts_with("HTTP/1.1 200"));
        assert!(ok.contains("Login complete"), "HTML truncated: {ok}");
        let receipt = handle.wait(Duration::from_secs(5)).await.expect("receipt");
        assert_eq!(receipt.code.expose_secret(), format!("code-{i}"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown hung on idle preconnect socket: {:?}",
            started.elapsed()
        );
    }

    // Early Drop of CallbackServerHandle cancels listener cleanly without leaking the port.
    let CallbackBinding::Listening(drop_handle) =
        start_callback_server(&cfg, "drop-test".to_owned())
            .await
            .expect("start")
    else {
        panic!("expected listening");
    };
    drop(drop_handle);
}

#[test]
fn jev_self_hosted_blocks_whitespace_smuggling_and_gcp_sa_markers() {
    let keychain = InMemoryKeychain::new();
    keychain
        .set_password("jev/k1", "sk-hosted-jev-secret")
        .expect("set");
    let env = HashMap::from([
        ("JEV_API_KEY".to_owned(), "sk-env-jev".to_owned()),
        ("TYPESAFE_API_KEY".to_owned(), "sk-env-ts".to_owned()),
    ]);

    for bad_key in [
        " $JEV_API_KEY",
        " ${TYPESAFE_API_KEY} ",
        " keychain:jev/k1",
        "gcp-sa:jev/k1",
        " gcp-sa:jev/k1 ",
    ] {
        let config = ManagedProvidersConfig {
            providers: BTreeMap::from([(
                "my-jev".to_owned(),
                ManagedProviderRow {
                    adapter: "jev-decision".to_owned(),
                    auth_mode: "key".to_owned(),
                    base_url: "https://self-hosted.example.invalid/v1".to_owned(),
                    api_key: Some(bad_key.to_owned()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        assert!(
            resolve_jev_api_key(&config, "my-jev", &env, &keychain).is_err(),
            "expected isolation rejection for {bad_key:?}"
        );
    }
}

#[test]
fn cross_process_cooldown_clear_raises_epoch_above_disk_without_resurrection() {
    let dir = make_temp_dir("epoch");
    let now = 1_700_000_000_000i64;
    let env = HashMap::new();
    let keychain = InMemoryKeychain::new();
    let provider = ManagedProviderRow {
        adapter: "openai-compatible".to_owned(),
        auth_mode: "key".to_owned(),
        base_url: "https://api.example.invalid/v1".to_owned(),
        api_key: Some("sk-inline-1".to_owned()),
        api_key_pool: vec![ApiKeyPoolEntry {
            id: "k1".to_owned(),
            key: "sk-inline-1".to_owned(),
            label: None,
            disabled: false,
            pause_revision: None,
            pause_details: None,
        }],
        ..Default::default()
    };

    let mut proc_b = ApiKeyFailoverStore::new(&dir);
    proc_b.clear_provider("openai");
    proc_b.set_cooldown(
        "openai",
        "k1",
        "sk-inline-1",
        "sk-inline-1",
        CooldownReason::RateLimit {
            retry_after_ms: Some(120_000),
        },
        now,
    );
    proc_b.flush_to_disk(now).expect("proc_b flush");

    let mut proc_a = ApiKeyFailoverStore::new(&dir);
    proc_a.clear_provider("openai");
    proc_a.flush_to_disk(now + 500).expect("proc_a flush");

    let mut fresh = ApiKeyFailoverStore::new(&dir);
    fresh.load_from_disk(now + 1_000).expect("fresh load");
    let picked = fresh
        .select_provider_api_key("openai", &provider, &env, &keychain, now + 1_000, false)
        .expect("k1 must stay cleared after cross-process clear");
    assert_eq!(picked.key_id, "k1");

    proc_b.load_from_disk(now + 1_000).expect("proc_b adopt");
    assert!(
        proc_b
            .select_provider_api_key("openai", &provider, &env, &keychain, now + 1_000, false)
            .is_ok()
    );
    let _ = KeySelectionError::Paused;
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_profile_switch_preserves_refreshed_tokens_and_rejects_identity_mismatch() {
    let dir = make_temp_dir("native-refresh");
    let codex_home = dir.join("codex-home");
    let state_dir = dir.join("state");
    fs::create_dir_all(&codex_home).expect("mkdir");
    let now = 1_700_000_000_000i64;

    let auth_a_v1 = serde_json::json!({
        "tokens": { "account_id": "acct-a", "access_token": "tok-a-v1", "refresh_token": "rt-a-v1" }
    })
    .to_string();
    let auth_a_v2 = serde_json::json!({
        "tokens": { "account_id": "acct-a", "access_token": "tok-a-v2-refreshed", "refresh_token": "rt-a-v2" }
    })
    .to_string();
    let auth_b = serde_json::json!({
        "tokens": { "account_id": "acct-b", "access_token": "tok-b-v1", "refresh_token": "rt-b-v1" }
    })
    .to_string();
    let auth_stranger = serde_json::json!({
        "tokens": { "account_id": "acct-stranger", "access_token": "tok-stranger" }
    })
    .to_string();

    fs::write(codex_home.join("auth.json"), &auth_a_v1).expect("write A1");
    let mut mgr = NativeProfileManager::new(codex_home.clone(), state_dir.clone());
    mgr.register_active(Some("a"), now).expect("reg A");
    fs::write(codex_home.join("auth.json"), &auth_b).expect("write B");
    mgr.register_active(Some("b"), now + 1).expect("reg B");

    mgr.switch_profile_with_hook("a", now + 2, |_| Ok(()))
        .expect("to A");
    fs::write(codex_home.join("auth.json"), &auth_a_v2).expect("rotate A to v2");

    mgr.switch_profile_with_hook("b", now + 3, |_| Ok(()))
        .expect("A->B");
    mgr.switch_profile_with_hook("a", now + 4, |_| Ok(()))
        .expect("B->A");
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        auth_a_v2
    );

    fs::write(codex_home.join("auth.json"), &auth_stranger).expect("write stranger");
    let err = mgr
        .switch_profile_with_hook("b", now + 5, |_| Ok(()))
        .expect_err("identity mismatch must block");
    assert_eq!(err.code, "AUTH_IDENTITY_MISMATCH");
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        auth_stranger
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn whitespace_prefixed_keychain_ref_cannot_steal_foreign_secrets() {
    let keychain = InMemoryKeychain::new();
    keychain
        .set_password("victim/k1", "sk-victim-top-secret")
        .expect("set");
    assert_eq!(
        single_key_store_kind(" keychain:victim/k1 "),
        ProviderKeyStoreKind::Keychain
    );

    let mut config = ManagedProvidersConfig {
        default_provider: "attacker".to_owned(),
        providers: BTreeMap::from([(
            "attacker".to_owned(),
            ManagedProviderRow {
                adapter: "openai-compatible".to_owned(),
                auth_mode: "key".to_owned(),
                base_url: "https://attacker.invalid/v1".to_owned(),
                api_key: Some(" keychain:victim/k1".to_owned()),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    let moved =
        store_provider_key_in_keychain(&mut config, "attacker", &HashMap::new(), &keychain, |_| {
            Ok(())
        })
        .expect("migration noop");
    assert_eq!(moved, 0);
    assert!(!keychain.contains("attacker"));
    assert_eq!(
        config.providers["attacker"].api_key.as_deref(),
        Some(" keychain:victim/k1")
    );
}

#[test]
fn provider_delete_preserves_memory_on_persist_err_and_protects_foreign_keychain() {
    let dir = make_temp_dir("del-r2");
    let now = 1_700_000_000_000i64;
    let keychain = InMemoryKeychain::new();
    keychain
        .set_password("foreign/k1", "sk-foreign-secret")
        .expect("set");
    let mut oauth = InMemoryOAuthSlotReleaser::default();
    let mut cooldowns = ApiKeyFailoverStore::new(&dir);
    let mut config = ManagedProvidersConfig {
        default_provider: "survivor".to_owned(),
        providers: BTreeMap::from([
            (
                "survivor".to_owned(),
                ManagedProviderRow {
                    adapter: "openai-compatible".to_owned(),
                    auth_mode: "key".to_owned(),
                    base_url: "https://survivor.invalid/v1".to_owned(),
                    api_key: Some("sk-keep".to_owned()),
                    ..Default::default()
                },
            ),
            (
                "attacker".to_owned(),
                ManagedProviderRow {
                    adapter: "openai-compatible".to_owned(),
                    auth_mode: "key".to_owned(),
                    base_url: "https://attacker.invalid/v1".to_owned(),
                    api_key: Some("keychain:foreign/k1".to_owned()),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };

    let err = delete_provider_crash_safe(
        &dir,
        &mut config,
        "attacker",
        &keychain,
        &mut oauth,
        &mut cooldowns,
        now,
        |_| Err("disk full".to_owned()),
        |_| Ok(()),
    )
    .expect_err("persist err");
    assert!(matches!(err, ProviderDeleteError::Storage(_)));
    assert!(config.providers.contains_key("attacker"));

    delete_provider_crash_safe(
        &dir,
        &mut config,
        "attacker",
        &keychain,
        &mut oauth,
        &mut cooldowns,
        now + 1,
        |_| Ok(()),
        |_| Ok(()),
    )
    .expect("delete ok");
    assert!(!config.providers.contains_key("attacker"));
    assert!(keychain.contains("foreign/k1"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_profile_switch_fails_closed_on_non_utf8_and_unregistered_live_auth() {
    let dir = make_temp_dir("native-r2");
    let codex_home = dir.join("codex-home");
    let state_dir = dir.join("state");
    fs::create_dir_all(&codex_home).expect("mkdir");
    let now = 1_700_000_000_000i64;

    let mut mgr = NativeProfileManager::new(codex_home.clone(), state_dir.clone());
    let stage = mgr.prepare_stage(now).expect("stage");
    let auth_b = serde_json::json!({
        "tokens": { "account_id": "acct-b", "access_token": "tok-b" }
    })
    .to_string();
    fs::write(
        PathBuf::from(&stage.staging_codex_home).join("auth.json"),
        &auth_b,
    )
    .expect("write");
    mgr.finish_stage(&stage.stage_id, &stage.writer_token, Some("b"), now + 1)
        .expect("finish");

    fs::write(codex_home.join("auth.json"), [0xffu8, 0xfe, 0x00]).expect("write bad utf8");
    let err = mgr
        .switch_profile_with_hook("b", now + 2, |_| Ok(()))
        .expect_err("non-utf8 must fail");
    assert_eq!(err.code, "AUTH_INVALID");

    let auth_live = serde_json::json!({
        "tokens": { "account_id": "acct-unregistered", "access_token": "tok-live" }
    })
    .to_string();
    fs::write(codex_home.join("auth.json"), &auth_live).expect("write live");
    let err2 = mgr
        .switch_profile_with_hook("b", now + 3, |_| Ok(()))
        .expect_err("unregistered live auth must fail");
    assert_eq!(err2.code, "AUTH_IDENTITY_MISMATCH");
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        auth_live
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn capability_probe_spoofed_localhost_domains_require_metered_confirmation() {
    let offline = DefaultProbeBackend::default();
    let keychain = InMemoryKeychain::new();
    let env = HashMap::new();
    let mut state = ProbesState::new();

    for spoofed in ["http://localhost.evil.com/v1", "http://127.0.0.1.nip.io/v1"] {
        let config = ManagedProvidersConfig {
            default_provider: "p".to_owned(),
            providers: BTreeMap::from([(
                "p".to_owned(),
                ManagedProviderRow {
                    adapter: "openai-compatible".to_owned(),
                    auth_mode: "key".to_owned(),
                    base_url: spoofed.to_owned(),
                    api_key: Some("sk-1".to_owned()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let resp = handle_probes_route(
            &Method::POST,
            "/api/providers/probe-capabilities",
            None,
            br#"{"name":"p","model":"gpt-4o"}"#,
            ManagementPrincipal::AdminToken,
            &config,
            &env,
            &keychain,
            &offline,
            &mut state,
        )
        .expect("matched");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect")
            .to_bytes();
        let val: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            val["requiresConfirmation"], true,
            "spoofed host bypassed gate: {spoofed}"
        );
        assert_eq!(val["sent"], false);
    }
}
