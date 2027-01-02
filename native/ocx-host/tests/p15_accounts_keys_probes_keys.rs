use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;

use http_body_util::BodyExt;
use hyper::{Method, StatusCode};
use ocx_host::accounts_and_keys::key_failover::{
    API_KEY_COOLDOWN_FILE, ApiKeyFailoverStore, CooldownReason, DEFAULT_COOLDOWN_MS,
    KeySelectionError, MAX_COOLDOWN_MS, MAX_QUOTA_COOLDOWN_MS, compute_cooldown_until,
};
use ocx_host::accounts_and_keys::key_store::{
    ApiKeyPoolEntry, JEV_CANONICAL_API_URL, JEV_PROVIDER_ID, KeychainOpError, ManagedProviderRow,
    ManagedProvidersConfig, ProviderKeyStoreKind, is_provider_api_key_paused,
    provider_key_store_kind, resolve_jev_api_key, restore_provider_key_from_keychain,
    set_provider_api_key_paused, store_provider_key_in_keychain,
};
use ocx_host::accounts_and_keys::keychain::{
    InMemoryKeychain, KeychainBackend, UnavailableKeychain, handle_provider_keychain_route,
};
use ocx_host::accounts_and_keys::provider_delete::{
    InMemoryOAuthSlotReleaser, ProviderDeleteError, ProviderDeleteStage,
    delete_provider_crash_safe, handle_delete_provider_route, read_pending_delete_journal,
    resume_pending_provider_delete,
};

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p15-keys-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn sample_key_provider(keys: &[(&str, &str)]) -> ManagedProviderRow {
    let pool: Vec<ApiKeyPoolEntry> = keys
        .iter()
        .map(|(id, key)| ApiKeyPoolEntry {
            id: (*id).to_owned(),
            key: (*key).to_owned(),
            label: None,
            disabled: false,
            pause_revision: None,
            pause_details: None,
        })
        .collect();
    let active = pool.first().map(|e| e.key.clone());
    ManagedProviderRow {
        adapter: "openai-compatible".to_owned(),
        auth_mode: "key".to_owned(),
        base_url: "https://api.example.invalid/v1".to_owned(),
        api_key: active,
        api_key_pool: pool,
        disabled: false,
        live_models: Some(true),
        ..Default::default()
    }
}

async fn read_json(
    resp: hyper::Response<ocx_host::management::RespBody>,
) -> (StatusCode, serde_json::Value) {
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let val = serde_json::from_slice(&bytes).expect("json body");
    (status, val)
}

#[test]
fn cooldown_durations_follow_default_max_and_exhaustion_caps() {
    let now = 1_700_000_000_000i64;
    let (def_until, def_quota) = compute_cooldown_until(
        CooldownReason::RateLimit {
            retry_after_ms: None,
        },
        now,
    );
    assert_eq!(def_until, now + DEFAULT_COOLDOWN_MS);
    assert_eq!(def_quota, None);

    let (capped_until, _) = compute_cooldown_until(
        CooldownReason::RateLimit {
            retry_after_ms: Some(MAX_COOLDOWN_MS * 10),
        },
        now,
    );
    assert_eq!(capped_until, now + MAX_COOLDOWN_MS);

    let (exhaust_until, exhaust_quota) = compute_cooldown_until(
        CooldownReason::QuotaExhausted {
            reset_at_ms: Some(now + MAX_QUOTA_COOLDOWN_MS * 5),
        },
        now,
    );
    assert_eq!(exhaust_until, now + MAX_QUOTA_COOLDOWN_MS);
    assert_eq!(exhaust_quota, Some(now + MAX_QUOTA_COOLDOWN_MS));
}

#[test]
fn cooldown_persistence_inline_only_forward_guard_and_clear_epochs() {
    let dir = make_temp_dir("cooldown");
    let now = 1_700_000_000_000i64;
    let env = HashMap::from([("EXT_KEY".to_owned(), "sk-env-secret-value".to_owned())]);
    let keychain = InMemoryKeychain::new();

    let mut provider = sample_key_provider(&[("k1", "sk-inline-alpha-1111"), ("k2", "$EXT_KEY")]);

    let mut store = ApiKeyFailoverStore::new(&dir);
    let first = store
        .select_provider_api_key("openai", &provider, &env, &keychain, now, false)
        .expect("select k1");
    assert_eq!(first.key_id, "k1");

    // Put both k1 (inline -> persisted) and k2 ($ENV -> memory-only) on cooldown.
    store.set_cooldown(
        "openai",
        "k1",
        &first.reference,
        first.secret.expose_secret(),
        CooldownReason::RateLimit {
            retry_after_ms: Some(120_000),
        },
        now,
    );
    let second = store
        .select_provider_api_key("openai", &provider, &env, &keychain, now, false)
        .expect("failover to k2");
    assert_eq!(second.key_id, "k2");
    store.set_cooldown(
        "openai",
        "k2",
        &second.reference,
        second.secret.expose_secret(),
        CooldownReason::RateLimit {
            retry_after_ms: Some(120_000),
        },
        now,
    );
    assert!(matches!(
        store.select_provider_api_key("openai", &provider, &env, &keychain, now, false),
        Err(KeySelectionError::AllInCooldown { .. })
    ));

    store.flush_to_disk(now).expect("flush cooldowns");

    // Reload in a fresh store: inline k1 survives restart; $EXT_KEY k2 was never persisted.
    let mut reloaded = ApiKeyFailoverStore::new(&dir);
    reloaded.load_from_disk(now + 1_000).expect("reload");
    let picked = reloaded
        .select_provider_api_key("openai", &provider, &env, &keychain, now + 1_000, false)
        .expect("k2 available after restart");
    assert_eq!(picked.key_id, "k2");

    // Pausing k2 leaves only cooled-down k1, then clear_provider bumps epoch and restores k1.
    assert!(set_provider_api_key_paused(&mut provider, "k2", true, None, &env, &keychain).ok);
    assert!(matches!(
        reloaded.select_provider_api_key("openai", &provider, &env, &keychain, now + 1_000, false),
        Err(KeySelectionError::AllInCooldown { .. })
    ));
    reloaded.clear_provider("openai");
    reloaded.flush_to_disk(now + 2_000).expect("flush clear");
    let restored = reloaded
        .select_provider_api_key("openai", &provider, &env, &keychain, now + 2_000, false)
        .expect("k1 cleared");
    assert_eq!(restored.key_id, "k1");

    // Forward-format guard: version 99 on disk must not be overwritten.
    let forward_payload = r#"{"version":99,"minReader":99,"rows":[],"epochs":{},"allEpoch":0}"#;
    fs::write(dir.join(API_KEY_COOLDOWN_FILE), forward_payload).expect("write forward");
    let mut fwd = ApiKeyFailoverStore::new(&dir);
    fwd.load_from_disk(now + 3_000).expect("load forward");
    assert!(fwd.is_forward_format_locked());
    fwd.flush_to_disk(now + 3_000).expect("noop flush");
    assert_eq!(
        fs::read_to_string(dir.join(API_KEY_COOLDOWN_FILE)).expect("read"),
        forward_payload
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pause_unpause_promotes_next_enabled_key_and_enforces_paused_state() {
    let env = HashMap::new();
    let keychain = InMemoryKeychain::new();
    let mut provider = sample_key_provider(&[("k1", "sk-alpha-1111"), ("k2", "sk-beta-2222")]);
    assert!(!is_provider_api_key_paused(&provider, None));

    let res = set_provider_api_key_paused(&mut provider, "k1", true, None, &env, &keychain);
    assert!(res.ok);
    assert!(res.active_changed);
    assert_eq!(provider.api_key.as_deref(), Some("sk-beta-2222"));
    assert!(!is_provider_api_key_paused(&provider, None));

    let res2 = set_provider_api_key_paused(&mut provider, "k2", true, None, &env, &keychain);
    assert!(res2.ok);
    assert_eq!(provider.api_key, None);
    assert!(is_provider_api_key_paused(&provider, None));

    let res3 = set_provider_api_key_paused(&mut provider, "k1", false, None, &env, &keychain);
    assert!(res3.ok);
    assert_eq!(provider.api_key.as_deref(), Some("sk-alpha-1111"));
    assert!(!is_provider_api_key_paused(&provider, None));
}

#[test]
fn jev_key_resolution_supports_inline_env_keychain_and_rejects_retarget() {
    let keychain = InMemoryKeychain::new();
    keychain
        .set_password("jev/k1", "sk-jev-keychain-999")
        .expect("set");
    let env = HashMap::from([("JEV_API_KEY".to_owned(), "sk-jev-env-777".to_owned())]);

    let mut config = ManagedProvidersConfig::default();
    config.providers.insert(
        JEV_PROVIDER_ID.to_owned(),
        ManagedProviderRow {
            adapter: "jev-decision".to_owned(),
            auth_mode: "key".to_owned(),
            base_url: JEV_CANONICAL_API_URL.to_owned(),
            api_key: Some("keychain:jev/k1".to_owned()),
            api_key_pool: vec![],
            disabled: false,
            live_models: Some(false),
            ..Default::default()
        },
    );

    let resolved = resolve_jev_api_key(&config, JEV_PROVIDER_ID, &env, &keychain)
        .expect("resolve")
        .expect("some");
    assert_eq!(resolved.expose_secret(), "sk-jev-keychain-999");

    // Retargeted JEV URL must NOT use the hosted keychain credential (falls back to env only).
    config.providers.get_mut(JEV_PROVIDER_ID).unwrap().base_url =
        "https://evil.example.invalid/v1".to_owned();
    let fallback = resolve_jev_api_key(&config, JEV_PROVIDER_ID, &env, &keychain)
        .expect("fallback")
        .expect("env");
    assert_eq!(fallback.expose_secret(), "sk-jev-env-777");

    // Self-hosted jev-decision provider cannot reference TypeSafe/JEV env keys or foreign keychain.
    config.providers.insert(
        "self-jev".to_owned(),
        ManagedProviderRow {
            adapter: "jev-decision".to_owned(),
            auth_mode: "key".to_owned(),
            base_url: "https://internal.example.invalid/v1".to_owned(),
            api_key: Some("$JEV_API_KEY".to_owned()),
            ..Default::default()
        },
    );
    assert!(resolve_jev_api_key(&config, "self-jev", &env, &keychain).is_err());
}

#[tokio::test]
async fn keychain_readback_verification_aborts_and_rolls_back_on_mismatch() {
    let keychain = InMemoryKeychain::new();
    keychain.set_corrupt_readback(Some("openai/k2".to_owned()));
    let env = HashMap::new();

    let mut config = ManagedProvidersConfig {
        default_provider: "openai".to_owned(),
        providers: BTreeMap::from([(
            "openai".to_owned(),
            sample_key_provider(&[("k1", "sk-good-1"), ("k2", "sk-bad-2")]),
        )]),
        ..Default::default()
    };

    let err = store_provider_key_in_keychain(&mut config, "openai", &env, &keychain, |_| Ok(()))
        .expect_err("read-back mismatch must fail");
    assert!(matches!(err, KeychainOpError::Unavailable(_)));
    // Config refs must be 100% untouched and keychain rolled back to empty.
    assert_eq!(
        config.providers["openai"].api_key.as_deref(),
        Some("sk-good-1")
    );
    assert_eq!(config.providers["openai"].api_key_pool[0].key, "sk-good-1");
    assert_eq!(config.providers["openai"].api_key_pool[1].key, "sk-bad-2");
    assert_eq!(keychain.count(), 0);

    // Fix read-back and verify round-trip migration via `/api/providers/keychain` 2-route handler.
    keychain.set_corrupt_readback(None);
    let resp = handle_provider_keychain_route(
        &Method::POST,
        "/api/providers/keychain",
        None,
        br#"{"name":"openai","action":"store"}"#,
        &mut config,
        &env,
        &keychain,
        |_| Ok(()),
    )
    .expect("matched");
    let (status, body) = read_json(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["store"], "keychain");
    assert_eq!(
        provider_key_store_kind(&config.providers["openai"]),
        ProviderKeyStoreKind::Keychain
    );

    let get_resp = handle_provider_keychain_route(
        &Method::GET,
        "/api/providers/keychain",
        Some("name=openai"),
        &[],
        &mut config,
        &env,
        &keychain,
        |_| Ok(()),
    )
    .expect("matched");
    let (get_status, get_body) = read_json(get_resp).await;
    assert_eq!(get_status, StatusCode::OK);
    assert_eq!(get_body["store"], "keychain");
    assert_eq!(get_body["keychainAvailable"], true);

    // Unavailable keychain reports reason on GET.
    let unavail = UnavailableKeychain::new("gnome-keyring locked");
    let get_unavail = handle_provider_keychain_route(
        &Method::GET,
        "/api/providers/keychain",
        Some("name=openai"),
        &[],
        &mut config,
        &env,
        &unavail,
        |_| Ok(()),
    )
    .expect("matched");
    let (_, ubody) = read_json(get_unavail).await;
    assert_eq!(ubody["keychainAvailable"], false);
    assert_eq!(ubody["keychainUnavailableReason"], "gnome-keyring locked");

    // Restore back to config.
    let restored = restore_provider_key_from_keychain(&mut config, "openai", &keychain, |_| Ok(()))
        .expect("restore");
    assert_eq!(restored, 2);
    assert_eq!(
        config.providers["openai"].api_key.as_deref(),
        Some("sk-good-1")
    );
    assert_eq!(keychain.count(), 0);
}

#[tokio::test]
async fn crash_safe_multi_store_provider_delete_resumes_at_every_stage() {
    let stages = [
        ProviderDeleteStage::Intent,
        ProviderDeleteStage::ConfigCommitted,
        ProviderDeleteStage::OauthReleased,
        ProviderDeleteStage::CredentialsCleaned,
    ];

    for crash_stage in stages {
        let dir = make_temp_dir(&format!("del-{crash_stage:?}"));
        let now = 1_700_000_000_000i64;
        let keychain = InMemoryKeychain::new();
        keychain
            .set_password("victim/k1", "sk-victim-secret")
            .expect("set");
        keychain
            .set_password("gcp:victim", "gcp-sa-json-blob")
            .expect("set");
        keychain
            .set_password("survivor/k1", "sk-keep-me")
            .expect("set");

        let mut oauth = InMemoryOAuthSlotReleaser::default();
        oauth.active_slots.insert("victim".to_owned());
        oauth.active_slots.insert("survivor".to_owned());

        let mut cooldowns = ApiKeyFailoverStore::new(&dir);
        cooldowns.set_cooldown(
            "victim",
            "k1",
            "sk-inline-victim",
            "sk-inline-victim",
            CooldownReason::Unauthorized,
            now,
        );
        cooldowns.flush_to_disk(now).expect("flush");

        let mut config = ManagedProvidersConfig {
            default_provider: "victim".to_owned(),
            providers: BTreeMap::from([
                (
                    "victim".to_owned(),
                    ManagedProviderRow {
                        adapter: "vertex".to_owned(),
                        auth_mode: "oauth".to_owned(),
                        base_url: "https://victim.invalid".to_owned(),
                        api_key: Some("keychain:victim/k1".to_owned()),
                        api_key_pool: vec![ApiKeyPoolEntry {
                            id: "gcp".to_owned(),
                            key: "gcp-sa:gcp:victim".to_owned(),
                            label: None,
                            disabled: false,
                            pause_revision: None,
                            pause_details: None,
                        }],
                        disabled: false,
                        live_models: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "survivor".to_owned(),
                    ManagedProviderRow {
                        adapter: "openai-compatible".to_owned(),
                        auth_mode: "key".to_owned(),
                        base_url: "https://survivor.invalid".to_owned(),
                        api_key: Some("keychain:survivor/k1".to_owned()),
                        api_key_pool: vec![],
                        disabled: false,
                        live_models: Some(true),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };

        let err = delete_provider_crash_safe(
            &dir,
            &mut config,
            "victim",
            &keychain,
            &mut oauth,
            &mut cooldowns,
            now,
            |_| Ok(()),
            |stage| {
                if stage == crash_stage {
                    Err(format!("simulated crash at {stage:?}"))
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("injected crash");
        assert!(matches!(err, ProviderDeleteError::Storage(_)));
        assert!(read_pending_delete_journal(&dir).expect("read").is_some());

        // Resume after restart: must finish cleanup across ALL stores with zero leftovers.
        let outcome = resume_pending_provider_delete(
            &dir,
            &mut config,
            &keychain,
            &mut oauth,
            &mut cooldowns,
            now + 100,
            |_| Ok(()),
        )
        .expect("resume ok")
        .expect("journal existed");
        assert_eq!(outcome.fallback_default.as_deref(), Some("survivor"));
        assert!(!config.providers.contains_key("victim"));
        assert_eq!(config.default_provider, "survivor");
        assert!(!oauth.active_slots.contains("victim"));
        assert!(oauth.active_slots.contains("survivor"));
        assert!(!keychain.contains("victim/k1"));
        assert!(!keychain.contains("gcp:victim"));
        assert!(keychain.contains("survivor/k1"));
        assert!(read_pending_delete_journal(&dir).expect("read").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    // Verify HTTP DELETE /api/providers refuses deleting the last provider.
    let dir = make_temp_dir("del-http");
    let keychain = InMemoryKeychain::new();
    let mut oauth = InMemoryOAuthSlotReleaser::default();
    let mut cooldowns = ApiKeyFailoverStore::new(&dir);
    let mut config = ManagedProvidersConfig {
        default_provider: "only".to_owned(),
        providers: BTreeMap::from([("only".to_owned(), sample_key_provider(&[("k1", "sk-1")]))]),
        ..Default::default()
    };
    let resp = handle_delete_provider_route(
        &Method::DELETE,
        "/api/providers",
        Some("name=only"),
        &dir,
        &mut config,
        &keychain,
        &mut oauth,
        &mut cooldowns,
        1_700_000_000_000,
        |_| Ok(()),
    )
    .expect("matched");
    let (status, _) = read_json(resp).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let _ = fs::remove_dir_all(&dir);
}
