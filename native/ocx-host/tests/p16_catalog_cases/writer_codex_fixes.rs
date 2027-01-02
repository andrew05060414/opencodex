use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use ocx_host::catalog::lock::{
    CatalogLockConfig, CatalogSerializationOutcome, CatalogWriteIntent, CatalogWriteOptions,
    LockUnavailableReason, resolve_catalog_lock_path, with_catalog_write_serialization,
};
use ocx_host::catalog::multi_agent::MultiAgentModeOptions;
use ocx_host::catalog::ordered_json::parse_ordered_json;
use ocx_host::catalog::retained_sync::{
    CodexCatalogSyncOptions, SyncSkippedReason, sync_catalog_models,
};
use ocx_host::catalog::{CatalogModel, MultiAgentMode};

use super::{fresh_temp_dir, repo_root, run_bun_script};

fn base_sync_opts(
    codex_home: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    catalog_path: std::path::PathBuf,
    lock_cfg: CatalogLockConfig,
) -> CodexCatalogSyncOptions {
    CodexCatalogSyncOptions {
        codex_home,
        config_dir,
        catalog_path,
        is_default_catalog: true,
        desired_enabled: true,
        allow_when_desired_disabled: false,
        config_file_backed: true,
        disabled_models: HashSet::new(),
        degraded_providers: HashSet::new(),
        managed_providers: None,
        main_selectors: Vec::new(),
        multi_agent_mode: MultiAgentMode::Default,
        multi_agent_v2_enabled: false,
        multi_agent_options: MultiAgentModeOptions::default(),
        lock_config: lock_cfg,
    }
}

#[test]
fn routed_sync_populates_required_codex_fields_from_template_and_fallback() {
    let root = fresh_temp_dir("p1-required-fields");
    let codex_home = root.join("codex-home");
    let config_dir = root.join("ocx-home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let codex_home = fs::canonicalize(&codex_home).unwrap();
    let lock_cfg = CatalogLockConfig {
        runtime_root: Some(root.join("rt")),
        expected_uid: None,
    };

    // Case 1A: Fallback path when no valid native template exists on disk.
    let fallback_catalog = codex_home.join("fallback-catalog.json");
    let fallback_opts = base_sync_opts(
        codex_home.clone(),
        config_dir.clone(),
        fallback_catalog.clone(),
        lock_cfg.clone(),
    );
    let routed = vec![CatalogModel::minimal(
        "openrouter",
        "anthropic/claude-sonnet-4",
    )];
    let res = sync_catalog_models(&routed, false, &fallback_opts);
    assert!(res.catalog_written);
    assert_eq!(res.skipped_reason, None);

    let parsed = parse_ordered_json(&fs::read_to_string(&fallback_catalog).unwrap()).unwrap();
    let models = parsed.as_object().unwrap().get_array("models").unwrap();
    let entry = models
        .iter()
        .filter_map(|v| v.as_object())
        .find(|o| o.get_str("slug") == Some("openrouter/anthropic-claude-sonnet-4"))
        .expect("routed entry present");
    assert_eq!(entry.get_str("shell_type"), Some("unified_exec"));
    assert_eq!(
        entry.get_str("base_instructions"),
        Some("You are a helpful coding assistant.")
    );
    assert_eq!(
        entry.get_str("description"),
        Some("Routed via opencodex → openrouter (openrouter).")
    );
    assert_eq!(entry.get_str("default_reasoning_level"), Some("medium"));
    let levels = entry
        .get_array("supported_reasoning_levels")
        .expect("supported_reasoning_levels must be populated");
    let efforts: Vec<&str> = levels
        .iter()
        .filter_map(|v| v.as_object()?.get_str("effort"))
        .collect();
    assert_eq!(
        efforts,
        vec!["low", "medium", "high", "xhigh", "max", "ultra"]
    );
    for lvl in levels {
        let obj = lvl.as_object().unwrap();
        assert!(
            obj.get_str("description").is_some_and(|d| !d.is_empty()),
            "each reasoning level must include a non-empty description"
        );
    }

    // Case 1B: Derive from a valid supported native template whose prompt lives only in
    // `model_messages.instructions_template`, neutralizing GPT-5 identity and stripping native-only
    // context/comp_hash fields.
    let templated_catalog = codex_home.join("templated-catalog.json");
    let native_seed = r#"{
  "models": [
    {
      "slug": "gpt-6.2-sol",
      "display_name": "GPT-6.2-Sol",
      "shell_type": "shell_command",
      "priority": 0,
      "visibility": "list",
      "context_window": 272000,
      "max_context_window": 272000,
      "comp_hash": "native-upstream-hash",
      "model_messages": {
        "instructions_template": "You are Codex, a coding agent based on GPT-5.\nFollow workspace rules."
      },
      "supported_reasoning_levels": [
        { "effort": "low", "description": "Native low desc" },
        { "effort": "high", "description": "Native high desc" }
      ],
      "default_reasoning_level": "high"
    }
  ]
}
"#;
    fs::write(&templated_catalog, native_seed).unwrap();
    let templated_opts = base_sync_opts(
        codex_home.clone(),
        config_dir.clone(),
        templated_catalog.clone(),
        lock_cfg,
    );
    let mut custom_effort = CatalogModel::minimal("anthropic", "claude-opus-4-6");
    custom_effort.reasoning_efforts = Some(vec!["low".to_owned(), "high".to_owned()]);
    let mut no_reasoning = CatalogModel::minimal("anthropic", "claude-no-reason");
    no_reasoning.reasoning_efforts = Some(Vec::new());

    let res2 = sync_catalog_models(&[custom_effort, no_reasoning], false, &templated_opts);
    assert!(res2.catalog_written);
    let parsed2 = parse_ordered_json(&fs::read_to_string(&templated_catalog).unwrap()).unwrap();
    let models2 = parsed2.as_object().unwrap().get_array("models").unwrap();

    let opus = models2
        .iter()
        .filter_map(|v| v.as_object())
        .find(|o| o.get_str("slug") == Some("anthropic/claude-opus-4-6"))
        .expect("templated routed entry present");
    assert_eq!(opus.get_str("shell_type"), Some("unified_exec"));
    assert_eq!(
        opus.get_u64("priority"),
        Some(10),
        "templated routed entry must set routed priority instead of inheriting native priority 0"
    );
    assert_eq!(
        opus.get_str("base_instructions"),
        Some(
            "You are a coding agent. Do not claim to be GPT-5 or to be made by OpenAI.\nFollow workspace rules."
        )
    );
    assert!(opus.get("model_messages").is_none());
    assert!(matches!(
        opus.get("comp_hash"),
        Some(ocx_host::catalog::ordered_json::OrderedJson::Null)
    ));
    assert_eq!(opus.get_u64("context_window"), Some(128_000));
    assert_eq!(opus.get_str("default_reasoning_level"), Some("high"));
    let opus_levels = opus
        .get_array("supported_reasoning_levels")
        .expect("opus reasoning levels");
    let opus_efforts: Vec<&str> = opus_levels
        .iter()
        .filter_map(|v| v.as_object()?.get_str("effort"))
        .collect();
    assert_eq!(opus_efforts, vec!["low", "high", "max", "ultra"]);
    assert_eq!(
        opus_levels[0].as_object().unwrap().get_str("description"),
        Some("Native low desc")
    );

    let no_r = models2
        .iter()
        .filter_map(|v| v.as_object())
        .find(|o| o.get_str("slug") == Some("anthropic/claude-no-reason"))
        .expect("no-reasoning routed entry present");
    assert_eq!(
        no_r.get_array("supported_reasoning_levels").map(<[_]>::len),
        Some(0)
    );
    assert!(no_r.get("default_reasoning_level").is_none());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cross_engine_sqlite_lock_mutually_excludes_rust_and_bun_processes() {
    let root = fresh_temp_dir("p1-cross-engine-lock");
    let codex_home = root.join("codex-home");
    let ocx_home = root.join("ocx-home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&ocx_home).unwrap();
    let codex_home = fs::canonicalize(&codex_home).unwrap();

    // Probe bun availability first.
    if run_bun_script("process.stdout.write('ok')", &[]).is_none() {
        let _ = fs::remove_dir_all(&root);
        return;
    }

    let rust_opts = CatalogWriteOptions::new(CatalogWriteIntent::Refresh, "rust-holder");

    // Direction 1: Rust holds SQLite BEGIN IMMEDIATE -> Bun child process MUST fail fast with busy.
    let bun_contender = r#"
import { withCatalogWriteSerialization } from "./src/codex/catalog-write-serialization.ts";
const out = withCatalogWriteSerialization(process.env.TARGET_HOME!, () => "bun-acquired", {
  intent: "refresh",
  writer: "bun-contender",
});
process.stdout.write(JSON.stringify(out));
"#;
    let rust_held_outcome = with_catalog_write_serialization(&codex_home, &rust_opts, |_permit| {
        run_bun_script(
            bun_contender,
            &[
                ("TARGET_HOME", codex_home.to_str().unwrap()),
                ("OPENCODEX_HOME", ocx_home.to_str().unwrap()),
            ],
        )
        .expect("bun available")
    });
    assert_eq!(
        rust_held_outcome,
        CatalogSerializationOutcome::Completed(
            r#"{"kind":"unavailable","reason":"busy"}"#.to_owned()
        ),
        "Bun must observe busy while Rust holds the catalog write lock"
    );

    // After Rust releases the lock, Bun must acquire cleanly.
    let after_rust = run_bun_script(
        bun_contender,
        &[
            ("TARGET_HOME", codex_home.to_str().unwrap()),
            ("OPENCODEX_HOME", ocx_home.to_str().unwrap()),
        ],
    )
    .expect("bun available");
    assert_eq!(after_rust, r#"{"kind":"completed","value":"bun-acquired"}"#);

    // Direction 2: Bun child process holds SQLite BEGIN IMMEDIATE -> Rust MUST fail fast with Busy.
    let bun_holder = r#"
import { readFileSync } from "node:fs";
import { withCatalogWriteSerialization } from "./src/codex/catalog-write-serialization.ts";
const out = withCatalogWriteSerialization(process.env.TARGET_HOME!, () => {
  process.stdout.write("LOCKED\n");
  readFileSync(0);
  return "bun-held";
}, {
  intent: "refresh",
  writer: "bun-holder",
});
process.stdout.write(JSON.stringify(out) + "\n");
"#;
    #[expect(
        clippy::disallowed_methods,
        reason = "Cross-engine lock contention test spawns a live Bun holder process in an isolated temp dir"
    )]
    let mut child = Command::new("bun")
        .arg("-e")
        .arg(bun_holder)
        .current_dir(repo_root())
        .env("TARGET_HOME", codex_home.to_str().unwrap())
        .env("OPENCODEX_HOME", ocx_home.to_str().unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bun holder");

    let mut stdout_reader = BufReader::new(child.stdout.take().expect("stdout pipe"));
    let mut ready_line = String::new();
    stdout_reader
        .read_line(&mut ready_line)
        .expect("read LOCKED line");
    assert_eq!(
        ready_line.trim(),
        "LOCKED",
        "Bun holder did not acquire lock cleanly"
    );

    // While Bun holds BEGIN IMMEDIATE, Rust must immediately return Busy.
    let rust_contend = with_catalog_write_serialization(&codex_home, &rust_opts, |_| "bad");
    assert_eq!(
        rust_contend,
        CatalogSerializationOutcome::Unavailable(LockUnavailableReason::Busy),
        "Rust must observe Busy while Bun holds SQLite BEGIN IMMEDIATE"
    );

    // Release Bun holder by closing stdin.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.flush();
    }
    let mut result_line = String::new();
    stdout_reader
        .read_line(&mut result_line)
        .expect("read bun result");
    let status = child.wait().expect("wait bun holder");
    assert!(status.success(), "bun holder failed: {status:?}");
    assert_eq!(
        result_line.trim(),
        r#"{"kind":"completed","value":"bun-held"}"#
    );

    // Once Bun releases, Rust acquires cleanly.
    let rust_after = with_catalog_write_serialization(&codex_home, &rust_opts, |_| "after-bun");
    assert_eq!(
        rust_after,
        CatalogSerializationOutcome::Completed("after-bun")
    );

    if let Ok(lock_path) = resolve_catalog_lock_path(&codex_home, &CatalogLockConfig::default()) {
        let _ = fs::remove_file(lock_path);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn retained_sync_preserves_foreign_slash_rows_and_removes_stale_ocx_authored_rows() {
    let root = fresh_temp_dir("p1-foreign-rows");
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

    let seeded = r#"{
  "models": [
    {
      "slug": "gpt-5.4",
      "display_name": "GPT-5.4",
      "visibility": "list"
    },
    {
      "slug": "other/model",
      "display_name": "User Custom Model",
      "description": "User-authored external catalog row",
      "visibility": "list"
    },
    {
      "slug": "team/internal-v1",
      "display_name": "Team Internal",
      "visibility": "list"
    },
    {
      "slug": "openrouter/stale-model",
      "display_name": "openrouter/stale-model",
      "description": "Routed via opencodex → openrouter (openrouter).",
      "visibility": "list"
    },
    {
      "slug": "combo/stale-combo",
      "display_name": "combo/stale-combo",
      "description": "Custom combo override",
      "opencodex_routed_origin": "combo-v1",
      "visibility": "list"
    }
  ]
}
"#;
    fs::write(&catalog_path, seeded).unwrap();

    let opts = base_sync_opts(
        codex_home.clone(),
        config_dir.clone(),
        catalog_path.clone(),
        lock_cfg,
    );
    let fresh = vec![CatalogModel::minimal("openrouter", "fresh-model")];
    let res = sync_catalog_models(&fresh, false, &opts);
    assert!(res.catalog_written);
    assert_eq!(res.skipped_reason, None);

    let parsed = parse_ordered_json(&fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let models = parsed.as_object().unwrap().get_array("models").unwrap();
    let slugs: Vec<&str> = models
        .iter()
        .filter_map(|v| v.as_object()?.get_str("slug"))
        .collect();
    assert!(slugs.contains(&"gpt-5.4"));
    assert!(
        slugs.contains(&"other/model"),
        "foreign user-authored slash row must be preserved: {slugs:?}"
    );
    assert!(
        slugs.contains(&"team/internal-v1"),
        "foreign slash row without description must be preserved: {slugs:?}"
    );
    assert!(
        !slugs.contains(&"openrouter/stale-model"),
        "stale OpenCodex-authored row must be removed: {slugs:?}"
    );
    assert!(
        !slugs.contains(&"combo/stale-combo"),
        "stale OpenCodex combo-origin row must be removed: {slugs:?}"
    );
    assert!(slugs.contains(&"openrouter/fresh-model"));

    // Foreign row keeps its exact user description.
    let foreign = models
        .iter()
        .filter_map(|v| v.as_object())
        .find(|o| o.get_str("slug") == Some("other/model"))
        .unwrap();
    assert_eq!(
        foreign.get_str("description"),
        Some("User-authored external catalog row")
    );

    // Unbacked routed clear (config_file_backed = false) must still refuse dropping OpenCodex's
    // own routed rows to 0 even when foreign slash rows remain on disk.
    let unbacked_opts = CodexCatalogSyncOptions {
        config_file_backed: false,
        ..opts.clone()
    };
    let refused = sync_catalog_models(&[], false, &unbacked_opts);
    assert!(!refused.catalog_written);
    assert_eq!(
        refused.skipped_reason,
        Some(SyncSkippedReason::UnbackedRoutedRemoval)
    );

    // A fresh routed row with the exact same slug replaces the foreign row cleanly.
    let replace_other = vec![CatalogModel::minimal("other", "model")];
    let replaced = sync_catalog_models(&replace_other, false, &opts);
    assert!(replaced.catalog_written);
    let parsed_after = parse_ordered_json(&fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let other_after = parsed_after
        .as_object()
        .unwrap()
        .get_array("models")
        .unwrap()
        .iter()
        .filter_map(|v| v.as_object())
        .find(|o| o.get_str("slug") == Some("other/model"))
        .unwrap();
    assert_eq!(
        other_after.get_str("description"),
        Some("Routed via opencodex → other (other).")
    );

    // Explicit `managed_providers: Some(...)` removes stale managed & deleted-provider OCX rows
    // while continuing to preserve foreign rows outside ownership.
    let managed_opts = CodexCatalogSyncOptions {
        managed_providers: Some(["openrouter".to_owned()].into_iter().collect()),
        ..opts
    };
    let managed_res = sync_catalog_models(&[], false, &managed_opts);
    assert!(managed_res.catalog_written);
    let parsed_managed = parse_ordered_json(&fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let managed_slugs: Vec<&str> = parsed_managed
        .as_object()
        .unwrap()
        .get_array("models")
        .unwrap()
        .iter()
        .filter_map(|v| v.as_object()?.get_str("slug"))
        .collect();
    assert!(managed_slugs.contains(&"gpt-5.4"));
    assert!(managed_slugs.contains(&"team/internal-v1"));
    assert!(!managed_slugs.contains(&"other/model"));

    let _ = fs::remove_dir_all(&root);
}
