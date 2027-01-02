use std::fs;
use std::path::PathBuf;

use http_body_util::BodyExt;
use hyper::{Method, StatusCode};
use ocx_host::accounts_and_keys::native_profiles::{
    NativeAdmissionGate, NativeProfileManager, handle_native_main_profiles_route, native_lock_path,
};
use ocx_host::accounts_and_keys::native_profiles_store::{
    NativeProfileError, NativeSwitchBoundary,
};

const SENTINEL_ACCESS_A: &str = "eyJ.SENTINEL_ACCESS_PROFILE_A_SECRET.xyz";
const SENTINEL_REFRESH_A: &str = "rt_SENTINEL_REFRESH_PROFILE_A_SECRET";
const SENTINEL_ACCESS_B: &str = "eyJ.SENTINEL_ACCESS_PROFILE_B_SECRET.xyz";
const SENTINEL_REFRESH_B: &str = "rt_SENTINEL_REFRESH_PROFILE_B_SECRET";

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p15-native-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn auth_json(account_id: &str, email: &str, access: &str, refresh: &str) -> String {
    serde_json::json!({
        "tokens": {
            "account_id": account_id,
            "email": email,
            "access_token": access,
            "refresh_token": refresh,
        }
    })
    .to_string()
}

async fn read_json_and_assert_no_tokens(
    resp: hyper::Response<ocx_host::management::RespBody>,
    context: &str,
) -> (StatusCode, serde_json::Value) {
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    for secret in [
        SENTINEL_ACCESS_A,
        SENTINEL_REFRESH_A,
        SENTINEL_ACCESS_B,
        SENTINEL_REFRESH_B,
    ] {
        assert!(!text.contains(secret), "token leaked in {context}: {text}");
    }
    let val = serde_json::from_slice(&bytes).expect("json body");
    (status, val)
}

#[tokio::test]
async fn native_profiles_all_10_routes_and_zero_token_leakage() {
    let dir = make_temp_dir("routes");
    let codex_home = dir.join("codex-home");
    let state_dir = dir.join("state");
    fs::create_dir_all(&codex_home).expect("mkdir");
    let now = 1_700_000_000_000i64;

    let auth_a = auth_json(
        "acct-a",
        "a@example.com",
        SENTINEL_ACCESS_A,
        SENTINEL_REFRESH_A,
    );
    let auth_b = auth_json(
        "acct-b",
        "b@example.com",
        SENTINEL_ACCESS_B,
        SENTINEL_REFRESH_B,
    );
    fs::write(codex_home.join("auth.json"), &auth_a).expect("write auth A");

    let mut mgr = NativeProfileManager::new(codex_home.clone(), state_dir.clone());

    // 1. GET /admission
    let (s, v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::GET,
            "/api/native-main-profiles/admission",
            b"",
            &mut mgr,
            now,
        )
        .unwrap(),
        "admission",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["admissionStatus"], "ready");

    // 2. POST /register (registers profile A from CODEX_HOME/auth.json)
    let (s, v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/register",
            br#"{"label":"work"}"#,
            &mut mgr,
            now,
        )
        .unwrap(),
        "register",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["profile"]["label"], "work");

    // 3. POST /stage -> 4. POST /stage/heartbeat -> 5. POST /stage/finish (registers profile B)
    let (s, stage_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/stage",
            b"{}",
            &mut mgr,
            now,
        )
        .unwrap(),
        "stage",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let stage_id = stage_v["stageId"].as_str().unwrap().to_owned();
    let writer_token = stage_v["writerToken"].as_str().unwrap().to_owned();
    let staging_home = PathBuf::from(stage_v["stagingCodexHome"].as_str().unwrap());

    let hb_body =
        serde_json::json!({ "stageId": stage_id, "writerToken": writer_token }).to_string();
    let (s, _) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/stage/heartbeat",
            hb_body.as_bytes(),
            &mut mgr,
            now + 10_000,
        )
        .unwrap(),
        "heartbeat",
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    fs::write(staging_home.join("auth.json"), &auth_b).expect("write staged B");
    let finish_body = serde_json::json!({
        "stageId": stage_id,
        "writerToken": writer_token,
        "label": "personal",
    })
    .to_string();
    let (s, fin_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/stage/finish",
            finish_body.as_bytes(),
            &mut mgr,
            now + 12_000,
        )
        .unwrap(),
        "finish",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(fin_v["profile"]["label"], "personal");
    assert!(!staging_home.exists(), "staging dir must be scrubbed");

    // 6. POST /stage + POST /stage/cancel
    let (_, st2) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/stage",
            b"{}",
            &mut mgr,
            now + 15_000,
        )
        .unwrap(),
        "stage2",
    )
    .await;
    let cancel_body = serde_json::json!({
        "stageId": st2["stageId"],
        "writerToken": st2["writerToken"],
    })
    .to_string();
    let (s, c_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/stage/cancel",
            cancel_body.as_bytes(),
            &mut mgr,
            now + 16_000,
        )
        .unwrap(),
        "cancel",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(c_v["removed"], true);

    // 7. GET /api/native-main-profiles (list)
    let (s, list_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::GET,
            "/api/native-main-profiles",
            b"",
            &mut mgr,
            now + 20_000,
        )
        .unwrap(),
        "list",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list_v["profiles"].as_array().unwrap().len(), 2);

    // 8. GET /doctor
    let (s, doc_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::GET,
            "/api/native-main-profiles/doctor",
            b"",
            &mut mgr,
            now + 20_000,
        )
        .unwrap(),
        "doctor",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc_v["authStatus"], "ok");
    assert_eq!(doc_v["vaultStatus"], "ok");
    assert_eq!(doc_v["profileCount"], 2);

    // 9. POST /switch to "personal" -> mutates CODEX_HOME/auth.json atomically.
    let (s, sw_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/switch",
            br#"{"target":"personal"}"#,
            &mut mgr,
            now + 25_000,
        )
        .unwrap(),
        "switch",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(sw_v["activeProfile"]["label"], "personal");
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        auth_b
    );

    // 10. POST /recover (noop when clean)
    let (s, rec_v) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/recover",
            b"{}",
            &mut mgr,
            now + 30_000,
        )
        .unwrap(),
        "recover-noop",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rec_v["action"], "noop");

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_profile_switch_respects_external_login_lock_without_mutating_auth_json() {
    let dir = make_temp_dir("lock");
    let codex_home = dir.join("codex-home");
    let state_dir = dir.join("state");
    fs::create_dir_all(&codex_home).expect("mkdir");
    let now = 1_700_000_000_000i64;

    let auth_a = auth_json(
        "acct-a",
        "a@example.com",
        SENTINEL_ACCESS_A,
        SENTINEL_REFRESH_A,
    );
    let auth_b = auth_json(
        "acct-b",
        "b@example.com",
        SENTINEL_ACCESS_B,
        SENTINEL_REFRESH_B,
    );
    fs::write(codex_home.join("auth.json"), &auth_a).expect("write A");

    let mut mgr = NativeProfileManager::new(codex_home.clone(), state_dir.clone());
    mgr.register_active(Some("a"), now).expect("reg A");
    fs::write(codex_home.join("auth.json"), &auth_b).expect("write B");
    mgr.register_active(Some("b"), now + 1).expect("reg B");

    // Simulate another process holding the OS-backed native login lock.
    let lock_file = native_lock_path(&state_dir);
    let foreign_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_file)
        .expect("open lock");
    foreign_lock.try_lock().expect("acquire foreign flock");

    let (status, body) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/switch",
            br#"{"target":"a"}"#,
            &mut mgr,
            now + 10,
        )
        .unwrap(),
        "locked-switch",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "LOCK_BUSY");
    assert_eq!(body["retryable"], true);
    // CODEX_HOME/auth.json must remain byte-for-byte untouched!
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        auth_b
    );
    drop(foreign_lock);

    // After the foreign process exits (lock file still present on disk, OS flock released),
    // switch succeeds cleanly rather than staying permanently wedged.
    let (status_after, _) = read_json_and_assert_no_tokens(
        handle_native_main_profiles_route(
            &Method::POST,
            "/api/native-main-profiles/switch",
            br#"{"target":"a"}"#,
            &mut mgr,
            now + 11,
        )
        .unwrap(),
        "unlocked-switch",
    )
    .await;
    assert_eq!(status_after, StatusCode::OK);
    assert_eq!(
        fs::read_to_string(codex_home.join("auth.json")).unwrap(),
        auth_a
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn crash_at_every_switch_boundary_blocks_admission_and_recovers_forward_or_rollback() {
    let boundaries = [
        NativeSwitchBoundary::JournalPrepared,
        NativeSwitchBoundary::AuthReplaced,
        NativeSwitchBoundary::VaultCommitted,
        NativeSwitchBoundary::RuntimeTransitionPublished,
    ];

    for rollback in [false, true] {
        for crash_at in boundaries {
            let dir = make_temp_dir(&format!("crash-{crash_at:?}-{rollback}"));
            let codex_home = dir.join("codex-home");
            let state_dir = dir.join("state");
            fs::create_dir_all(&codex_home).expect("mkdir");
            let now = 1_700_000_000_000i64;

            let auth_a = auth_json(
                "acct-a",
                "a@example.com",
                SENTINEL_ACCESS_A,
                SENTINEL_REFRESH_A,
            );
            let auth_b = auth_json(
                "acct-b",
                "b@example.com",
                SENTINEL_ACCESS_B,
                SENTINEL_REFRESH_B,
            );
            fs::write(codex_home.join("auth.json"), &auth_a).expect("write A");
            let mut mgr = NativeProfileManager::new(codex_home.clone(), state_dir.clone());
            mgr.register_active(Some("a"), now).expect("reg A");
            fs::write(codex_home.join("auth.json"), &auth_b).expect("write B");
            mgr.register_active(Some("b"), now + 1).expect("reg B");
            // Active is currently "b" (auth_b on disk). Switch to "a" and inject crash.
            let err = mgr
                .switch_profile_with_hook("a", now + 2, |b| {
                    if b == crash_at {
                        Err(NativeProfileError::new("CRASH", "simulated crash", 500))
                    } else {
                        Ok(())
                    }
                })
                .expect_err("crash");
            assert_eq!(err.code, "CRASH");

            // Fresh manager after restart sees pending journal and blocks admission + further switches.
            let mut restarted = NativeProfileManager::new(codex_home.clone(), state_dir.clone());
            assert_eq!(
                restarted.admission_gate,
                NativeAdmissionGate::Blocked {
                    reason: "recovery-pending".to_owned()
                }
            );
            let blocked = restarted
                .switch_profile_with_hook("a", now + 3, |_| Ok(()))
                .expect_err("blocked");
            assert_eq!(blocked.code, "RECOVERY_PENDING");

            // Recover either rolls forward to A or rolls back to B cleanly.
            let rec = restarted.recover(rollback, now + 4).expect("recover");
            assert_eq!(restarted.admission_gate, NativeAdmissionGate::Ready);
            let disk_auth = fs::read_to_string(codex_home.join("auth.json")).unwrap();
            if rollback {
                assert_eq!(rec["action"], "rolled-back");
                assert_eq!(disk_auth, auth_b);
            } else {
                assert_eq!(rec["action"], "rolled-forward");
                assert_eq!(disk_auth, auth_a);
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
