//! PRD P15-11 and P15-12 integration tests:
//! - Session affinity (Generic OAuth 24h/2000 memory, Anthropic 24h/2000/1MiB persisted,
//!   ChatGPT thread 24h/2048/60s re-check/10m transient bypass preserving binding),
//!   hashed session IDs only (zero raw IDs on disk), refresh vs new login, LRU eviction,
//!   and live TS <-> Rust file round-trip parity.
//! - Cooldown merging (later timestamp wins, explicit user clear beats older record,
//!   `Retry-After: 0` preserved, 24h cap, unknown fields preserved).
//! - Circuit breaker (`Closed -> 5 -> Open 30s -> HalfOpen 1 probe -> 2 successes -> Closed`),
//!   429 is cooldown NOT health failure, stream-end success, RAII drop-guard returns probe
//!   slot on cancel, stale generation ignored, unknown fields preserved on disk.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use common::TestHome;
use ocx_host::account_pool::affinity::{
    AFFINITY_IDLE_TTL_MS, AnthropicAffinityStore, GenericSessionAffinityStore,
    MAX_ANTHROPIC_AFFINITY_ENTRIES, MAX_ANTHROPIC_AFFINITY_FILE_BYTES,
    MAX_GENERIC_AFFINITY_ENTRIES, anthropic_affinity_digest, anthropic_affinity_path,
    anthropic_login_fence, oauth_session_key_from_parts,
};
use ocx_host::account_pool::affinity_codex::{
    CODEX_THREAD_AFFINITY_IDLE_TTL_MS, CODEX_THREAD_AFFINITY_MAX_ENTRIES,
    CODEX_THREAD_AFFINITY_REEVAL_INTERVAL_MS, CODEX_TRANSIENT_AFFINITY_HOLD_MS,
    CodexAffinityLookup, CodexAffinityReleaseReason, CodexThreadAffinityStore, CodexThreadScope,
};
use ocx_host::account_pool::anthropic::AnthropicInstance;
use ocx_host::account_pool::circuit_breaker::{
    CircuitBreakerConfig, CircuitBreakerRegistry, CircuitOutcome, CircuitRejectionReason,
    CircuitState, DEFAULT_FAILURE_THRESHOLD, DEFAULT_HALF_OPEN_MAX_PROBES, DEFAULT_OPEN_TIMEOUT_MS,
    DEFAULT_SUCCESS_THRESHOLD,
};
use ocx_host::account_pool::cooldown::{
    CooldownRecord, CooldownStore, MAX_COOLDOWN_MS, parse_retry_after_ms,
};
use serde_json::{Value, json};

const T0: u64 = 1_770_000_000_000;

#[test]
fn p15_11_generic_oauth_affinity_ttl_refresh_vs_login_and_lru() {
    assert_eq!(AFFINITY_IDLE_TTL_MS, 24 * 60 * 60_000);
    assert_eq!(MAX_GENERIC_AFFINITY_ENTRIES, 2_000);

    let key =
        oauth_session_key_from_parts(None, Some("  sess-secret-123  "), None, Some("pck"), false);
    assert_eq!(key.as_deref(), Some("sess-secret-123"));
    assert_eq!(
        oauth_session_key_from_parts(None, None, None, Some("shared-cohort"), true),
        None
    );

    let mut store = GenericSessionAffinityStore::with_limits(2, AFFINITY_IDLE_TTL_MS);
    let mut logins = BTreeMap::from([
        ("acct-1".to_owned(), "login-alpha".to_owned()),
        ("acct-2".to_owned(), "login-beta".to_owned()),
    ]);

    store.bind(
        "gemini",
        "raw-sess-1",
        Some("gem"),
        "acct-1",
        "login-alpha",
        1,
        T0,
    );
    // Token refresh keeps same `login_id` -> affinity preserved.
    assert_eq!(
        store
            .get("gemini", "raw-sess-1", Some("gem"), &logins, 1, T0 + 10_000)
            .as_deref(),
        Some("acct-1")
    );
    // New login changes `login_id` -> affinity cleared.
    logins.insert("acct-1".to_owned(), "login-new".to_owned());
    assert_eq!(
        store.get("gemini", "raw-sess-1", Some("gem"), &logins, 1, T0 + 20_000),
        None
    );

    // LRU eviction at capacity (max_entries = 2).
    store.bind("gemini", "s1", None, "acct-2", "login-beta", 1, T0 + 1);
    store.bind("gemini", "s2", None, "acct-2", "login-beta", 1, T0 + 2);
    // Touch s1 so s2 becomes oldest.
    assert!(
        store
            .get("gemini", "s1", None, &logins, 1, T0 + 3)
            .is_some()
    );
    store.bind("gemini", "s3", None, "acct-2", "login-beta", 1, T0 + 4);
    assert_eq!(store.len(), 2);
    assert!(
        store
            .get("gemini", "s1", None, &logins, 1, T0 + 5)
            .is_some()
    );
    assert!(
        store
            .get("gemini", "s2", None, &logins, 1, T0 + 5)
            .is_none()
    );
    assert!(
        store
            .get("gemini", "s3", None, &logins, 1, T0 + 5)
            .is_some()
    );
}

#[test]
fn p15_11_anthropic_affinity_hashed_on_disk_cap_lru_and_live_ts_roundtrip() {
    assert_eq!(MAX_ANTHROPIC_AFFINITY_ENTRIES, 2_000);
    assert_eq!(MAX_ANTHROPIC_AFFINITY_FILE_BYTES, 1_048_576);

    let home = TestHome::new("anthropic_affinity");
    let raw_session = "super-sensitive-session-id-998877";
    let raw_login = "login-identity-secret-42";
    let live_logins = BTreeMap::from([("acct-a".to_owned(), raw_login.to_owned())]);

    let mut store = AnthropicAffinityStore::new(AnthropicInstance::Primary);
    assert!(!store.bind(raw_session, "acct-a", "   ", T0));
    assert!(store.bind(raw_session, "acct-a", raw_login, T0));
    let saved_path = store.save_to_home(&home.dir).expect("save affinity");
    let disk_text = fs::read_to_string(&saved_path).expect("read saved file");

    // ZERO raw session IDs or raw login IDs on disk.
    assert!(!disk_text.contains(raw_session));
    assert!(!disk_text.contains(raw_login));
    assert!(disk_text.contains(&anthropic_affinity_digest(
        AnthropicInstance::Primary,
        raw_session
    )));
    assert!(disk_text.contains(&anthropic_login_fence(raw_login)));

    // Token refresh preserves affinity across reload; new login drops it.
    let mut reloaded = AnthropicAffinityStore::new(AnthropicInstance::Primary);
    assert_eq!(
        reloaded
            .load_from_home(&home.dir, &live_logins, T0 + 5_000)
            .expect("reload"),
        1
    );
    assert_eq!(
        reloaded
            .get(raw_session, &live_logins, T0 + 10_000)
            .as_deref(),
        Some("acct-a")
    );
    let relogged = BTreeMap::from([("acct-a".to_owned(), "brand-new-login".to_owned())]);
    assert_eq!(
        reloaded
            .load_from_home(&home.dir, &relogged, T0 + 15_000)
            .expect("reload after new login"),
        0
    );

    // 1 MiB file cap enforced on save and load.
    let tiny_home = TestHome::new("anthropic_cap");
    let mut tiny_store = AnthropicAffinityStore::with_limits(
        AnthropicInstance::Pool2,
        100,
        AFFINITY_IDLE_TTL_MS,
        400,
    );
    for i in 0..10 {
        assert!(tiny_store.bind(&format!("sess-{i}"), "acct-a", raw_login, T0 + i));
    }
    let capped_path = tiny_store
        .save_to_home(&tiny_home.dir)
        .expect("save under cap");
    assert!(fs::metadata(&capped_path).unwrap().len() <= 400);

    // Live TS <-> Rust file round-trip parity using real `src/oauth/anthropic-session-affinity-store.ts`.
    let live_home = TestHome::new("ts_rust_affinity_parity");
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 5_000;

    // 1) Rust writes file -> TS `AnthropicSessionAffinityStore` reads and validates it.
    let mut rust_writer = AnthropicAffinityStore::new(AnthropicInstance::Primary);
    assert!(rust_writer.bind("conv-from-rust", "acct-r", "login-r1", now_ms));
    let rust_path = rust_writer.save_to_home(&live_home.dir).expect("rust save");
    assert_eq!(
        rust_path,
        anthropic_affinity_path(&live_home.dir, AnthropicInstance::Primary)
    );

    let script = r#"
import { AnthropicSessionAffinityStore, anthropicAffinityDigest, anthropicAffinityPath } from "./src/oauth/anthropic-session-affinity-store.ts";
const home = process.env.OPENCODEX_HOME!;
const expectedPath = anthropicAffinityPath(home, "anthropic");
const digestR = anthropicAffinityDigest("anthropic", "conv-from-rust");
const digestTs = anthropicAffinityDigest("anthropic", "conv-from-ts");
const snapshot = {
  activeAccountId: "acct-r",
  accounts: [
    { id: "acct-r", loginId: "login-r1" },
    { id: "acct-t", loginId: "login-t1" },
  ],
} as any;
const store = new AnthropicSessionAffinityStore("anthropic");
const loaded = store.get(digestR, snapshot, Date.now());
if (!loaded || loaded.accountId !== "acct-r") {
  throw new Error("TS failed to load Rust entry: " + JSON.stringify(loaded));
}
store.set(digestTs, { accountId: "acct-t", lastUsedAt: Date.now() - 1000 }, snapshot);
const ok = await store.flushConfirmed();
if (!ok) throw new Error("TS flushConfirmed returned false");
console.log(JSON.stringify({ expectedPath, digestR, digestTs }));
"#;

    #[allow(clippy::disallowed_methods)]
    let output = std::process::Command::new("bun")
        .arg("-e")
        .arg(script)
        .current_dir(&repo_root)
        .env("OPENCODEX_HOME", &live_home.dir)
        .output();
    match output {
        Ok(out) => {
            assert!(
                out.status.success(),
                "TS round-trip script failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let meta: Value = serde_json::from_slice(&out.stdout).expect("parse TS json");
            assert_eq!(
                meta["expectedPath"].as_str(),
                Some(rust_path.to_str().unwrap())
            );
            assert_eq!(
                meta["digestR"].as_str(),
                Some(
                    anthropic_affinity_digest(AnthropicInstance::Primary, "conv-from-rust")
                        .as_str()
                )
            );

            // 2) Rust reloads the file updated by TS and verifies both entries & zero raw IDs.
            let disk_after_ts = fs::read_to_string(&rust_path).expect("read TS-written file");
            assert!(!disk_after_ts.contains("conv-from-rust"));
            assert!(!disk_after_ts.contains("conv-from-ts"));
            let mut rust_reader = AnthropicAffinityStore::new(AnthropicInstance::Primary);
            let both_logins = BTreeMap::from([
                ("acct-r".to_owned(), "login-r1".to_owned()),
                ("acct-t".to_owned(), "login-t1".to_owned()),
            ]);
            let count = rust_reader
                .load_from_home(&live_home.dir, &both_logins, now_ms + 10_000)
                .expect("rust reload TS file");
            assert_eq!(count, 2);
            assert_eq!(
                rust_reader
                    .get("conv-from-ts", &both_logins, now_ms + 10_000)
                    .as_deref(),
                Some("acct-t")
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping live TS <-> Rust parity test: bun not in PATH");
        }
        Err(e) => panic!("failed to run bun: {e}"),
    }
}

#[test]
fn p15_11_codex_thread_affinity_reeval_10m_bypass_refresh_handoff_and_disk_hash() {
    assert_eq!(CODEX_THREAD_AFFINITY_IDLE_TTL_MS, 24 * 60 * 60_000);
    assert_eq!(CODEX_THREAD_AFFINITY_MAX_ENTRIES, 2_048);
    assert_eq!(CODEX_THREAD_AFFINITY_REEVAL_INTERVAL_MS, 60_000);
    assert_eq!(CODEX_TRANSIENT_AFFINITY_HOLD_MS, 10 * 60_000);

    let mut store = CodexThreadAffinityStore::with_limits(2, CODEX_THREAD_AFFINITY_IDLE_TTL_MS);
    let mut live = BTreeMap::from([
        ("acct-1".to_owned(), (1_u64, Some("id-user-1".to_owned()))),
        ("acct-2".to_owned(), (1_u64, Some("id-user-2".to_owned()))),
    ]);
    let raw_thread = "thread-secret-xyz-777";
    store.bind(
        raw_thread,
        CodexThreadScope::Shared,
        "acct-1",
        1,
        Some("id-user-1"),
        T0,
    );

    // Within 60s -> no quota re-evaluation; at 60s -> triggers re-evaluation.
    assert_eq!(
        store.resolve(
            raw_thread,
            &CodexThreadScope::Shared,
            &live,
            false,
            None,
            T0 + 30_000
        ),
        CodexAffinityLookup::Bound {
            account_id: "acct-1".to_owned(),
            needs_quota_reeval: false,
        }
    );
    assert_eq!(
        store.resolve(
            raw_thread,
            &CodexThreadScope::Shared,
            &live,
            false,
            None,
            T0 + 60_000
        ),
        CodexAffinityLookup::Bound {
            account_id: "acct-1".to_owned(),
            needs_quota_reeval: true,
        }
    );

    // Transient degradation <= 10m detours to sibling while preserving primary binding.
    assert_eq!(
        store.resolve(
            raw_thread,
            &CodexThreadScope::Shared,
            &live,
            true,
            Some("acct-2"),
            T0 + 70_000
        ),
        CodexAffinityLookup::TransientBypass {
            bound_account_id: "acct-1".to_owned(),
            detour_account_id: "acct-2".to_owned(),
        }
    );
    // When primary recovers before 10m, returns directly to primary binding.
    assert_eq!(
        store.resolve(
            raw_thread,
            &CodexThreadScope::Shared,
            &live,
            false,
            None,
            T0 + 90_000
        ),
        CodexAffinityLookup::Bound {
            account_id: "acct-1".to_owned(),
            needs_quota_reeval: false,
        }
    );
    // Degradation lasting > 10m releases binding.
    let _ = store.resolve(
        raw_thread,
        &CodexThreadScope::Shared,
        &live,
        true,
        Some("acct-2"),
        T0 + 100_000,
    );
    assert_eq!(
        store.resolve(
            raw_thread,
            &CodexThreadScope::Shared,
            &live,
            true,
            Some("acct-2"),
            T0 + 100_000 + CODEX_TRANSIENT_AFFINITY_HOLD_MS + 1,
        ),
        CodexAffinityLookup::Released {
            reason: CodexAffinityReleaseReason::TransientHoldExpired,
        }
    );

    // Token refresh hand-off preserves affinity (`gen 1 -> 2` with same identity); new login clears it.
    store.bind(
        raw_thread,
        CodexThreadScope::Shared,
        "acct-1",
        1,
        Some("id-user-1"),
        T0 + 200_000,
    );
    assert_eq!(
        store.hand_off_generation("acct-1", 1, 2, Some("id-user-1")),
        1
    );
    live.insert("acct-1".to_owned(), (2, Some("id-user-1".to_owned())));
    assert!(matches!(
        store.resolve(raw_thread, &CodexThreadScope::Shared, &live, false, None, T0 + 205_000),
        CodexAffinityLookup::Bound { account_id, .. } if account_id == "acct-1"
    ));

    // Disk persistence writes only hashes (zero raw thread IDs), enforces file cap,
    // and rejects tampered raw-ID entries on reload.
    let home = TestHome::new("codex_affinity");
    let path = home.dir.join("codex-affinity.json");
    store.save_to_path(&path).expect("save codex affinity");
    let raw = fs::read_to_string(&path).expect("read codex affinity");
    assert!(!raw.contains(raw_thread));
    assert!(!raw.contains("id-user-1"));

    let tampered = json!({
        "version": 1,
        "rows": [{
            "threadDigest": "not-a-sha256-raw-thread-id",
            "scope": { "kind": "shared" },
            "entry": {
                "accountId": "acct-1",
                "generation": 1,
                "identityFence": "also-not-hex",
                "createdAtMs": T0,
                "lastUsedAtMs": T0,
                "lastReevalAtMs": T0
            }
        }]
    });
    let tampered_path = home.dir.join("tampered.json");
    fs::write(&tampered_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
    let mut strict_store =
        CodexThreadAffinityStore::with_file_cap(10, CODEX_THREAD_AFFINITY_IDLE_TTL_MS, 500);
    assert_eq!(
        strict_store
            .load_from_path(&tampered_path, T0 + 1_000)
            .unwrap(),
        0
    );
    for i in 0..8 {
        strict_store.bind(
            &format!("t-{i}"),
            CodexThreadScope::Shared,
            "acct-1",
            1,
            Some("id-user-1"),
            T0 + i,
        );
    }
    let capped_codex = home.dir.join("capped-codex.json");
    strict_store.save_to_path(&capped_codex).unwrap();
    assert!(fs::metadata(&capped_codex).unwrap().len() <= 500);

    assert_eq!(store.clear_for_new_login("acct-1"), 1);
    assert_eq!(store.len(), 0);
}

#[test]
fn p15_12_cooldown_merge_user_clear_retry_after_zero_24h_cap_and_unknown_fields() {
    // Retry-After: 0 preserved (not replaced by 60s default); > 24h capped at 24h.
    assert_eq!(parse_retry_after_ms("0", T0, true), Some(0));
    assert_eq!(
        parse_retry_after_ms("9999999", T0, true),
        Some(MAX_COOLDOWN_MS)
    );

    let mut store = CooldownStore::new();
    let until_zero = store.record_from_retry_after("openai", "k1", "g1", Some("0"), false, T0);
    assert_eq!(until_zero, T0);
    assert!(!store.is_cooled("openai", "k1", T0));

    // Later timestamp wins when merging active holds for same generation.
    store.record_until("openai", "k1", "g1", T0 + 120_000, false, T0);
    store.record_until("openai", "k1", "g1", T0 + 60_000, false, T0 + 1_000);
    assert_eq!(
        store.cooldown_until("openai", "k1", T0 + 2_000),
        Some(T0 + 120_000)
    );

    // Explicit user clear beats older record, while a fresh local 429 at the same ms succeeds.
    assert!(store.clear_account("openai", "k1", T0 + 5_000));
    assert!(!store.is_cooled("openai", "k1", T0 + 5_000));
    let stale_old = CooldownRecord {
        provider: "openai".to_owned(),
        key_id: "k1".to_owned(),
        generation: "g1".to_owned(),
        cooldown_until: T0 + 300_000,
        quota_spent_until: None,
        recorded_at: T0 + 4_000,
        epoch: 0,
        all_epoch: 0,
        account_epoch: 0,
        extra: BTreeMap::new(),
    };
    assert!(!store.merge_record(stale_old, T0 + 6_000));
    assert!(!store.is_cooled("openai", "k1", T0 + 6_000));

    // Fresh local cooldown at the exact same ms as clear_account is accepted.
    store.record_until("openai", "k1", "g2", T0 + 65_000, false, T0 + 5_000);
    assert_eq!(
        store.cooldown_until("openai", "k1", T0 + 5_000),
        Some(T0 + 65_000)
    );
    // Older generation record does not overwrite newer generation g2.
    let stale_gen = CooldownRecord {
        provider: "openai".to_owned(),
        key_id: "k1".to_owned(),
        generation: "g1".to_owned(),
        cooldown_until: T0 + 500_000,
        quota_spent_until: None,
        recorded_at: T0 + 1_000,
        epoch: 0,
        all_epoch: 0,
        account_epoch: 1,
        extra: BTreeMap::new(),
    };
    assert!(!store.merge_record(stale_gen, T0 + 6_000));
    assert_eq!(store.get("openai", "k1").unwrap().generation, "g2");

    // Unknown JSON fields preserved on disk round-trip & huge cooldownUntil clamped to 24h.
    let home = TestHome::new("cooldown_unknown");
    let path = home.dir.join("cooldowns.json");
    let seed = json!({
        "version": 1,
        "futureTopField": "keep-me",
        "epochs": {},
        "allEpoch": 0,
        "rows": [{
            "provider": "gemini",
            "keyId": "k2",
            "generation": "g2",
            "cooldownUntil": u64::MAX,
            "recordedAt": T0,
            "futureRowField": { "nested": 42 }
        }]
    });
    fs::write(&path, serde_json::to_vec(&seed).unwrap()).unwrap();

    let mut disk_store = CooldownStore::new();
    assert_eq!(disk_store.load_and_merge_from_path(&path, T0).unwrap(), 1);
    assert_eq!(
        disk_store.cooldown_until("gemini", "k2", T0),
        Some(T0 + MAX_COOLDOWN_MS)
    );
    disk_store.save_to_path(&path, T0).unwrap();
    let roundtrip: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(roundtrip["futureTopField"], json!("keep-me"));
    assert_eq!(roundtrip["rows"][0]["futureRowField"]["nested"], json!(42));
}

#[test]
fn p15_12_circuit_breaker_lifecycle_429_stream_end_raii_drop_stale_gen_and_unknown_fields() {
    assert_eq!(DEFAULT_FAILURE_THRESHOLD, 5);
    assert_eq!(DEFAULT_SUCCESS_THRESHOLD, 2);
    assert_eq!(DEFAULT_OPEN_TIMEOUT_MS, 30_000);
    assert_eq!(DEFAULT_HALF_OPEN_MAX_PROBES, 1);

    let reg = CircuitBreakerRegistry::new(CircuitBreakerConfig::default());

    // HTTP 429 is cooldown, NEVER a circuit health failure (even 10 in a row stay Closed).
    for i in 0..10 {
        let g = reg.try_admit("acct-1", T0 + i).unwrap();
        let tr = g.finish_http_status(429, T0 + i);
        assert_eq!(tr.current_state, CircuitState::Closed);
    }
    assert_eq!(reg.snapshot("acct-1").consecutive_failures, 0);

    // 5 consecutive 5xx failures open circuit for 30s.
    for i in 0..5 {
        let g = reg.try_admit("acct-1", T0 + 100 + i).unwrap();
        let tr = g.finish_http_status(503, T0 + 100 + i);
        if i < 4 {
            assert_eq!(tr.current_state, CircuitState::Closed);
        } else {
            assert_eq!(tr.current_state, CircuitState::Open);
        }
    }
    assert_eq!(
        reg.try_admit("acct-1", T0 + 1_000).unwrap_err(),
        CircuitRejectionReason::OpenCooldown {
            retry_at_ms: Some(T0 + 104 + DEFAULT_OPEN_TIMEOUT_MS),
        }
    );

    // After 30s -> HalfOpen allows 1 probe; dropping unsettled guard returns probe slot on cancel!
    let half_t = T0 + 104 + DEFAULT_OPEN_TIMEOUT_MS;
    let stale_gen;
    {
        let mut probe1 = reg.try_admit("acct-1", half_t).expect("probe 1 admitted");
        assert!(probe1.is_probe());
        stale_gen = probe1.generation();
        // `mark_stream_started` must NOT record success or close the circuit.
        probe1.mark_stream_started();
        assert_eq!(reg.snapshot("acct-1").half_open_successes, 0);
        // Second concurrent probe blocked while probe1 is in flight.
        assert_eq!(
            reg.try_admit("acct-1", half_t + 1).unwrap_err(),
            CircuitRejectionReason::HalfOpenProbeLimit
        );
        // Drop probe1 (cancelled mid-stream) -> probe slot returned automatically.
    }
    assert_eq!(reg.snapshot("acct-1").half_open_in_flight, 0);

    // Two sequential stream-end successes transition HalfOpen -> Closed.
    let p2 = reg
        .try_admit("acct-1", half_t + 10)
        .expect("slot returned after cancel");
    let tr1 = p2.finish_stream_success(half_t + 20);
    assert_eq!(tr1.current_state, CircuitState::HalfOpen);
    assert_eq!(reg.snapshot("acct-1").half_open_successes, 1);

    let p3 = reg
        .try_admit("acct-1", half_t + 30)
        .expect("second probe admitted");
    let tr2 = p3.finish_stream_success(half_t + 40);
    assert_eq!(tr2.current_state, CircuitState::Closed);
    assert!(tr2.transitioned);

    // Stale generation completion is strictly ignored.
    let stale_res = reg.record_outcome(
        "acct-1",
        CircuitOutcome::Failure,
        half_t + 50,
        Some(stale_gen),
    );
    assert!(stale_res.stale);
    assert_eq!(reg.snapshot("acct-1").consecutive_failures, 0);

    // Unknown JSON fields preserved on disk & `halfOpenInFlight` reset to 0 on restore.
    let home = TestHome::new("cb_unknown");
    let path = home.dir.join("cb.json");
    let disk_seed = json!({
        "version": 1,
        "customStoreMeta": "preserved",
        "breakers": {
            "acct-z": {
                "state": "half_open",
                "consecutiveFailures": 5,
                "halfOpenSuccesses": 1,
                "halfOpenInFlight": 1,
                "generation": 7,
                "futureBreakerTag": "keep-tag"
            }
        }
    });
    fs::write(&path, serde_json::to_vec(&disk_seed).unwrap()).unwrap();
    let restored = CircuitBreakerRegistry::default();
    assert_eq!(restored.load_from_path(&path).unwrap(), 1);
    let snap = restored.snapshot("acct-z");
    assert_eq!(snap.state, CircuitState::HalfOpen);
    assert_eq!(snap.half_open_in_flight, 0);
    assert_eq!(snap.generation, 7);
    restored.save_to_path(&path).unwrap();
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["customStoreMeta"], json!("preserved"));
    assert_eq!(
        saved["breakers"]["acct-z"]["futureBreakerTag"],
        json!("keep-tag")
    );
    assert!(
        saved["breakers"]["acct-z"]
            .get("halfOpenInFlight")
            .is_none()
    );

    // Zero config fields are sanitized to >= 1 so a half-open breaker can never wedge.
    let zero_reg = CircuitBreakerRegistry::new(CircuitBreakerConfig {
        failure_threshold: 0,
        success_threshold: 0,
        open_timeout_ms: 0,
        half_open_max_probes: 0,
    });
    zero_reg
        .try_admit("z", T0)
        .unwrap()
        .finish_stream_failure(T0);
    assert_eq!(zero_reg.snapshot("z").state, CircuitState::Open);
    assert!(
        zero_reg
            .try_admit("z", T0 + 1)
            .unwrap()
            .finish_stream_success(T0 + 2)
            .transitioned
    );
    assert_eq!(zero_reg.snapshot("z").state, CircuitState::Closed);
}
