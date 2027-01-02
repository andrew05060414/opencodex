//! Batch 1 read-only Management API integration & TS-parity tests covering System & Runtime,
//! Config & Diagnostics, Usage & Storage, remote redaction, passive invariants, and auth classes.

mod common;
mod p13_batch1_support;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use hyper::{Method, StatusCode};
use ocx_host::attestation;
use ocx_host::auth::capability::{
    LOCAL_CAPABILITY_HEADER, LOCAL_EXPECTED_PID_HEADER, LOCAL_EXPIRES_AT_HEADER,
    LOCAL_NONCE_HEADER, create_local_read_capability,
};
use ocx_host::auth::principal::opencode_catalog_token;
use ocx_host::config::HostConfig;
use ocx_host::state::unix_now_ms;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use common::{TestHome, get_admin_json, make_host_config, spawn_host, start_raw_upstream};
use p13_batch1_support::{
    OrderedJson, TS_PARITY_PROBE_SCRIPT, assert_forged_local_read_rejected,
    assert_no_sensitive_leaks, dir_snapshot, get_status, make_entry, plant_cgate_r1_fixtures,
    plant_runtime_fixtures, send_req, start_r10_ok_upstream, write_json, write_ready_manifest,
};

const ADMIN_TOKEN: &str = "test-admin-token";
const ADMIN_HDR: (&str, &str) = ("authorization", "Bearer test-admin-token");

#[tokio::test]
async fn system_health_status_engine_and_feature_safety_match_ts_contracts() {
    let home = TestHome::new("b1_system");
    let planted_secret = concat!("sk-", "planted-config-999999");
    fs::write(
        home.dir.join("config.json"),
        json!({
            "engine": "rust",
            "port": 10100,
            "providers": { "p1": { "apiKey": planted_secret } }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        home.dir.join("feature-safety.json"),
        r#"{"disabled":["wasm-core","future-flag"]}"#,
    )
    .unwrap();

    let server = spawn_host(&home, make_host_config(1, 1)).await;
    let port = server.port();

    // 1. GET /api/system/health matches TS system-routes.ts fields.
    let health = get_admin_json(port, "/api/system/health").await;
    assert_eq!(health["status"], "ok");
    assert_eq!(health["service"], "opencodex");
    assert_eq!(health["pid"], std::process::id());
    assert!(health["uptime"].as_f64().is_some());
    assert_eq!(health["spendLedger"]["ownership"], "held");
    assert_eq!(health["spendLedger"]["degraded"], false);
    assert_eq!(health["homeLease"]["state"], "held");
    assert_eq!(health["engineSelection"]["requested"], "rust");
    assert_eq!(health["engineSelection"]["engine"], "ts");
    assert_eq!(
        health["engineSelection"]["blockers"][0]["id"],
        "rust-engine"
    );
    assert_eq!(health["coreBrain"]["backend"], "ts-fallback");
    assert_eq!(health["coreBrain"]["abiVersion"], 1);
    assert_no_sensitive_leaks(
        "/api/system/health",
        &health.to_string(),
        &[planted_secret, ADMIN_TOKEN, "/home/", "/Users/"],
    );

    // 2. GET /api/system/status reports runtime state & reflects draining.
    let status = get_admin_json(port, "/api/system/status").await;
    assert_eq!(status["status"], "ok");
    assert_eq!(status["engine"], "ts");
    assert_eq!(status["port"], port);
    assert_eq!(status["providerCount"], 2);
    assert_eq!(status["comboCount"], 1);
    assert_eq!(status["isDraining"], false);
    assert!(
        status["startedAt"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z'))
    );

    // 3. GET /api/system/engine reports active + engineSelection + homeLease.
    let eng = get_admin_json(port, "/api/system/engine").await;
    assert_eq!(eng["active"]["engine"], "ts");
    assert_eq!(eng["active"]["protocol"], "2026-09-25.2");
    assert_eq!(eng["engineSelection"]["requested"], "rust");
    assert_eq!(eng["engineSelection"]["engine"], "ts");
    assert_eq!(eng["engineSelection"]["blockers"][0]["id"], "rust-engine");

    // 4. GET /api/feature-safety matches TS kill-switches.ts (valid + malformed + symlink).
    let fs_ok = get_admin_json(port, "/api/feature-safety").await;
    assert_eq!(fs_ok["file"]["status"], "ok");
    assert_eq!(fs_ok["file"]["unknown"], json!(["future-flag"]));
    assert_eq!(fs_ok["env"]["variable"], "OCX_DISABLE_FEATURES");
    let feats = fs_ok["features"].as_array().unwrap();
    assert_eq!(feats.len(), 8);
    let wasm_feat = feats.iter().find(|f| f["id"] == "wasm-core").unwrap();
    assert_eq!(wasm_feat["disabled"], true);
    assert_eq!(wasm_feat["disabledBy"], json!(["file"]));
    assert_eq!(wasm_feat["takesEffect"], "restart");

    // Malformed JSON still recovers named features (including unicode escape).
    fs::write(
        home.dir.join("feature-safety.json"),
        r#"{"disabled": ["client-writers", "\u006cink-ws",]}"#,
    )
    .unwrap();
    let fs_bad = get_admin_json(port, "/api/feature-safety").await;
    assert_eq!(fs_bad["file"]["status"], "invalid");
    let bad_feats = fs_bad["features"].as_array().unwrap();
    assert_eq!(
        bad_feats
            .iter()
            .find(|f| f["id"] == "client-writers")
            .unwrap()["disabled"],
        true
    );
    assert_eq!(
        bad_feats.iter().find(|f| f["id"] == "link-ws").unwrap()["disabled"],
        true
    );

    // Corrupt config.json yields engineSelectionUnavailable without leaking secrets.
    fs::write(
        home.dir.join("config.json"),
        format!("{{ broken json {planted_secret} /Users/alice/secret alice@example.com"),
    )
    .unwrap();
    let eng_bad = get_admin_json(port, "/api/system/engine").await;
    assert_eq!(eng_bad["engineSelectionUnavailable"], true);
    assert_no_sensitive_leaks(
        "/api/system/engine",
        &eng_bad.to_string(),
        &[planted_secret, "alice@example.com", "/Users/alice"],
    );

    // Draining reflects on /api/system/status.
    server.state.start_draining();
    let draining = get_admin_json(port, "/api/system/status").await;
    assert_eq!(draining["status"], "draining");
    assert_eq!(draining["isDraining"], true);

    server.shutdown().await;
}

#[tokio::test]
async fn system_runtime_local_vs_remote_redaction_and_zero_leaks() {
    let home = TestHome::new("b1_runtime");
    let planted_secret = concat!("sk-", "runtime-leak-888888");
    let planted_posix = "/Users/alice/.opencodex/secret.bin";
    let planted_win = r"C:\Users\alice\AppData\ocx";
    let planted_email = "alice@example.com";

    plant_runtime_fixtures(
        &home.dir,
        planted_posix,
        planted_win,
        planted_email,
        planted_secret,
    );

    let server = spawn_host(&home, make_host_config(1, 1)).await;
    let port = server.port();

    // 1. Direct loopback -> full `scope: "local"` ocx.system-runtime/1 payload.
    let (st, hdrs, body) = send_req(
        port,
        Method::GET,
        "/api/system/runtime",
        &[ADMIN_HDR],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs["cache-control"], "no-store");
    let raw_local = String::from_utf8(body.to_vec()).unwrap();
    let local: Value = serde_json::from_str(&raw_local).unwrap();
    assert_eq!(local["schema"], "ocx.system-runtime/1");
    assert_eq!(local["schemaVersion"], 1);
    assert_eq!(local["scope"], "local");
    assert_eq!(local["source"], "proxy");
    assert_eq!(local["partial"], false);
    assert_eq!(local["engine"]["active"]["engine"], "ts");
    assert_eq!(local["engine"]["selection"]["requested"], "rust");
    assert_eq!(
        local["engine"]["selection"]["blockers"][0]["id"],
        "rust-engine"
    );
    assert_eq!(local["engine"]["homeLease"]["state"], "held");
    assert_eq!(local["helpers"]["remoteLink"]["role"], "home");
    assert_eq!(local["helpers"]["remoteLink"]["totalLinks"], 2);
    assert_eq!(local["helpers"]["remoteLink"]["ocxChildCount"], 1);
    assert_eq!(local["helpers"]["remoteLink"]["fullChildCount"], 1);
    assert_eq!(local["storage"]["manifestStatus"], "ready");
    assert_eq!(local["storage"]["recordedStoreCount"], 2);
    assert_eq!(local["storage"]["formatVersions"]["config"], 2);
    assert_eq!(local["update"]["job"]["status"], "succeeded");
    assert_eq!(local["update"]["job"]["targetVersion"], "2.101.0");
    assert_eq!(local["update"]["rollback"]["journalStatus"], "known");
    assert_eq!(local["update"]["rollback"]["phase"], "probation");
    assert_eq!(local["update"]["rollback"]["eligible"], true);
    assert_no_sensitive_leaks(
        "runtime local",
        &raw_local,
        &[
            planted_secret,
            planted_posix,
            planted_win,
            planted_email,
            ADMIN_TOKEN,
        ],
    );

    // 2. Forwarded / proxied requests -> `200 OK` with strictly reduced `scope: "remote"`.
    for (hdr, val) in [
        ("x-forwarded-for", "203.0.113.10"),
        ("cf-connecting-ip", "198.51.100.7"),
        ("via", "1.1 edge-proxy"),
        ("true-client-ip", "198.51.100.8"),
        ("tailscale-user-login", "alice@example.com"),
    ] {
        let (st, _, body) = send_req(
            port,
            Method::GET,
            "/api/system/runtime",
            &[ADMIN_HDR, (hdr, val)],
            Bytes::new(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "header {hdr}");
        let raw = String::from_utf8(body.to_vec()).unwrap();
        let remote: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(remote["scope"], "remote", "header {hdr}");
        assert!(remote["engine"].get("homeLease").is_none());
        assert_eq!(
            remote["engine"]["selection"],
            json!({ "status": "ok", "engine": "ts", "blockerCount": 1 })
        );
        assert!(remote["wasm"].get("manifest").is_none());
        assert!(remote["wasm"].get("responsibilities").is_none());
        assert!(remote["helpers"].get("ownedProcesses").is_none());
        assert!(remote["helpers"].get("remoteLink").is_none());
        assert_eq!(remote["helpers"]["remoteLinkRole"], "home");
        assert!(remote["storage"].get("formatVersions").is_none());
        assert!(remote["storage"].get("writtenBy").is_none());
        assert!(remote["update"].get("installer").is_none());
        assert!(remote["update"].get("rollback").is_none());
        assert_eq!(remote["update"]["jobStatus"], "succeeded");
        assert_eq!(remote["update"]["rollbackEligible"], true);
        assert_no_sensitive_leaks(
            "runtime remote",
            &raw,
            &[
                planted_secret,
                planted_posix,
                planted_win,
                planted_email,
                ADMIN_TOKEN,
            ],
        );
    }

    // 3. `local-read-capability` succeeds once on `/api/system/runtime` with local scope + proof.
    let secret = ocx_host::identity::read_runtime_port(&home.dir)
        .expect("runtime-port.json")
        .attestation_secret;
    let pid = std::process::id();
    let pid_s = pid.to_string();
    let exp = unix_now_ms() + 8_000;
    let exp_s = exp.to_string();
    let nonce = attestation::create_secret().unwrap();
    let cap = create_local_read_capability(
        &secret,
        &nonce,
        "GET",
        "/api/system/runtime",
        pid,
        port,
        exp,
    )
    .unwrap();
    let cap_hdrs = [
        (LOCAL_EXPECTED_PID_HEADER, pid_s.as_str()),
        (LOCAL_NONCE_HEADER, nonce.as_str()),
        (LOCAL_EXPIRES_AT_HEADER, exp_s.as_str()),
        (LOCAL_CAPABILITY_HEADER, cap.as_str()),
    ];
    let (st, hdrs, body) = send_req(
        port,
        Method::GET,
        "/api/system/runtime",
        &cap_hdrs,
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(hdrs.contains_key(attestation::PROOF_HEADER));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["scope"],
        "local"
    );
    // Replay rejected 401.
    assert_eq!(
        get_status(port, "/api/system/runtime", &cap_hdrs).await,
        StatusCode::UNAUTHORIZED
    );

    server.shutdown().await;

    // 4. Declared `dashboardTrustedProxy` on `127.0.0.1` reduces runtime to `scope: "remote"`.
    let proxy_home = TestHome::new("b1_runtime_proxy");
    let proxy_cfg = HostConfig {
        dashboard_trusted_proxy: Some(json!({
            "origin": "https://dash.example.com",
            "proxyAddresses": ["127.0.0.1"]
        })),
        ..HostConfig::default()
    };
    let proxy_srv = spawn_host(&proxy_home, proxy_cfg).await;
    let body = get_admin_json(proxy_srv.port(), "/api/system/runtime").await;
    assert_eq!(body["scope"], "remote");
    proxy_srv.shutdown().await;
}

#[tokio::test]
async fn config_schema_diagnostics_and_passive_zero_outbound_invariant() {
    let home = TestHome::new("b1_cfg_diag");
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&upstream_hits);
    let upstream_port = start_raw_upstream(move |mut sock, _req| {
        let h = Arc::clone(&hits_clone);
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await;
        }
    })
    .await;

    let mut cfg = make_host_config(upstream_port, upstream_port);
    let planted_api_key = concat!("sk-", "live-CFGSECRET-012345");
    cfg.providers.get_mut("p1").unwrap().api_key = Some(planted_api_key.into());
    cfg.providers.get_mut("p1").unwrap().base_url =
        format!("http://127.0.0.1:{upstream_port}/v1?api_key=qs-secret");
    cfg.api_keys = vec![concat!("ocx_data_", "SECRET_KEY_999").into()];

    write_ready_manifest(&home.dir, json!({ "config": { "format": 2 } }));

    let server = spawn_host(&home, cfg).await;
    let port = server.port();
    let before = dir_snapshot(&home.dir);

    let config_resp = get_admin_json(port, "/api/config").await;
    assert_eq!(config_resp["defaultProvider"], "p1");
    assert_eq!(config_resp["codexAutoStart"], true);
    assert_eq!(config_resp["oauthOpenBrowser"], true);
    assert_eq!(config_resp["showCodexCredits"], false);
    assert_eq!(config_resp["providers"]["p1"]["hasApiKey"], true);
    assert_eq!(
        config_resp["providers"]["p1"]["baseUrl"],
        format!("http://127.0.0.1:{upstream_port}/v1")
    );
    assert!(config_resp.get("combos").is_none());
    assert!(config_resp.get("apiKeys").is_none());
    assert_no_sensitive_leaks(
        "/api/config",
        &config_resp.to_string(),
        &[
            planted_api_key,
            "qs-secret",
            "SECRET_KEY_999",
            "\"apiKey\"",
            ADMIN_TOKEN,
        ],
    );

    let schema = get_admin_json(port, "/api/config/schema-version").await;
    assert_eq!(schema["configSchemaVersion"], 2);
    assert_eq!(schema["stateManifestSchema"], 1);
    assert_eq!(schema["managementRoutesSchemaVersion"], 1);
    assert_eq!(schema["manifestStatus"], "ready");
    assert_eq!(schema["recordedConfigFormat"], 2);

    let diag = get_admin_json(port, "/api/diagnostics/summary").await;
    assert_eq!(diag["status"], "ok");
    assert_eq!(diag["outboundCalls"], 0);
    assert_eq!(diag["config"]["providerCount"], 2);
    assert_eq!(diag["config"]["comboCount"], 1);
    assert_eq!(diag["runtime"]["isDraining"], false);
    assert_eq!(diag["runtime"]["packageStatus"], "ok");
    assert_no_sensitive_leaks(
        "/api/diagnostics/summary",
        &diag.to_string(),
        &[
            planted_api_key,
            ADMIN_TOKEN,
            &home.dir.to_string_lossy(),
            "/tmp/",
        ],
    );

    // Passive invariant: zero upstream calls and zero filesystem changes in OPENCODEX_HOME.
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(dir_snapshot(&home.dir), before);

    server.shutdown().await;
}

#[tokio::test]
async fn usage_summary_recent_and_storage_summary_contracts() {
    let home = TestHome::new("b1_usage_storage");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day_ms = Duration::from_secs(86_400).as_millis() as i64;

    let initial = [
        make_entry("req-old", now_ms - day_ms * 10, "p1", "m1", 100),
        make_entry("req-today-1", now_ms - 10_000, "p1", "m1", 20),
        make_entry("req-today-2", now_ms - 5_000, "p2", "m2", 30),
    ];
    let mut jsonl: String = initial
        .iter()
        .map(|e| serde_json::to_string(e).unwrap() + "\n")
        .collect();
    jsonl.push_str("{broken-line}\n");
    fs::write(home.dir.join("usage.jsonl"), &jsonl).unwrap();

    fs::create_dir_all(home.dir.join("usage-segments")).unwrap();
    fs::write(
        home.dir
            .join("usage-segments")
            .join("0001-0002.1.jsonl.zst"),
        b"fake-zst",
    )
    .unwrap();
    fs::write(
        home.dir
            .join("usage-segments")
            .join("0003-0004.1.pending.jsonl"),
        b"{}\n",
    )
    .unwrap();
    write_ready_manifest(&home.dir, json!({ "config": { "format": 2 } }));

    let server = spawn_host(&home, make_host_config(1, 1)).await;
    let port = server.port();

    // 1. GET /api/usage/summary matches /api/usage totals and exposes loadStats.
    let all = get_admin_json(port, "/api/usage/summary?range=all&surface=all").await;
    let legacy = get_admin_json(port, "/api/usage?range=all&surface=all").await;
    assert_eq!(all["summary"], legacy["summary"]);
    assert_eq!(all["summary"]["requests"], 3);
    assert_eq!(all["loadStats"]["loadedLines"], 3);
    assert_eq!(all["loadStats"]["malformedLines"], 1);
    assert_eq!(all["loadStats"]["skippedLines"], 1);

    let today = get_admin_json(port, "/api/usage/summary?range=today").await;
    assert_eq!(today["summary"]["requests"], 2);

    for bad_q in [
        "?range=90d",
        "?range=7d&range=30d",
        "?surface=codex",
        "?range=%ZZ",
    ] {
        assert_eq!(
            get_status(port, &format!("/api/usage/summary{bad_q}"), &[ADMIN_HDR]).await,
            StatusCode::BAD_REQUEST,
            "{bad_q}"
        );
    }

    // 2. GET /api/usage/recent is newest-first, bounded, filterable, and secret-free.
    let recent = get_admin_json(port, "/api/usage/recent?limit=2").await;
    assert_eq!(recent["limit"], 2);
    assert_eq!(recent["total"], 3);
    assert_eq!(recent["matched"], 3);
    assert_eq!(recent["returned"], 2);
    assert_eq!(recent["truncated"], true);
    assert_eq!(recent["entries"][0]["requestId"], "req-today-2");
    assert_eq!(recent["entries"][1]["requestId"], "req-today-1");
    assert_no_sensitive_leaks(
        "/api/usage/recent",
        &recent.to_string(),
        &["extra-leak-999999", "rawSecret", ADMIN_TOKEN],
    );

    let filtered = get_admin_json(port, "/api/usage/recent?provider=p2&model=m2").await;
    assert_eq!(filtered["returned"], 1);
    assert_eq!(filtered["entries"][0]["requestId"], "req-today-2");

    for bad_q in [
        "?limit=0",
        "?limit=201",
        "?limit=abc",
        "?limit=5&limit=10",
        "?limit=%ZZ",
        "?provider=",
    ] {
        assert_eq!(
            get_status(port, &format!("/api/usage/recent{bad_q}"), &[ADMIN_HDR]).await,
            StatusCode::BAD_REQUEST,
            "{bad_q}"
        );
    }

    // 3. GET /api/storage/summary is passive, 0-outbound, and leaks zero paths.
    let before = dir_snapshot(&home.dir);
    let storage = get_admin_json(port, "/api/storage/summary").await;
    assert_eq!(storage["outboundCalls"], 0);
    assert!(storage["total"]["bytes"].as_u64().unwrap() >= jsonl.len() as u64);
    assert_eq!(storage["usageLedger"]["exists"], true);
    assert_eq!(storage["usageLedger"]["plainBytes"], jsonl.len() as u64);
    assert_eq!(storage["usageLedger"]["compressedParts"], 1);
    assert_eq!(storage["usageLedger"]["waitingFiles"], 1);
    assert_eq!(storage["stateManifest"]["status"], "ready");
    assert_eq!(storage["stateManifest"]["recordedStoreCount"], 1);
    assert_eq!(dir_snapshot(&home.dir), before);
    assert_no_sensitive_leaks(
        "/api/storage/summary",
        &storage.to_string(),
        &[
            &home.dir.to_string_lossy(),
            "/tmp/",
            "/home/",
            "/Users/",
            ADMIN_TOKEN,
        ],
    );

    server.shutdown().await;
}

#[tokio::test]
async fn auth_classes_and_unported_501_are_enforced_across_batch1() {
    let home = TestHome::new("b1_auth");
    let server = spawn_host(&home, make_host_config(1, 1)).await;
    let port = server.port();

    let batch1_paths = [
        "/api/system/status",
        "/api/system/health",
        "/api/system/runtime",
        "/api/system/engine",
        "/api/feature-safety",
        "/api/config",
        "/api/config/schema-version",
        "/api/diagnostics/summary",
        "/api/usage/summary",
        "/api/usage/recent",
        "/api/storage/summary",
    ];
    let catalog_hdr = format!("Bearer {}", opencode_catalog_token(ADMIN_TOKEN));

    for path in batch1_paths {
        assert_eq!(
            get_status(port, path, &[]).await,
            StatusCode::UNAUTHORIZED,
            "unauth {path}"
        );
        assert_eq!(
            get_status(port, path, &[(AUTHORIZATION.as_str(), &catalog_hdr)]).await,
            StatusCode::UNAUTHORIZED,
            "catalog token {path}"
        );
    }

    // Registered unported write routes still return canonical 501 `engine_route_unported` without Retry-After.
    for (method, path) in [
        (Method::PUT, "/api/feature-safety"),
        (Method::PUT, "/api/config"),
        (Method::POST, "/api/sync"),
    ] {
        let (st, hdrs, body) = send_req(
            port,
            method.clone(),
            path,
            &[ADMIN_HDR],
            Bytes::from_static(b"{}"),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED, "{method} {path}");
        assert!(!hdrs.contains_key(RETRY_AFTER), "{method} {path}");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
            "engine_route_unported"
        );
    }

    server.shutdown().await;
}

#[tokio::test]
async fn live_rust_responses_match_typescript_authority_outputs() {
    let home = TestHome::new("b1_ts_parity");
    fs::write(
        home.dir.join("feature-safety.json"),
        r#"{"disabled":["wasm-core","client-writers","future-toggle"]}"#,
    )
    .unwrap();
    fs::write(
        home.dir.join("config.json"),
        json!({ "engine": "rust", "port": 10100, "providers": {} }).to_string(),
    )
    .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let _ = symlink("/etc/hosts", home.dir.join("symlink-probe.json"));
    }

    let server = spawn_host(&home, make_host_config(9, 10)).await;
    let port = server.port();

    let rust_safety = get_admin_json(port, "/api/feature-safety").await;
    let rust_health = get_admin_json(port, "/api/system/health").await;
    let rust_config = get_admin_json(port, "/api/config").await;

    let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    match common::process::command("bun")
        .args(["-e", TS_PARITY_PROBE_SCRIPT])
        .current_dir(&repo_root)
        .env("OPENCODEX_HOME", &home.dir)
        .output()
    {
        Ok(output) => {
            assert!(
                output.status.success(),
                "bun TS probe failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let ts_json: Value = serde_json::from_slice(&output.stdout).expect("valid TS JSON");

            assert_eq!(rust_safety, ts_json["featureSafety"]);
            assert_eq!(rust_health["engineSelection"], ts_json["engineSelection"]);
            for key in [
                "port",
                "hostname",
                "defaultProvider",
                "codexAutoStart",
                "oauthOpenBrowser",
                "showCodexCredits",
            ] {
                assert_eq!(rust_config[key], ts_json["config"][key], "config.{key}");
            }
            for prov in ["p1", "p2"] {
                for field in [
                    "adapter",
                    "baseUrl",
                    "hasApiKey",
                    "hasHeaders",
                    "allowPrivateNetwork",
                    "authMode",
                ] {
                    assert_eq!(
                        rust_config["providers"][prov][field],
                        ts_json["config"]["providers"][prov][field],
                        "providers.{prov}.{field}"
                    );
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: bun binary not available on PATH");
        }
        Err(err) => panic!("run bun TS authority probe: {err}"),
    }

    // Symlink in feature-safety.json fails closed as unreadable (never dereferenced).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let _ = fs::remove_file(home.dir.join("feature-safety.json"));
        symlink("/etc/hosts", home.dir.join("feature-safety.json")).unwrap();
        let sym_safety = get_admin_json(port, "/api/feature-safety").await;
        assert_eq!(sym_safety["file"]["status"], "unreadable");
    }

    server.shutdown().await;
}

#[tokio::test]
async fn cgate_r1_redaction_symlink_traversal_oversize_sqlite_and_cap_regressions() {
    let home = TestHome::new("b1_cgate_r1");
    let tok_sess = concat!(
        "ocx_session_",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    let tok_data = concat!("ocx_data_", "0123456789abcdef0123456789abcdef01234567");
    let tok_relay = concat!(
        "ocx_hub_relay_",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    let tok_rw = concat!("ocxrw_", "ccccccccccccccccccccccccccccccccccccccccccc");
    let tok_sk = concat!("sk-", "unknown-feature-secret-999999");

    // 1. Sensitive tokens in config.json engine + feature-safety.json unknown + usage.jsonl fields.
    plant_cgate_r1_fixtures(&home.dir, tok_sess, tok_data, tok_relay, tok_rw, tok_sk);

    // 2. Symlinked parent dirs `link/` and `update/` must fail closed without dereferencing.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let ext = TestHome::new("b1_ext_target");
        fs::write(ext.dir.join("links.json"), r#"{"links":[{"id":"ext"}]}"#).unwrap();
        fs::write(
            ext.dir.join("journal.json"),
            r#"{"schema":1,"kind":"update","phase":"probation"}"#,
        )
        .unwrap();
        symlink(&ext.dir, home.dir.join("link")).unwrap();
        symlink(&ext.dir, home.dir.join("update")).unwrap();

        let server = spawn_host(&home, make_host_config(1, 1)).await;
        let port = server.port();

        let rt = get_admin_json(port, "/api/system/runtime").await;
        assert_eq!(rt["helpers"]["remoteLink"]["status"], "unavailable");
        assert_eq!(rt["update"]["rollback"]["journalStatus"], "unreadable");

        let eng = get_admin_json(port, "/api/system/engine").await;
        let health = get_admin_json(port, "/api/system/health").await;
        let safety = get_admin_json(port, "/api/feature-safety").await;
        let recent = get_admin_json(port, "/api/usage/recent?limit=5").await;
        let storage = get_admin_json(port, "/api/storage/summary").await;

        assert_no_sensitive_leaks(
            "cgate r1 all payloads",
            &format!("{rt}{eng}{health}{safety}{recent}{storage}"),
            &[
                tok_sess,
                tok_data,
                tok_relay,
                tok_rw,
                tok_sk,
                "/Users/alice",
                "alice@example.com",
            ],
        );
        assert_eq!(storage["scanTruncated"], true);
        assert!(!home.dir.join("probe.sqlite-wal").exists());
        assert!(!home.dir.join("probe.sqlite-shm").exists());

        // 3. Oversized (>64 KiB) feature-safety.json and (>256 KiB) state-manifest.json fail closed.
        fs::write(home.dir.join("feature-safety.json"), "a".repeat(70 * 1024)).unwrap();
        fs::write(home.dir.join("state-manifest.json"), "a".repeat(260 * 1024)).unwrap();
        assert_eq!(
            get_admin_json(port, "/api/feature-safety").await["file"]["status"],
            "unreadable"
        );
        let rt_over = get_admin_json(port, "/api/system/runtime").await;
        assert_eq!(rt_over["partial"], true);
        assert_eq!(rt_over["sections"]["storage"], "error");

        // 4. LocalReadCapability is rejected on `management`-only Batch 1 routes (even with real HMAC).
        assert_forged_local_read_rejected(
            &home.dir,
            port,
            &[
                "/api/system/status",
                "/api/system/engine",
                "/api/diagnostics/summary",
                "/api/usage/recent",
                "/api/storage/summary",
            ],
        )
        .await;
        server.shutdown().await;
    }
}

#[tokio::test]
async fn r10_config_and_system_health_key_order_and_state_parity() {
    let home = TestHome::new("b1_r10_parity");
    let upstream_port = start_r10_ok_upstream().await;

    let server = spawn_host(&home, make_host_config(upstream_port, upstream_port)).await;
    let port = server.port();

    // 1. GET /api/config emits keys in exact TS `safeConfigDTO` order.
    let (st, _, cfg_bytes) =
        send_req(port, Method::GET, "/api/config", &[ADMIN_HDR], Bytes::new()).await;
    assert_eq!(st, StatusCode::OK);
    let cfg_ordered = OrderedJson::parse(&cfg_bytes);
    assert_eq!(
        cfg_ordered.keys(),
        vec![
            "port",
            "hostname",
            "defaultProvider",
            "codexAutoStart",
            "oauthOpenBrowser",
            "showCodexCredits",
            "providers",
        ]
    );

    // 2. GET /api/system/health before any turn: exact key order, writerEpoch=1, initialized=false.
    let (st, _, health_before_bytes) = send_req(
        port,
        Method::GET,
        "/api/system/health",
        &[ADMIN_HDR],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let health_ordered = OrderedJson::parse(&health_before_bytes);
    assert_eq!(
        health_ordered.keys(),
        vec![
            "status",
            "service",
            "version",
            "uptime",
            "pid",
            "spendLedger",
            "homeLease",
            "engineSelection",
            "coreBrain",
        ]
    );
    assert_eq!(
        health_ordered.get("spendLedger").keys(),
        vec![
            "ownership",
            "initialized",
            "configured",
            "degraded",
            "persistFailures",
            "corruptRecords",
        ]
    );
    assert_eq!(
        health_ordered.get("homeLease").keys(),
        vec!["state", "writerEpoch", "engineSwitchBlocked"]
    );
    assert_eq!(
        health_ordered.get("engineSelection").keys(),
        vec!["requested", "engine", "blockers"]
    );
    assert_eq!(
        health_ordered.get("coreBrain").keys(),
        vec!["backend", "abiVersion", "wasmEnabled", "fallbackReason"]
    );
    let health_before: Value = serde_json::from_slice(&health_before_bytes).unwrap();
    assert_eq!(health_before["homeLease"]["state"], "held");
    assert_eq!(health_before["homeLease"]["writerEpoch"], 1);
    assert_eq!(
        health_before["homeLease"]["engineSwitchBlocked"],
        Value::Null
    );
    assert_eq!(health_before["spendLedger"]["ownership"], "held");
    assert_eq!(health_before["spendLedger"]["initialized"], false);

    // 3. Dispatch a real upstream turn: spendLedger.initialized transitions to true.
    let turn_body = json!({
        "model": "p1/m1",
        "input": "hello",
        "stream": false
    })
    .to_string();
    let (turn_st, _, _) = send_req(
        port,
        Method::POST,
        "/v1/responses",
        &[(CONTENT_TYPE.as_str(), "application/json")],
        Bytes::from(turn_body),
    )
    .await;
    assert_eq!(turn_st, StatusCode::OK);

    let health_after = get_admin_json(port, "/api/system/health").await;
    assert_eq!(health_after["homeLease"]["state"], "held");
    assert_eq!(health_after["homeLease"]["writerEpoch"], 1);
    assert_eq!(health_after["spendLedger"]["ownership"], "held");
    assert_eq!(health_after["spendLedger"]["initialized"], true);

    // 4. Releasing the home lock resets writerEpoch to null and initialized to false.
    server.state.release_home_lock();
    let health_unheld = get_admin_json(port, "/api/system/health").await;
    assert_eq!(health_unheld["homeLease"]["state"], "unheld");
    assert_eq!(health_unheld["homeLease"]["writerEpoch"], Value::Null);
    assert_eq!(health_unheld["spendLedger"]["ownership"], "unheld");
    assert_eq!(health_unheld["spendLedger"]["initialized"], false);

    // 5. Hyphenated `home-lock-unsupported` descriptor + blocker key order + released/bounds checks.
    write_json(
        home.dir.join("home-lease.json"),
        &json!({
            "writerEpoch": 4,
            "engineSwitchBlocked": "home-lock-unsupported",
            "released": false
        }),
    );
    let (st, _, unsup_bytes) = send_req(
        port,
        Method::GET,
        "/api/system/health",
        &[ADMIN_HDR],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let unsup_ordered = OrderedJson::parse(&unsup_bytes);
    assert_eq!(
        unsup_ordered
            .get("engineSelection")
            .get("blockers")
            .index(0)
            .keys(),
        vec!["kind", "id", "message"]
    );
    let health_unsupported: Value = serde_json::from_slice(&unsup_bytes).unwrap();
    assert_eq!(health_unsupported["homeLease"]["state"], "unsupported");
    assert_eq!(health_unsupported["homeLease"]["writerEpoch"], 4);
    assert_eq!(
        health_unsupported["homeLease"]["engineSwitchBlocked"],
        "home-lock-unsupported"
    );
    assert_eq!(
        health_unsupported["engineSelection"]["blockers"][0]["id"],
        "home-lock-unsupported"
    );

    // Released or stale descriptor while unheld must report writerEpoch=null.
    write_json(
        home.dir.join("home-lease.json"),
        &json!({
            "writerEpoch": 4,
            "engineSwitchBlocked": "home-lock-unsupported",
            "released": true
        }),
    );
    let health_released = get_admin_json(port, "/api/system/health").await;
    assert_eq!(health_released["homeLease"]["state"], "unheld");
    assert_eq!(health_released["homeLease"]["writerEpoch"], Value::Null);
    assert_eq!(
        health_released["homeLease"]["engineSwitchBlocked"],
        Value::Null
    );

    // Out-of-range writerEpoch (>= 2^48) is rejected per TS `isWriterEpoch`.
    write_json(
        home.dir.join("home-lease.json"),
        &json!({
            "writerEpoch": 1i64 << 48,
            "engineSwitchBlocked": "home-lock-unsupported",
            "released": false
        }),
    );
    let health_oob = get_admin_json(port, "/api/system/health").await;
    assert_eq!(health_oob["homeLease"]["state"], "unsupported");
    assert_eq!(health_oob["homeLease"]["writerEpoch"], Value::Null);

    server.shutdown().await;
}
