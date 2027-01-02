//! Integration & live TS <-> Rust cross-check tests for P16-19:
//! - Byte-identical `applyMultiAgentMode` across all 4 modes vs live Bun TS
//! - Byte-identical `models_cache.json` formatting vs live Bun TS
//! - Cross-engine lock path parity & contention safety (Rust + live Bun interop)
//! - Atomic write, no-op mtime preservation, unbacked routed-clear refusal,
//!   empty-probe protection, self-heal recovery on corrupted/truncated JSON,
//!   and auto-refresh zero-timers-when-disabled.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ocx_host::catalog::auto_refresh::{CatalogAutoRefreshConfig, CatalogAutoRefreshHandle};
use ocx_host::catalog::lock::{
    CatalogLockConfig, CatalogSerializationOutcome, CatalogWriteIntent, CatalogWriteOptions,
    LockUnavailableReason, assert_catalog_write_permit, is_catalog_write_permit_live,
    resolve_catalog_lock_path, with_catalog_write_serialization,
};
use ocx_host::catalog::multi_agent::{MultiAgentModeOptions, apply_multi_agent_mode};
use ocx_host::catalog::ordered_json::{OrderedJson, OrderedObject, parse_ordered_json};
use ocx_host::catalog::retained_sync::{
    CodexCacheInvalidationOutcome, CodexCatalogSyncOptions, SyncSkippedReason,
    invalidate_codex_models_cache, sync_catalog_models,
};
use ocx_host::catalog::self_heal::{
    CatalogSelfHealConfig, CatalogSelfHealGate, CatalogSelfHealGates, CatalogSelfHealHandle,
    CatalogSelfHealState, RecoveryOutcome, evaluate_catalog_self_heal_gates,
    recover_corrupted_catalog,
};
use ocx_host::catalog::writer::{
    CatalogBackupPublication, CatalogFileReplacement, PreparedCatalogFileWrite,
    catalog_backup_path_for, publish_hashed_codex_catalog_backup, replace_active_codex_catalog,
};
use ocx_host::catalog::{CatalogModel, MultiAgentMode, MultiAgentModelMode};

#[path = "p16_catalog_cases/writer_codex_fixes.rs"]
mod writer_codex_fixes;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

fn fresh_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p16-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::canonicalize(&dir).expect("canonical temp dir")
}

fn run_bun_script(script: &str, envs: &[(&str, &str)]) -> Option<String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "Live TS <-> Rust cross-check test invokes Bun in isolated temp directories"
    )]
    let mut cmd = std::process::Command::new("bun");
    cmd.arg("-e").arg(script).current_dir(repo_root());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = match cmd.output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping live TS <-> Rust catalog parity test: bun not in PATH");
            return None;
        }
        Err(err) => panic!("spawn bun executable: {err}"),
    };
    assert!(
        output.status.success(),
        "bun script failed (exit={:?}):\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(String::from_utf8(output.stdout).expect("utf8 stdout"))
}

fn sample_entries_json() -> &'static str {
    r#"[
  {
    "slug": "gpt-5.3-codex",
    "display_name": "GPT-5.3-Codex",
    "multi_agent_version": "v1"
  },
  {
    "slug": "gpt-5.6-sol",
    "display_name": "GPT-5.6-Sol",
    "multi_agent_version": "v1"
  },
  {
    "slug": "gpt-6.2-sol",
    "display_name": "GPT-6.2-Sol"
  },
  {
    "slug": "openrouter/claude-sonnet-4",
    "display_name": "openrouter/claude-sonnet-4"
  },
  {
    "slug": "work/gpt-6.2-sol",
    "display_name": "work / 6.2 Sol",
    "opencodex_catalog_kind": "account-selector-v1"
  },
  {
    "slug": "gpt-6-astra",
    "display_name": "GPT-6-Astra",
    "opencodex_catalog_kind": "combo-native-alias-v1",
    "use_responses_lite": false
  }
]"#
}

#[test]
fn live_ts_rust_byte_identical_multi_agent_all_four_modes_and_round_trip() {
    let ts_script = r#"
import { applyMultiAgentMode } from "./src/codex/catalog/parsing.ts";
const raw = JSON.parse(process.env.FIXTURE_ENTRIES!);
const nativeDefaults = new Map([["gpt-5.3-codex", "v1"], ["gpt-5.6-sol", "v1"], ["gpt-6.2-sol", null]]);
const modelModes = new Map([["openrouter/claude-sonnet-4", "v2-plaintext"]]);

const cases = {
  v1: applyMultiAgentMode(structuredClone(raw), "v1", false, { nativeDefaults }),
  v2: applyMultiAgentMode(structuredClone(raw), "v2", false, { nativeDefaults }),
  v2_keep_native: applyMultiAgentMode(structuredClone(raw), "v2", false, {
    keepNativeChatGptOnV1: true,
    nativeDefaults,
  }),
  v2_plaintext: applyMultiAgentMode(structuredClone(raw), "v2-plaintext", false, {
    keepNativeChatGptOnV1: true,
    nativeDefaults,
  }),
  default_v2_off: applyMultiAgentMode(structuredClone(raw), "default", false, { nativeDefaults }),
  default_v2_on: applyMultiAgentMode(structuredClone(raw), "default", true, { nativeDefaults }),
  default_with_override: applyMultiAgentMode(structuredClone(raw), "default", false, {
    nativeDefaults,
    modelModes,
  }),
  roundtrip: (() => {
    const seq = structuredClone(raw);
    applyMultiAgentMode(seq, "v1", false, { nativeDefaults });
    applyMultiAgentMode(seq, "v2", false, { nativeDefaults });
    applyMultiAgentMode(seq, "default", false, { nativeDefaults });
    return seq;
  })(),
};
process.stdout.write(JSON.stringify(cases, null, 2) + "\n");
"#;
    let Some(ts_out) = run_bun_script(ts_script, &[("FIXTURE_ENTRIES", sample_entries_json())])
    else {
        return;
    };

    let parse_fixture = || -> Vec<OrderedObject> {
        match parse_ordered_json(sample_entries_json()).expect("valid fixture") {
            OrderedJson::Array(arr) => arr
                .into_iter()
                .map(|v| match v {
                    OrderedJson::Object(o) => o,
                    _ => panic!("expected object"),
                })
                .collect(),
            _ => panic!("expected array"),
        }
    };

    let mut native_defaults = HashMap::new();
    native_defaults.insert("gpt-5.3-codex".to_owned(), Some("v1".to_owned()));
    native_defaults.insert("gpt-5.6-sol".to_owned(), Some("v1".to_owned()));
    native_defaults.insert("gpt-6.2-sol".to_owned(), None);

    let mut model_modes = BTreeMap::new();
    model_modes.insert(
        "openrouter/claude-sonnet-4".to_owned(),
        MultiAgentModelMode::V2Plaintext,
    );

    let run_case = |mode, v2_feat, keep_native, with_override: bool| {
        let mut entries = parse_fixture();
        let opts = MultiAgentModeOptions {
            keep_native_chatgpt_on_v1: keep_native,
            native_defaults: Some(native_defaults.clone()),
            model_modes: if with_override {
                model_modes.clone()
            } else {
                BTreeMap::new()
            },
            ..MultiAgentModeOptions::default()
        };
        apply_multi_agent_mode(&mut entries, mode, v2_feat, &opts);
        OrderedJson::Array(entries.into_iter().map(OrderedJson::Object).collect())
    };

    let mut roundtrip_entries = parse_fixture();
    let base_opts = MultiAgentModeOptions {
        native_defaults: Some(native_defaults.clone()),
        ..MultiAgentModeOptions::default()
    };
    apply_multi_agent_mode(
        &mut roundtrip_entries,
        MultiAgentMode::V1,
        false,
        &base_opts,
    );
    apply_multi_agent_mode(
        &mut roundtrip_entries,
        MultiAgentMode::V2,
        false,
        &base_opts,
    );
    apply_multi_agent_mode(
        &mut roundtrip_entries,
        MultiAgentMode::Default,
        false,
        &base_opts,
    );

    let mut rust_cases = OrderedObject::new();
    rust_cases.insert("v1", run_case(MultiAgentMode::V1, false, false, false));
    rust_cases.insert("v2", run_case(MultiAgentMode::V2, false, false, false));
    rust_cases.insert(
        "v2_keep_native",
        run_case(MultiAgentMode::V2, false, true, false),
    );
    rust_cases.insert(
        "v2_plaintext",
        run_case(MultiAgentMode::V2Plaintext, false, true, false),
    );
    rust_cases.insert(
        "default_v2_off",
        run_case(MultiAgentMode::Default, false, false, false),
    );
    rust_cases.insert(
        "default_v2_on",
        run_case(MultiAgentMode::Default, true, false, false),
    );
    rust_cases.insert(
        "default_with_override",
        run_case(MultiAgentMode::Default, false, false, true),
    );
    rust_cases.insert(
        "roundtrip",
        OrderedJson::Array(
            roundtrip_entries
                .into_iter()
                .map(OrderedJson::Object)
                .collect(),
        ),
    );

    let rust_out = OrderedJson::Object(rust_cases)
        .to_pretty_json_with_newline()
        .expect("serialize rust cases");

    assert_eq!(
        rust_out, ts_out,
        "Rust and TS applyMultiAgentMode outputs must be byte-identical across all 4 modes"
    );
}

#[test]
fn live_ts_rust_byte_identical_models_cache_and_lock_path_interop() {
    let root = fresh_temp_dir("ts-interop");
    let codex_home = root.join("codex-home");
    fs::create_dir_all(&codex_home).unwrap();
    let codex_home = fs::canonicalize(&codex_home).unwrap();
    let catalog_path = codex_home.join("catalog.json");
    let initial_catalog = r#"{
  "models": [
    {
      "slug": "gpt-5.4",
      "display_name": "GPT-5.4",
      "visibility": "list"
    }
  ]
}
"#;
    fs::write(&catalog_path, initial_catalog).unwrap();

    // 1. Verify exact cross-engine lock database path parity with live Bun TS.
    let ts_path_script = r#"
import { resolveCodexCatalogSerializationDatabasePath, resolveEffectiveUserIdentity } from "./src/codex/user-identity.ts";
process.stdout.write(resolveCodexCatalogSerializationDatabasePath(resolveEffectiveUserIdentity(), process.env.TARGET_HOME!));
"#;
    let Some(ts_lock_path) = run_bun_script(
        ts_path_script,
        &[("TARGET_HOME", codex_home.to_str().unwrap())],
    ) else {
        let _ = fs::remove_dir_all(&root);
        return;
    };
    let rust_lock_path =
        resolve_catalog_lock_path(&codex_home, &CatalogLockConfig::default()).expect("lock path");
    assert_eq!(
        rust_lock_path.to_str().unwrap(),
        ts_lock_path.trim(),
        "Rust and Bun must resolve the exact same catalog lock database path"
    );

    // 2. Verify Rust-written `models_cache.json` is byte-identical to Bun TS wrapper formatting.
    let lock_cfg = CatalogLockConfig {
        runtime_root: Some(root.join("rt")),
        expected_uid: None,
    };
    let outcome = invalidate_codex_models_cache(&codex_home, &catalog_path, &[], &lock_cfg);
    assert_eq!(outcome, CodexCacheInvalidationOutcome::Written);
    let rust_cache_bytes = fs::read_to_string(codex_home.join("models_cache.json")).unwrap();

    let ts_cache_script = r#"
import { readFileSync } from "node:fs";
const catalog = JSON.parse(readFileSync(process.env.CAT_PATH!, "utf8"));
const wrapper = {
  fetched_at: "2000-01-01T00:00:00Z",
  client_version: "0.0.0",
  models: catalog.models,
};
process.stdout.write(`${JSON.stringify(wrapper, null, 2)}\n`);
"#;
    let Some(ts_cache_bytes) = run_bun_script(
        ts_cache_script,
        &[("CAT_PATH", catalog_path.to_str().unwrap())],
    ) else {
        let _ = fs::remove_dir_all(&root);
        return;
    };
    assert_eq!(
        rust_cache_bytes, ts_cache_bytes,
        "models_cache.json must be byte-identical between Rust and TS"
    );

    // 3. Verify Bun's `withCatalogWriteSerialization` accepts the exact `.sqlite` file Rust locked,
    //    and Rust does not truncate or corrupt Bun's initialized SQLite bytes afterwards.
    let rust_lock_opts = CatalogWriteOptions::new(CatalogWriteIntent::Refresh, "test-rust");
    let res = with_catalog_write_serialization(&codex_home, &rust_lock_opts, |permit| {
        assert!(is_catalog_write_permit_live(permit));
        assert!(assert_catalog_write_permit(permit, &codex_home).is_ok());
        42
    });
    assert_eq!(res, CatalogSerializationOutcome::Completed(42));

    let bun_lock_script = r#"
import { withCatalogWriteSerialization } from "./src/codex/catalog-write-serialization.ts";
const out = withCatalogWriteSerialization(process.env.TARGET_HOME!, () => "ok-from-bun", {
  intent: "refresh",
  writer: "test-bun",
});
process.stdout.write(JSON.stringify(out));
"#;
    let Some(bun_out) = run_bun_script(
        bun_lock_script,
        &[
            ("TARGET_HOME", codex_home.to_str().unwrap()),
            ("OPENCODEX_HOME", root.join("ocx-home").to_str().unwrap()),
        ],
    ) else {
        let _ = fs::remove_dir_all(&root);
        return;
    };
    assert_eq!(bun_out, r#"{"kind":"completed","value":"ok-from-bun"}"#);

    let sqlite_bytes_before = fs::read(&rust_lock_path).unwrap();
    let res2 = with_catalog_write_serialization(&codex_home, &rust_lock_opts, |_| "rust-again");
    assert_eq!(res2, CatalogSerializationOutcome::Completed("rust-again"));
    let sqlite_bytes_after = fs::read(&rust_lock_path).unwrap();
    assert_eq!(
        sqlite_bytes_before, sqlite_bytes_after,
        "Rust lock acquisition must never truncate or mutate Bun's SQLite lock file"
    );

    let _ = fs::remove_file(&rust_lock_path);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn lock_contention_safety_rejects_concurrent_holder_and_symlinks() {
    let root = fresh_temp_dir("lock-contend");
    let codex_home = root.join("codex-home");
    fs::create_dir_all(&codex_home).unwrap();
    let codex_home = fs::canonicalize(&codex_home).unwrap();
    let lock_cfg = CatalogLockConfig {
        runtime_root: Some(root.join("rt")),
        expected_uid: None,
    };
    let opts = CatalogWriteOptions::new(CatalogWriteIntent::Refresh, "holder")
        .with_lock_config(lock_cfg.clone());

    let inner_outcome = with_catalog_write_serialization(&codex_home, &opts, |permit| {
        assert!(is_catalog_write_permit_live(permit));
        // Concurrent acquisition inside the same process must fail fast with Busy.
        let nested = with_catalog_write_serialization(&codex_home, &opts, |_| "unreachable");
        assert_eq!(
            nested,
            CatalogSerializationOutcome::Unavailable(LockUnavailableReason::Busy)
        );
        // Cross-thread acquisition also fails fast with Busy while lock is held.
        let home_clone = codex_home.clone();
        let opts_clone = opts.clone();
        let thread_res = std::thread::spawn(move || {
            with_catalog_write_serialization(&home_clone, &opts_clone, |_| "unreachable")
        })
        .join()
        .unwrap();
        assert_eq!(
            thread_res,
            CatalogSerializationOutcome::Unavailable(LockUnavailableReason::Busy)
        );
        "done"
    });
    assert_eq!(
        inner_outcome,
        CatalogSerializationOutcome::Completed("done")
    );

    // Symlink at lock file path must be rejected as UnsafePath.
    #[cfg(unix)]
    {
        let lock_path = resolve_catalog_lock_path(&codex_home, &lock_cfg).unwrap();
        let _ = fs::remove_file(&lock_path);
        let decoy = root.join("decoy.sqlite");
        fs::write(&decoy, b"decoy").unwrap();
        std::os::unix::fs::symlink(&decoy, &lock_path).unwrap();
        let symlink_res = with_catalog_write_serialization(&codex_home, &opts, |_| "bad");
        assert_eq!(
            symlink_res,
            CatalogSerializationOutcome::Unavailable(LockUnavailableReason::UnsafePath)
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn writer_and_sync_protect_existing_catalog_from_empty_probe_and_unbacked_clear() {
    let root = fresh_temp_dir("writer-sync");
    let codex_home = root.join("codex-home");
    let config_dir = root.join("ocx-home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let codex_home = fs::canonicalize(&codex_home).unwrap();
    let catalog_path = codex_home.join("catalog.json");

    let initial_native = "{\n  \"models\": [\n    {\n      \"slug\": \"gpt-5.4\",\n      \"display_name\": \"GPT-5.4\",\n      \"visibility\": \"list\"\n    }\n  ]\n}\n";
    fs::write(&catalog_path, initial_native).unwrap();

    let lock_cfg = CatalogLockConfig {
        runtime_root: Some(root.join("rt")),
        expected_uid: None,
    };
    let sync_opts = CodexCatalogSyncOptions {
        codex_home: codex_home.clone(),
        config_dir: config_dir.clone(),
        catalog_path: catalog_path.clone(),
        is_default_catalog: true,
        desired_enabled: true,
        allow_when_desired_disabled: false,
        config_file_backed: true,
        disabled_models: HashSet::new(),
        degraded_providers: HashSet::new(),
        managed_providers: None,
        main_selectors: vec!["work".to_owned()],
        multi_agent_mode: MultiAgentMode::V2Plaintext,
        multi_agent_v2_enabled: true,
        multi_agent_options: MultiAgentModeOptions::default(),
        lock_config: lock_cfg.clone(),
    };

    let models = vec![CatalogModel::minimal("openrouter", "openai/gpt-5")];
    let first = sync_catalog_models(&models, false, &sync_opts);
    assert!(first.catalog_written);
    assert!(first.cache_written);
    assert_eq!(first.skipped_reason, None);

    // Multi-agent v2-plaintext applied strictly LAST stamps "v2" (never "v2-plaintext"),
    // and routed entries carry default tool_mode = "code_mode_only".
    let written_text = fs::read_to_string(&catalog_path).unwrap();
    assert!(written_text.contains("\"multi_agent_version\": \"v2\""));
    assert!(written_text.contains("\"tool_mode\": \"code_mode_only\""));
    assert!(!written_text.contains("v2-plaintext"));

    // Partially degraded provider keeps its persisted rows on disk instead of being wiped.
    let mut degraded_opts = sync_opts.clone();
    degraded_opts
        .degraded_providers
        .insert("openrouter".to_owned());
    let degraded_sync = sync_catalog_models(&[], false, &degraded_opts);
    assert_eq!(degraded_sync.skipped_reason, None);
    assert!(
        fs::read_to_string(&catalog_path)
            .unwrap()
            .contains("openrouter/openai-gpt-5")
    );

    // Pristine backup was published once and never clobbered.
    let backup_path = catalog_backup_path_for(&config_dir, &catalog_path);
    assert_eq!(fs::read_to_string(&backup_path).unwrap(), initial_native);

    // Byte-identical second sync is a no-op (catalog_written == false).
    let second = sync_catalog_models(&models, false, &sync_opts);
    assert!(!second.catalog_written);
    assert!(!second.cache_written);

    // Empty probe failure MUST NEVER overwrite valid existing catalog.
    let empty_fail = sync_catalog_models(&[], true, &sync_opts);
    assert!(!empty_fail.catalog_written);
    assert_eq!(
        empty_fail.skipped_reason,
        Some(SyncSkippedReason::EmptyProbePreservedExisting)
    );
    assert_eq!(fs::read_to_string(&catalog_path).unwrap(), written_text);

    // Unbacked routed clear (config_file_backed == false) must be refused.
    let unbacked_opts = CodexCatalogSyncOptions {
        config_file_backed: false,
        ..sync_opts.clone()
    };
    let refused = sync_catalog_models(&[], false, &unbacked_opts);
    assert!(!refused.catalog_written);
    assert_eq!(
        refused.skipped_reason,
        Some(SyncSkippedReason::UnbackedRoutedRemoval)
    );

    // Cache permit cannot replace active catalog; backup no-replace preserves existing.
    let cache_lock = CatalogWriteOptions::new(CatalogWriteIntent::Cache, "test")
        .with_lock_config(lock_cfg.clone());
    let cache_err = with_catalog_write_serialization(&codex_home, &cache_lock, |permit| {
        let prep = PreparedCatalogFileWrite {
            path: catalog_path.clone(),
            content: "{}".to_owned(),
        };
        assert!(replace_active_codex_catalog(permit, &codex_home, &prep, true, None).is_err());
        let backup_prep = PreparedCatalogFileWrite {
            path: backup_path.clone(),
            content: "SHOULD_NOT_OVERWRITE".to_owned(),
        };
        publish_hashed_codex_catalog_backup(permit, &codex_home, &backup_prep).unwrap()
    });
    assert_eq!(
        cache_err,
        CatalogSerializationOutcome::Completed(CatalogBackupPublication::Preserved)
    );
    assert_eq!(fs::read_to_string(&backup_path).unwrap(), initial_native);

    // Refresh trying to replace non-empty catalog with models: [] is refused at writer boundary.
    let refresh_lock =
        CatalogWriteOptions::new(CatalogWriteIntent::Refresh, "test").with_lock_config(lock_cfg);
    let empty_refusal = with_catalog_write_serialization(&codex_home, &refresh_lock, |permit| {
        let prep = PreparedCatalogFileWrite {
            path: catalog_path.clone(),
            content: "{\n  \"models\": []\n}\n".to_owned(),
        };
        replace_active_codex_catalog(permit, &codex_home, &prep, true, None).unwrap()
    });
    assert_eq!(
        empty_refusal,
        CatalogSerializationOutcome::Completed(CatalogFileReplacement::RefusedEmptyOverwrite)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn self_heal_recovers_corrupted_truncated_catalog_and_enforces_gates_and_rate_limits() {
    let root = fresh_temp_dir("self-heal");
    let codex_home = root.join("codex-home");
    let config_dir = root.join("ocx-home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let codex_home = fs::canonicalize(&codex_home).unwrap();
    let catalog_path = codex_home.join("catalog.json");
    let lock_cfg = CatalogLockConfig {
        runtime_root: Some(root.join("rt")),
        expected_uid: None,
    };

    let valid_backup = "{\n  \"models\": [\n    {\n      \"slug\": \"openrouter/gpt-5\",\n      \"visibility\": \"list\"\n    }\n  ]\n}\n";
    let backup_path = catalog_backup_path_for(&config_dir, &catalog_path);
    fs::write(&backup_path, valid_backup).unwrap();

    // Corrupt/truncate catalog.json mid-stream.
    fs::write(&catalog_path, "{\"models\": [{\"slug\": \"trunc").unwrap();

    let recovered = recover_corrupted_catalog(
        &codex_home,
        &config_dir,
        &catalog_path,
        true,
        None,
        &lock_cfg,
    );
    assert_eq!(
        recovered,
        RecoveryOutcome::RecoveredFrom {
            source: "hashed-backup".to_owned(),
            model_count: 1,
        }
    );
    assert_eq!(
        recover_corrupted_catalog(
            &codex_home,
            &config_dir,
            &catalog_path,
            true,
            None,
            &lock_cfg
        ),
        RecoveryOutcome::AlreadyValid
    );

    // Gate checks match TS precedence.
    let mut gates = CatalogSelfHealGates::default();
    assert!(evaluate_catalog_self_heal_gates(&gates).is_ok());
    gates.is_sibling = true;
    assert_eq!(
        evaluate_catalog_self_heal_gates(&gates),
        Err(CatalogSelfHealGate::Sibling)
    );
    gates.is_sibling = false;
    gates.recovery_pending = true;
    assert_eq!(
        evaluate_catalog_self_heal_gates(&gates),
        Err(CatalogSelfHealGate::RecoveryPending)
    );

    // Rate-limited state machine detects lost routed namespace and heals once.
    let mut state = CatalogSelfHealState::new(CatalogSelfHealConfig::default());
    let open_gates = CatalogSelfHealGates::default();
    let mut enabled = BTreeSet::new();
    enabled.insert("openrouter".to_owned());

    // First tick records baseline (`openrouter`).
    assert!(
        state
            .tick(&catalog_path, &open_gates, &enabled, 1_000, |_| true)
            .is_none()
    );

    // External overwrite wipes routed rows -> next tick triggers heal.
    fs::write(&catalog_path, "{\n  \"models\": []\n}\n").unwrap();
    let record = state
        .tick(&catalog_path, &open_gates, &enabled, 40_000, |lost| {
            assert_eq!(lost, &["openrouter".to_owned()]);
            fs::write(&catalog_path, valid_backup).unwrap();
            true
        })
        .expect("self-heal should fire");
    assert!(record.committed);
    assert_eq!(record.lost_namespaces, 1);

    // Symlinked catalog_path MUST be refused by recover_corrupted_catalog (never clobbered).
    #[cfg(unix)]
    {
        let victim = root.join("victim.json");
        fs::write(&victim, "DO_NOT_OVERWRITE").unwrap();
        let sym_cat = codex_home.join("sym-catalog.json");
        std::os::unix::fs::symlink(&victim, &sym_cat).unwrap();
        let sym_res =
            recover_corrupted_catalog(&codex_home, &config_dir, &sym_cat, false, None, &lock_cfg);
        assert!(matches!(sym_res, RecoveryOutcome::WriteFailed(_)));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "DO_NOT_OVERWRITE");
    }

    // Disabled handle starts zero timers.
    let mut disabled_handle = CatalogSelfHealHandle::start(
        CatalogSelfHealConfig {
            enabled: false,
            ..CatalogSelfHealConfig::default()
        },
        || {},
    );
    assert!(!disabled_handle.is_running());
    disabled_handle.stop();

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn auto_refresh_starts_zero_timers_when_disabled_and_runs_fenced_ticks_when_enabled() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_disabled = Arc::clone(&calls);
    let mut disabled = CatalogAutoRefreshHandle::start(
        CatalogAutoRefreshConfig::disabled(),
        Arc::new(move |_| {
            let c = Arc::clone(&calls_disabled);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                true
            })
        }),
    );
    assert!(!disabled.is_running());
    assert_eq!(disabled.live_interval_ms(), None);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    disabled.stop();

    // Zero interval also starts zero timers (and never panics on Duration::ZERO).
    let zero = CatalogAutoRefreshHandle::start(
        CatalogAutoRefreshConfig {
            enabled: true,
            interval_ms: 0,
            initial_delay_ms: 0,
            enforce_min_interval: true,
        },
        Arc::new(|_| Box::pin(async { true })),
    );
    assert!(!zero.is_running());
    assert_eq!(zero.live_interval_ms(), None);

    // Enabled scheduler runs fenced ticks and stops cleanly.
    let calls_enabled = Arc::clone(&calls);
    let mut enabled = CatalogAutoRefreshHandle::start(
        CatalogAutoRefreshConfig {
            enabled: true,
            interval_ms: 40,
            initial_delay_ms: 10,
            enforce_min_interval: false,
        },
        Arc::new(move |_| {
            let c = Arc::clone(&calls_enabled);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                true
            })
        }),
    );
    assert!(enabled.is_running());
    assert_eq!(enabled.live_interval_ms(), Some(40));
    tokio::time::sleep(Duration::from_millis(80)).await;
    enabled.stop();
    assert!(!enabled.is_running());
    let count_at_stop = calls.load(Ordering::SeqCst);
    assert!(
        count_at_stop >= 1,
        "expected at least one auto-refresh tick"
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        count_at_stop,
        "stopped scheduler must fire zero further ticks"
    );
}
