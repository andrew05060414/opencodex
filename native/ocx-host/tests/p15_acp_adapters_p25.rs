//! Integration & negative security tests for P15-25 (`codex-app-server`, `grok-acp`, `muse_sdk`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ocx_host::acp_adapters::codex_app_server::{
    AutomatedTurnSignals, CODEX_APP_SERVER_PROFILE_REQUIRED,
    CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED, CODEX_LOCKDOWN_ARGS, CodexProfileAuthKind,
    CodexSelectionMode, CodexSelectionTrigger, SiwcRotationPolicyInput,
    assert_isolated_from_default_codex_home, evaluate_codex_turn_dispatch,
    evaluate_siwc_rotation_policy, prepare_codex_profile_launch, read_profile_auth_kind,
    valid_codex_profile_name,
};
use ocx_host::acp_adapters::grok_acp::{
    GrokAcpFailureCode, GrokAuthKind, GrokFailoverPolicyInput, evaluate_grok_failover_policy,
    launch_for_grok_profile,
};
use ocx_host::acp_adapters::muse_sdk::{
    META_MUSE_PLAN_REFUSAL_MESSAGE, MuseAuthKind, MuseFailoverPolicyInput,
    build_muse_initialize_frame, build_muse_method_not_found_frame, evaluate_muse_failover_policy,
    is_meta_muse_plan_refusal, muse_serve_probe_args, prepare_muse_profile_launch,
    stamp_meta_muse_plan_refusal,
};
use serde_json::json;

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("ocx-p15-p25-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create dir");
    dir
}

#[cfg(unix)]
fn set_private_dir(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
}

#[cfg(unix)]
fn set_private_file(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
}

#[cfg(unix)]
#[test]
fn p15_25_codex_app_server_isolation_siwc_no_rotation_and_zero_openai_pool_fallback() {
    let root = unique_dir("codex");
    let default_codex = root.join(".codex");
    let profiles_root = root.join("codex-app-server-profiles");
    let prof_siwc = profiles_root.join("alpha");
    let prof_api = profiles_root.join("beta");
    let prof_mixed = profiles_root.join("gamma");
    std::fs::create_dir_all(&default_codex).unwrap();
    std::fs::create_dir_all(&prof_siwc).unwrap();
    std::fs::create_dir_all(&prof_api).unwrap();
    std::fs::create_dir_all(&prof_mixed).unwrap();
    set_private_dir(&profiles_root);
    set_private_dir(&prof_siwc);
    set_private_dir(&prof_api);
    set_private_dir(&prof_mixed);

    let siwc_auth = prof_siwc.join("auth.json");
    std::fs::write(
        &siwc_auth,
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"tok"}}"#,
    )
    .unwrap();
    set_private_file(&siwc_auth);
    assert_eq!(
        read_profile_auth_kind(&prof_siwc),
        CodexProfileAuthKind::Siwc
    );

    let api_auth = prof_api.join("auth.json");
    std::fs::write(
        &api_auth,
        r#"{"auth_mode":"api_key","OPENAI_API_KEY":"sk-local"}"#,
    )
    .unwrap();
    set_private_file(&api_auth);
    assert_eq!(
        read_profile_auth_kind(&prof_api),
        CodexProfileAuthKind::ApiKey
    );

    // Mixed auth.json with api_key mode AND ChatGPT tokens MUST classify as Siwc (fail-closed D8).
    let mixed_auth = prof_mixed.join("auth.json");
    std::fs::write(
        &mixed_auth,
        r#"{"auth_mode":"api_key","OPENAI_API_KEY":"sk-local","tokens":{"access_token":"chatgpt-tok"}}"#,
    )
    .unwrap();
    set_private_file(&mixed_auth);
    assert_eq!(
        read_profile_auth_kind(&prof_mixed),
        CodexProfileAuthKind::Siwc
    );

    assert!(!valid_codex_profile_name("default"));
    assert!(valid_codex_profile_name("alpha"));
    assert!(assert_isolated_from_default_codex_home(&default_codex, &default_codex, None).is_err());

    let mut host = BTreeMap::new();
    host.insert("OPENAI_API_KEY".into(), "sk-host-leak".into());
    host.insert(
        "CODEX_HOME".into(),
        default_codex.to_string_lossy().into_owned(),
    );
    let launch = prepare_codex_profile_launch(
        &profiles_root,
        &default_codex,
        Some(&default_codex),
        "alpha",
        &host,
        "/tmp/codex-ws",
        None,
    )
    .expect("launch alpha");
    assert_eq!(launch.auth_kind, CodexProfileAuthKind::Siwc);
    assert!(!launch.env.contains_key("OPENAI_API_KEY"));
    assert_eq!(
        launch.env.get("OCX_SHIM_BYPASS").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        launch.env.get("CODEX_HOME").map(String::as_str),
        Some(launch.codex_home.to_string_lossy().as_ref())
    );
    assert!(CODEX_LOCKDOWN_ARGS.contains(&"features.shell_tool=false"));

    for auth in [
        CodexProfileAuthKind::Siwc,
        CodexProfileAuthKind::Unknown,
        CodexProfileAuthKind::None,
    ] {
        for mode in [
            CodexSelectionMode::AutoRotate,
            CodexSelectionMode::PoolFailover,
            CodexSelectionMode::RoundRobin,
            CodexSelectionMode::LeastUsed,
        ] {
            let err = evaluate_siwc_rotation_policy(&SiwcRotationPolicyInput {
                auth_kind: auth,
                selection_mode: mode,
                profile_name: Some("alpha".into()),
                candidate_profiles: vec!["alpha".into()],
                triggered_by: Some(CodexSelectionTrigger::UserSelected),
                allow_openai_codex_pool_fallback: false,
            })
            .expect_err("must block non-manual mode");
            assert_eq!(err.status, 403);
            assert_eq!(err.code, CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED);
            assert!(!err.retryable);
        }
        let err_multi = evaluate_siwc_rotation_policy(&SiwcRotationPolicyInput {
            auth_kind: auth,
            selection_mode: CodexSelectionMode::Manual,
            profile_name: Some("alpha".into()),
            candidate_profiles: vec!["alpha".into(), "beta".into()],
            triggered_by: Some(CodexSelectionTrigger::UserSelected),
            allow_openai_codex_pool_fallback: false,
        })
        .expect_err("must block multi-candidate");
        assert_eq!(err_multi.code, CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED);
    }

    let err_pool = evaluate_siwc_rotation_policy(&SiwcRotationPolicyInput {
        auth_kind: CodexProfileAuthKind::ApiKey,
        selection_mode: CodexSelectionMode::Manual,
        profile_name: Some("beta".into()),
        candidate_profiles: vec!["beta".into()],
        triggered_by: Some(CodexSelectionTrigger::UserSelected),
        allow_openai_codex_pool_fallback: true,
    })
    .expect_err("must block openai pool fallback");
    assert_eq!(err_pool.code, CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED);

    let err_auto = evaluate_codex_turn_dispatch(
        &SiwcRotationPolicyInput {
            auth_kind: CodexProfileAuthKind::Siwc,
            selection_mode: CodexSelectionMode::Manual,
            profile_name: Some("alpha".into()),
            candidate_profiles: vec!["alpha".into()],
            triggered_by: Some(CodexSelectionTrigger::UserSelected),
            allow_openai_codex_pool_fallback: false,
        },
        &AutomatedTurnSignals {
            combo_attempt: true,
            ..Default::default()
        },
    )
    .expect_err("automated combo must be blocked");
    assert_eq!(err_auto.code, CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED);

    let err_req = evaluate_siwc_rotation_policy(&SiwcRotationPolicyInput {
        auth_kind: CodexProfileAuthKind::Siwc,
        selection_mode: CodexSelectionMode::Manual,
        profile_name: Some("default".into()),
        candidate_profiles: vec![],
        triggered_by: Some(CodexSelectionTrigger::UserSelected),
        allow_openai_codex_pool_fallback: false,
    })
    .expect_err("default profile must be refused");
    assert_eq!(err_req.code, CODEX_APP_SERVER_PROFILE_REQUIRED);

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn p15_25_grok_and_muse_profile_isolation_and_failover_guards() {
    let root = unique_dir("grok-muse");
    let default_grok = root.join(".grok");
    let grok_profiles = root.join("grok-profiles");
    let g_a = grok_profiles.join("acct-a");
    let g_b = grok_profiles.join("acct-b");
    std::fs::create_dir_all(&default_grok).unwrap();
    std::fs::create_dir_all(&g_a).unwrap();
    std::fs::create_dir_all(&g_b).unwrap();
    set_private_dir(&grok_profiles);
    set_private_dir(&g_a);
    set_private_dir(&g_b);

    let g_a_auth = g_a.join("auth.json");
    std::fs::write(&g_a_auth, r#"{"token":"grok-a"}"#).unwrap();
    set_private_file(&g_a_auth);

    let mut host = BTreeMap::new();
    host.insert("XAI_API_KEY".into(), "xai-secret".into());
    host.insert("CURSOR_API_KEY".into(), "cursor-secret".into());
    host.insert("OPENAI_API_KEY".into(), "openai-secret".into());
    host.insert("META_API_KEY".into(), "meta-secret".into());
    host.insert("MUSE_API_KEY".into(), "muse-secret".into());

    let spec_a = launch_for_grok_profile(
        &grok_profiles,
        &default_grok,
        "acct-a",
        true,
        &host,
        "/tmp/g-ws",
        None,
    )
    .expect("grok acct-a");
    assert!(!spec_a.env.contains_key("XAI_API_KEY"));
    assert!(!spec_a.env.contains_key("CURSOR_API_KEY"));
    assert!(!spec_a.env.contains_key("OPENAI_API_KEY"));
    assert_eq!(
        spec_a.leader_socket,
        Some(std::fs::canonicalize(&g_a).unwrap().join("leader.sock"))
    );

    let err_b = launch_for_grok_profile(
        &grok_profiles,
        &default_grok,
        "acct-b",
        true,
        &host,
        "/tmp/g-ws",
        None,
    )
    .expect_err("signed-out grok profile");
    assert_eq!(err_b.code, GrokAcpFailureCode::NeedsLogin);
    assert_eq!(err_b.status, 401);

    assert_eq!(
        evaluate_grok_failover_policy(&GrokFailoverPolicyInput {
            auth_kind: GrokAuthKind::Unknown,
            auto_switch_requested: true,
            candidate_profiles: vec!["acct-a".into()],
            allow_openai_pool_fallback: false,
        })
        .unwrap_err()
        .code,
        GrokAcpFailureCode::AutoFailoverBlocked
    );
    assert_eq!(
        evaluate_grok_failover_policy(&GrokFailoverPolicyInput {
            auth_kind: GrokAuthKind::GrokOAuth,
            auto_switch_requested: false,
            candidate_profiles: vec!["acct-a".into()],
            allow_openai_pool_fallback: true,
        })
        .unwrap_err()
        .code,
        GrokAcpFailureCode::OpenAiPoolFallbackBlocked
    );

    let default_muse = root.join(".muse");
    let muse_profiles = root.join("muse-profiles");
    let m_a = muse_profiles.join("muse-a");
    std::fs::create_dir_all(&default_muse).unwrap();
    std::fs::create_dir_all(&m_a).unwrap();
    set_private_dir(&muse_profiles);
    set_private_dir(&m_a);

    let muse_launch = prepare_muse_profile_launch(
        &muse_profiles,
        &default_muse,
        "muse-a",
        &host,
        "/tmp/m-ws",
        None,
    )
    .expect("muse launch");
    assert!(!muse_launch.env.contains_key("META_API_KEY"));
    assert!(!muse_launch.env.contains_key("MUSE_API_KEY"));
    assert!(!muse_launch.env.contains_key("OPENAI_API_KEY"));
    assert_eq!(
        muse_launch
            .env
            .get("MUSE_NO_AUTO_UPDATE")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        muse_serve_probe_args(),
        vec![
            "serve",
            "--disable-shell",
            "--disable-write",
            "--no-session-log"
        ]
    );
    assert!(
        evaluate_muse_failover_policy(&MuseFailoverPolicyInput {
            auth_kind: MuseAuthKind::Siwc,
            auto_switch_requested: true,
            candidate_profiles: vec!["muse-a".into()],
            allow_openai_pool_fallback: false,
        })
        .is_err()
    );
    assert!(
        evaluate_muse_failover_policy(&MuseFailoverPolicyInput {
            auth_kind: MuseAuthKind::DeviceOAuth,
            auto_switch_requested: false,
            candidate_profiles: vec!["muse-a".into()],
            allow_openai_pool_fallback: true,
        })
        .is_err()
    );

    let plan_payload = json!({
        "error": {
            "type": "permission_error",
            "code": "subscription_required",
            "message": "This API key is billed to a Muse Code subscription. Muse Code subscriptions cover requests from the Muse Code client only. Use it in Muse Code, or use a pay-as-you-go API key for other clients."
        }
    });
    assert!(is_meta_muse_plan_refusal(403, &plan_payload));
    assert!(!is_meta_muse_plan_refusal(401, &plan_payload));
    let stamped = stamp_meta_muse_plan_refusal(403, &plan_payload.to_string()).expect("stamped");
    assert_eq!(stamped.failure_cause, "quota-exhausted");
    assert_eq!(stamped.client_message, META_MUSE_PLAN_REFUSAL_MESSAGE);
    assert_eq!(build_muse_initialize_frame(1)["method"], "initialize");
    assert_eq!(
        build_muse_method_not_found_frame(&json!(7), "bad")["error"]["code"],
        -32601
    );

    let _ = std::fs::remove_dir_all(&root);
}
