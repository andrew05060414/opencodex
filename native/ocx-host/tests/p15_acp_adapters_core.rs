//! Integration & negative security tests for Shared CLI Child Harness, P15-22 (`antigravity-acp`),
//! and P15-23 (`mistral-vibe-acp`).

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ocx_host::acp_adapters::antigravity::{
    AGY_LOGIN_REQUIRED_CODE, AGY_QUOTA_EXHAUSTED_CODE, AccountPoolStrategy, AgyAccountPool,
    AgyAccountRecord, AgyAttemptOutcome, DEFAULT_QUOTA_COOLDOWN_MS, MAX_QUOTA_COOLDOWN_MS,
    PoolAccount, PoolDecision, PoolRequest, build_agy_acp_env, is_corrupted_thinking_signature,
    quota_cooldown_until, run_across_agy_accounts, select_pool_account,
};
use ocx_host::acp_adapters::child_process::{ChildSpawnSpec, ManagedChild};
use ocx_host::acp_adapters::env_scrub::{
    EgressMode, EnvScrubConfig, build_scrubbed_env, capture_current_process_env,
};
use ocx_host::acp_adapters::mistral_vibe::{
    VIBE_ACP_INTERACTIVE_ONLY, VIBE_ACP_LOCAL_ONLY, VIBE_ACP_PAID_API_FALLBACK_FORBIDDEN,
    VibeEnvOptions, VibeFailureKind, VibePolicySignals, build_vibe_acp_env, classify_vibe_failure,
    evaluate_vibe_policy, verify_vibe_child_env_clean,
};
use ocx_host::acp_adapters::session_pool::{
    ClaimRequest, CliSessionPool, PooledSessionEntry, ResumeRefusalReason, SessionFingerprint,
    SessionPoolConfig, sha256_hex,
};
use ocx_host::acp_adapters::stderr_cap::{BoundedStderrLineScanner, StderrRingBuffer};

fn unique_tmp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ocx-p15-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn canary_host_env() -> BTreeMap<String, String> {
    let mut env = capture_current_process_env();
    env.insert("OPENAI_API_KEY".into(), "canary-openai-secret-9991".into());
    env.insert(
        "ANTHROPIC_API_KEY".into(),
        "canary-anthropic-secret-9992".into(),
    );
    env.insert(
        "MISTRAL_API_KEY".into(),
        "canary-mistral-secret-9993".into(),
    );
    env.insert("GEMINI_API_KEY".into(), "canary-gemini-secret-9994".into());
    env.insert("XAI_API_KEY".into(), "canary-xai-secret-9995".into());
    env.insert(
        "OPENCODEX_ADMIN_TOKEN".into(),
        "canary-ocx-admin-9996".into(),
    );
    env.insert(
        "OCX_INTERNAL_SECRET".into(),
        "canary-ocx-internal-9997".into(),
    );
    env.insert("GITHUB_TOKEN".into(), "canary-gh-token-9998".into());
    env.insert("CUSTOM_OAUTH_TOKEN".into(), "canary-oauth-9999".into());
    env
}

#[cfg(unix)]
#[test]
fn real_child_process_never_inherits_canary_secrets() {
    let tmp = unique_tmp_dir("canary-env");
    let host_env = canary_host_env();
    let scrubbed = build_scrubbed_env(
        &host_env,
        &EnvScrubConfig::standard(tmp.to_string_lossy().into_owned()),
    );

    let spec = ChildSpawnSpec::new("/usr/bin/env", vec![], scrubbed);
    let mut child = ManagedChild::spawn(&spec).expect("spawn env");
    let mut lines = Vec::new();
    while let Some(line) = child.read_line_bounded(64 * 1024).expect("read stdout") {
        lines.push(line);
    }
    let status = child.wait().expect("wait env");
    assert!(status.success());
    let joined = lines.join("\n");
    for canary in [
        "canary-openai-secret-9991",
        "canary-anthropic-secret-9992",
        "canary-mistral-secret-9993",
        "canary-gemini-secret-9994",
        "canary-xai-secret-9995",
        "canary-ocx-admin-9996",
        "canary-ocx-internal-9997",
        "canary-gh-token-9998",
        "canary-oauth-9999",
    ] {
        assert!(
            !joined.contains(canary),
            "child process leaked canary secret: {canary}"
        );
    }
    assert!(joined.contains("NO_COLOR=1"));

    // Mixed-case Windows host keys (Path, SystemRoot, ComSpec) must survive env_clear scrubbing,
    // while mixed-case provider secrets remain scrubbed.
    let mut win_host = BTreeMap::new();
    win_host.insert("Path".into(), r"C:\Windows\System32".into());
    win_host.insert("SystemRoot".into(), r"C:\Windows".into());
    win_host.insert("ComSpec".into(), r"C:\Windows\System32\cmd.exe".into());
    win_host.insert("OpenAi_Api_Key".into(), "canary-mixed-case-secret".into());
    let win_scrubbed = build_scrubbed_env(&win_host, &EnvScrubConfig::standard(r"C:\Temp\ocx"));
    assert_eq!(
        win_scrubbed.get("PATH").map(String::as_str),
        Some(r"C:\Windows\System32")
    );
    assert_eq!(
        win_scrubbed.get("SYSTEMROOT").map(String::as_str),
        Some(r"C:\Windows")
    );
    assert_eq!(
        win_scrubbed.get("COMSPEC").map(String::as_str),
        Some(r"C:\Windows\System32\cmd.exe")
    );
    assert!(!win_scrubbed.values().any(|v| v.contains("canary")));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn noisy_stderr_child_is_bounded_without_oom_and_keeps_tail() {
    let tmp = unique_tmp_dir("stderr-cap");
    let scrubbed = build_scrubbed_env(
        &capture_current_process_env(),
        &EnvScrubConfig::standard(tmp.to_string_lossy().into_owned()),
    );
    // Emit > 512 KiB of stderr noise followed by a distinct tail marker.
    let script = "i=0; while [ $i -lt 512 ]; do printf '%01024d\\n' $i >&2; i=$((i+1)); done; printf 'TAIL-MARKER-END\\n' >&2";
    let spec = ChildSpawnSpec::new("/bin/sh", vec!["-c".into(), script.into()], scrubbed)
        .with_stderr_cap(4096);
    let mut child = ManagedChild::spawn(&spec).expect("spawn noisy child");
    let status = child.wait().expect("wait noisy child");
    assert!(status.success());

    let snap = child.stderr_snapshot();
    assert!(snap.truncated());
    assert!(snap.total_received() > 500_000);
    assert!(snap.len() <= 4096);
    assert!(snap.to_lossy_string().contains("TAIL-MARKER-END"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
fn unix_pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::PathBuf::from(format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "portable POSIX signal-0 liveness probe on non-Linux Unix tests"
        )]
        fn probe(pid: u32) -> bool {
            let pid_arg = pid.to_string();
            for bin in ["/bin/kill", "/usr/bin/kill"] {
                if let Ok(status) = std::process::Command::new(bin)
                    .args(["-s", "0", "--", &pid_arg])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                {
                    return status.success();
                }
            }
            false
        }
        probe(pid)
    }
}

#[cfg(unix)]
#[test]
fn dropping_managed_child_kills_entire_process_tree() {
    let tmp = unique_tmp_dir("kill-tree");
    let scrubbed = build_scrubbed_env(
        &capture_current_process_env(),
        &EnvScrubConfig::standard(tmp.to_string_lossy().into_owned()),
    );
    // Parent spawns a background sleeping grandchild, prints grandchild PID, then sleeps.
    let script = "sleep 30 & gpid=$!; echo $gpid; sleep 30";
    let spec = ChildSpawnSpec::new("/bin/sh", vec!["-c".into(), script.into()], scrubbed);
    let mut child = ManagedChild::spawn(&spec).expect("spawn tree");
    let grandchild_pid: u32 = child
        .read_line_bounded(1024)
        .expect("read gpid")
        .expect("gpid line")
        .trim()
        .parse()
        .expect("parse gpid");
    assert!(
        unix_pid_alive(grandchild_pid),
        "grandchild PID {grandchild_pid} must be alive before drop"
    );

    // Dropping child must kill both parent and grandchild via process group.
    drop(child);

    let mut alive = true;
    for _ in 0..30 {
        if !unix_pid_alive(grandchild_pid) {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !alive,
        "grandchild PID {grandchild_pid} survived ManagedChild drop"
    );

    // Calling is_alive() after direct child exits must NOT prevent Drop from killing a grandchild.
    let zombie_script = "sleep 30 & echo $!; exit 0";
    let zspec = ChildSpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), zombie_script.into()],
        build_scrubbed_env(
            &capture_current_process_env(),
            &EnvScrubConfig::standard(tmp.to_string_lossy().into_owned()),
        ),
    );
    let mut zchild = ManagedChild::spawn(&zspec).expect("spawn zombie tree");
    let zgpid: u32 = zchild
        .read_line_bounded(1024)
        .expect("read zgpid")
        .expect("zgpid line")
        .trim()
        .parse()
        .expect("parse zgpid");
    assert!(
        unix_pid_alive(zgpid),
        "grandchild PID {zgpid} must be alive before is_alive + drop"
    );
    // Wait until direct child exits as zombie, then poll is_alive() before Drop.
    for _ in 0..30 {
        if !zchild.is_alive() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(zchild);
    let mut zalive = true;
    for _ in 0..30 {
        if !unix_pid_alive(zgpid) {
            zalive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !zalive,
        "grandchild PID {zgpid} survived after is_alive() + ManagedChild drop"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn stderr_ring_and_line_scanner_handle_oversized_and_multibyte_chunks() {
    let mut ring = StderrRingBuffer::new(16);
    ring.push("🔥hello-world-1234567890".as_bytes());
    assert_eq!(ring.len(), 16);
    assert!(ring.truncated());
    let text = ring.to_lossy_string();
    assert!(text.ends_with("1234567890"));

    let mut scanner = BoundedStderrLineScanner::new(64);
    let mut seen = Vec::new();
    let huge = format!("{}\nok-line\n", "x".repeat(200));
    scanner.push(huge.as_bytes(), |line| seen.push(line.to_owned()));
    assert_eq!(scanner.dropped_lines(), 1);
    assert_eq!(seen, vec!["ok-line".to_owned()]);
}

#[test]
fn session_pool_refuses_corrupted_sessions_and_fingerprint_or_prefix_drift() {
    let mut pool = CliSessionPool::new(SessionPoolConfig::default());
    let fp = SessionFingerprint {
        model_id: "claude-sonnet-4-6".into(),
        effort: "medium".into(),
        thinking_key: "default".into(),
        system_key: sha256_hex("sys"),
        developer_keys: vec![sha256_hex("dev1")],
        tools_key: sha256_hex("tools"),
        env_key: sha256_hex("env"),
        profile_name: "work".into(),
        executable_identity: "claude-2.1".into(),
    };
    let h1 = sha256_hex("u1");
    let h2 = sha256_hex("a1");

    assert!(pool.keep(
        PooledSessionEntry {
            owner_key: "conv-1".into(),
            session_id: "sess-good".into(),
            fingerprint: fp.clone(),
            expected_prefix_hashes: vec![h1.clone(), h2.clone()],
            pending_tool_call_ids: vec!["tc-1".into()],
            created_at_ms: 1000,
            last_used_at_ms: 1000,
            live: None,
            corrupted: false,
        },
        1000
    ));

    // Missing returned tool call ID must refuse and retire.
    let err = pool
        .claim(&ClaimRequest {
            owner_key: "conv-1",
            fingerprint: &fp,
            incoming_message_hashes: &[h1.clone(), h2.clone(), sha256_hex("u2")],
            returned_tool_call_ids: &[],
            owner_aborted: false,
            now_ms: 2000,
        })
        .expect_err("missing tool call must refuse");
    assert_eq!(err, ResumeRefusalReason::MissingToolCallIds);

    // Mark a session corrupted: storing or resuming it again must be refused forever.
    pool.mark_corrupted("conv-corrupt", Some("sess-broken"));
    assert!(pool.is_session_retired("sess-broken"));
    assert!(!pool.keep(
        PooledSessionEntry {
            owner_key: "conv-corrupt".into(),
            session_id: "sess-broken".into(),
            fingerprint: fp,
            expected_prefix_hashes: vec![h1],
            pending_tool_call_ids: vec![],
            created_at_ms: 3000,
            last_used_at_ms: 3000,
            live: None,
            corrupted: false,
        },
        3000
    ));
    assert_eq!(pool.kept_count(), 0);
}

#[test]
fn p15_22_antigravity_four_selection_strategies_and_429_cooldowns() {
    let accounts = vec![
        PoolAccount {
            id: "a".into(),
            blocked: None,
            remaining_fraction: Some(0.4),
            reset_at_ms: None,
            cooldown_until_ms: None,
        },
        PoolAccount {
            id: "b".into(),
            blocked: None,
            remaining_fraction: Some(0.9),
            reset_at_ms: None,
            cooldown_until_ms: None,
        },
        PoolAccount {
            id: "c".into(),
            blocked: None,
            remaining_fraction: Some(0.2),
            reset_at_ms: None,
            cooldown_until_ms: None,
        },
    ];
    let now = 1_000_000;

    // 1. sticky-cache stays on current account.
    assert_eq!(
        select_pool_account(&PoolRequest {
            strategy: AccountPoolStrategy::StickyCache,
            accounts: &accounts,
            now_ms: now,
            current: Some("a"),
            previous: None,
            conversation: None,
            tried: &[],
        }),
        PoolDecision::Selected { id: "a".into() }
    );

    // 2. round-robin advances past previous.
    assert_eq!(
        select_pool_account(&PoolRequest {
            strategy: AccountPoolStrategy::RoundRobin,
            accounts: &accounts,
            now_ms: now,
            current: Some("a"),
            previous: Some("a"),
            conversation: None,
            tried: &[],
        }),
        PoolDecision::Selected { id: "b".into() }
    );

    // 3. least-used chooses highest remaining fraction.
    assert_eq!(
        select_pool_account(&PoolRequest {
            strategy: AccountPoolStrategy::LeastUsed,
            accounts: &accounts,
            now_ms: now,
            current: Some("a"),
            previous: None,
            conversation: None,
            tried: &[],
        }),
        PoolDecision::Selected { id: "b".into() }
    );

    // 4. pinned uses selected account only and refuses once tried.
    assert_eq!(
        select_pool_account(&PoolRequest {
            strategy: AccountPoolStrategy::Pinned,
            accounts: &accounts,
            now_ms: now,
            current: Some("c"),
            previous: None,
            conversation: None,
            tried: &[],
        }),
        PoolDecision::Selected { id: "c".into() }
    );
    assert!(matches!(
        select_pool_account(&PoolRequest {
            strategy: AccountPoolStrategy::Pinned,
            accounts: &accounts,
            now_ms: now,
            current: Some("c"),
            previous: None,
            conversation: None,
            tried: &["c".into()],
        }),
        PoolDecision::Refused { .. }
    ));

    // Cooldown calculation: explicit reset vs default 5m without reset vs >8d clamp.
    assert_eq!(quota_cooldown_until(now, Some(now + 45_000)), now + 45_000);
    assert_eq!(
        quota_cooldown_until(now, None),
        now + DEFAULT_QUOTA_COOLDOWN_MS
    );
    assert_eq!(
        quota_cooldown_until(now, Some(now + MAX_QUOTA_COOLDOWN_MS + 1)),
        now + DEFAULT_QUOTA_COOLDOWN_MS
    );
}

#[test]
fn p15_22_antigravity_logged_out_failover_before_output_and_blocked_after_output() {
    let mut pool = AgyAccountPool::new("rev-1");
    let records = vec![
        AgyAccountRecord {
            id: "default".into(),
            authority: Some("auth-default".into()),
            remaining_fraction: Some(0.8),
            quota_updated_at_ms: Some(1000),
            reset_at_ms: None,
        },
        AgyAccountRecord {
            id: "backup".into(),
            authority: Some("auth-backup".into()),
            remaining_fraction: Some(0.8),
            quota_updated_at_ms: Some(1000),
            reset_at_ms: None,
        },
    ];

    // Pre-output logged-out on default -> fails over to backup.
    let res = run_across_agy_accounts(
        &mut pool,
        AccountPoolStrategy::StickyCache,
        "default",
        "gemini-2.5-pro",
        &records,
        2_000,
        |acct| {
            if acct == "default" {
                AgyAttemptOutcome::LoginRequired {
                    emitted_output: false,
                }
            } else {
                AgyAttemptOutcome::Served {
                    account_id: acct.to_owned(),
                    output: "hello from backup".into(),
                }
            }
        },
    );
    assert_eq!(res.tried_accounts, vec!["default", "backup"]);
    assert_eq!(res.served_by.as_deref(), Some("backup"));
    assert!(!res.failover_blocked_after_output);

    // Post-output 429 on backup -> MUST NOT fail over.
    let mut pool2 = AgyAccountPool::new("rev-2");
    let res2 = run_across_agy_accounts(
        &mut pool2,
        AccountPoolStrategy::StickyCache,
        "default",
        "gemini-2.5-pro",
        &records,
        5_000,
        |_| AgyAttemptOutcome::QuotaExhausted {
            reset_at_ms: None,
            emitted_output: true,
        },
    );
    assert_eq!(res2.tried_accounts, vec!["default"]);
    assert_eq!(
        res2.final_error_code.as_deref(),
        Some(AGY_QUOTA_EXHAUSTED_CODE)
    );
    assert!(res2.failover_blocked_after_output);
    assert_eq!(
        pool2.cooldown_until("auth-default", "gemini-2.5-pro", 5_000),
        Some(5_000 + DEFAULT_QUOTA_COOLDOWN_MS)
    );

    // Corrupted thinking signature detection + env scrubbing.
    assert!(is_corrupted_thinking_signature(
        "RPC error: invalid thought signature detected"
    ));
    let agy_env = build_agy_acp_env(
        &canary_host_env(),
        "/tmp/agy-ws",
        Some("/tmp/agy-prof"),
        Some(EgressMode::Direct),
    );
    assert!(!agy_env.contains_key("GEMINI_API_KEY"));
    assert!(!agy_env.contains_key("OPENAI_API_KEY"));
    assert_eq!(
        agy_env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        agy_env.get("GEMINI_HOME").map(String::as_str),
        Some("/tmp/agy-prof")
    );
    assert_eq!(AGY_LOGIN_REQUIRED_CODE, "agy_login_required");
}

#[cfg(unix)]
#[test]
fn p15_23_mistral_vibe_never_passes_api_key_or_falls_back_to_paid_api() {
    let tmp = unique_tmp_dir("vibe-env");
    let mut host = canary_host_env();
    host.insert("MISTRAL_API_KEY".into(), "sk-mistral-paid-secret".into());
    host.insert("MISTRAL_ENDPOINT".into(), "https://api.mistral.ai".into());
    host.insert("VIBE_ENABLE_AUTO_APPROVE".into(), "true".into());
    host.insert("VIBE_ENABLE_MCP".into(), "true".into());

    let env = build_vibe_acp_env(
        &host,
        &tmp.to_string_lossy(),
        &VibeEnvOptions {
            profile_dir: Some(tmp.join("prof-a").to_string_lossy().into_owned()),
            egress: Some(EgressMode::Direct),
            provider_no_proxy: vec![],
        },
    );
    verify_vibe_child_env_clean(&env).expect("vibe child env clean");

    // Verify in a real child process too.
    let spec = ChildSpawnSpec::new("/usr/bin/env", vec![], env);
    let mut child = ManagedChild::spawn(&spec).expect("spawn vibe env check");
    let mut out = String::new();
    while let Some(line) = child.read_line_bounded(64 * 1024).expect("read") {
        out.push_str(&line);
        out.push('\n');
    }
    assert!(child.wait().expect("wait").success());
    assert!(!out.contains("MISTRAL_API_KEY"));
    assert!(!out.contains("sk-mistral-paid-secret"));
    assert!(!out.contains("MISTRAL_ENDPOINT"));
    assert!(out.contains("VIBE_ENABLE_AUTO_APPROVE=false"));
    assert!(out.contains("VIBE_DISABLED_TOOLS=[\"*\"]"));
    assert!(out.contains("VIBE_TOKEN_STORE=file"));
    assert!(out.contains("VIBE_TEST_DISABLE_KEYRING=1"));

    // Every failure kind MUST refuse silent paid Mistral API fallback.
    for kind in [
        VibeFailureKind::BinaryMissing,
        VibeFailureKind::AuthRequired,
        VibeFailureKind::AllowanceExhausted,
        VibeFailureKind::ProcessCrashed,
        VibeFailureKind::ProtocolError,
        VibeFailureKind::PaidApiFallbackRequested,
    ] {
        let verdict = classify_vibe_failure(kind, Some("synthetic"));
        assert!(!verdict.allow_paid_mistral_api_fallback);
        assert!(!verdict.retryable);
    }

    let paid_refusal = evaluate_vibe_policy(&VibePolicySignals {
        request_paid_mistral_fallback: true,
        ..Default::default()
    })
    .expect("must refuse paid fallback");
    assert_eq!(paid_refusal.status, 403);
    assert_eq!(paid_refusal.code, VIBE_ACP_PAID_API_FALLBACK_FORBIDDEN);
    assert!(!paid_refusal.allow_paid_mistral_api_fallback);

    let local_refusal = evaluate_vibe_policy(&VibePolicySignals {
        restrict_to_local_interactive: true,
        is_local_connection: false,
        ..Default::default()
    })
    .expect("must refuse remote");
    assert_eq!(local_refusal.code, VIBE_ACP_LOCAL_ONLY);

    let interactive_refusal = evaluate_vibe_policy(&VibePolicySignals {
        restrict_to_local_interactive: true,
        is_local_connection: true,
        is_policy_route: true,
        ..Default::default()
    })
    .expect("must refuse policy route");
    assert_eq!(interactive_refusal.code, VIBE_ACP_INTERACTIVE_ONLY);

    let _ = std::fs::remove_dir_all(&tmp);
}
