//! Integration & D12 9-case parity tests for P15-24 (`claude-cli`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ocx_host::acp_adapters::child_process::ChildSpawnSpec;
use ocx_host::acp_adapters::claude_cli::{
    ClaudeAdmissionScope, ClaudeInboundFrame, ClaudeProfileIsolation, ClaudeToolCallOwnerStore,
    ClaudeTurnRequest, ClaudeUsageAdmission, build_claude_cli_env, build_control_cancel,
    build_interrupt_control_request, classify_claude_inbound_frame, handle_inbound_control_request,
    parse_claude_cache_miss_cause, parse_valid_auto_compact_window,
    resolve_claude_profile_isolation, run_claude_cli_turn, valid_claude_profile_slug,
    validate_claude_core_schema, validate_claude_structured_output,
};
use ocx_host::acp_adapters::env_scrub::capture_current_process_env;
use ocx_host::acp_adapters::session_pool::{
    CliSessionPool, SessionFingerprint, SessionPoolConfig, sha256_hex,
};
use serde_json::{Value, json};

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ocx-p15-claude-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create dir");
    dir
}

#[cfg(unix)]
fn set_mode_0700(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
}

#[cfg(unix)]
fn write_fake_claude_cli(dir: &std::path::Path, script_body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-claude.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{script_body}\n")).expect("write fake cli");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    script
}

fn base_fingerprint() -> SessionFingerprint {
    SessionFingerprint {
        model_id: "claude-sonnet-4-6".into(),
        effort: "medium".into(),
        thinking_key: "default".into(),
        system_key: sha256_hex("sys"),
        developer_keys: vec![],
        tools_key: sha256_hex("tools"),
        env_key: sha256_hex("env"),
        profile_name: "work".into(),
        executable_identity: "fake-claude-1".into(),
    }
}

#[test]
fn p15_24_stream_json_control_codec_and_fail_closed_handlers() {
    assert_eq!(
        classify_claude_inbound_frame(&json!({"type": "keep_alive"})),
        ClaudeInboundFrame::KeepAlive
    );
    assert_eq!(
        classify_claude_inbound_frame(&json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": "req_1", "response": { "ok": true } }
        })),
        ClaudeInboundFrame::ControlResponseSuccess {
            request_id: "req_1".into(),
            response: json!({ "ok": true }),
        }
    );
    assert_eq!(
        classify_claude_inbound_frame(&json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": "req_2", "error": "boom" }
        })),
        ClaudeInboundFrame::ControlResponseError {
            request_id: "req_2".into(),
            error: "boom".into(),
        }
    );
    assert_eq!(
        classify_claude_inbound_frame(&build_control_cancel("req_3")),
        ClaudeInboundFrame::ControlCancelRequest {
            request_id: "req_3".into(),
        }
    );
    let intr = build_interrupt_control_request("req_4", Some(true));
    assert_eq!(intr["request"]["subtype"], "interrupt");
    assert_eq!(intr["request"]["cancel_queued"], true);

    let allowed: BTreeSet<String> = ["mcp__opencodex__read_file".to_owned()]
        .into_iter()
        .collect();

    // Active turn + declared tool -> allow.
    let allow_req = json!({
        "subtype": "can_use_tool",
        "tool_name": "mcp__opencodex__read_file",
        "tool_use_id": "tu_1",
        "input": { "path": "README.md" }
    });
    let allow_reply =
        handle_inbound_control_request("r1", allow_req.as_object().unwrap(), true, &allowed);
    assert_eq!(allow_reply["response"]["response"]["behavior"], "allow");

    // Inactive turn -> deny even for declared tool.
    let inactive_reply =
        handle_inbound_control_request("r2", allow_req.as_object().unwrap(), false, &allowed);
    assert_eq!(inactive_reply["response"]["response"]["behavior"], "deny");

    // Built-in undeclared tool -> deny.
    let builtin_req =
        json!({ "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu_2" });
    let builtin_reply =
        handle_inbound_control_request("r3", builtin_req.as_object().unwrap(), true, &allowed);
    assert_eq!(builtin_reply["response"]["response"]["behavior"], "deny");

    // Empty tool_use_id -> deny even for declared tool.
    let empty_id_req = json!({
        "subtype": "can_use_tool",
        "tool_name": "mcp__opencodex__read_file",
        "tool_use_id": "   "
    });
    let empty_id_reply =
        handle_inbound_control_request("r3b", empty_id_req.as_object().unwrap(), true, &allowed);
    assert_eq!(empty_id_reply["response"]["response"]["behavior"], "deny");

    // Hook, MCP message, UI push/request/elicitation, unknown subtype.
    let hook = handle_inbound_control_request(
        "r4",
        json!({"subtype":"hook_callback","callback_id":"cb1"})
            .as_object()
            .unwrap(),
        true,
        &allowed,
    );
    assert_eq!(hook["response"]["subtype"], "error");
    let mcp = handle_inbound_control_request(
        "r5",
        json!({"subtype":"mcp_message","server_name":"srv"})
            .as_object()
            .unwrap(),
        true,
        &allowed,
    );
    assert_eq!(mcp["response"]["subtype"], "error");
    let push = handle_inbound_control_request(
        "r6",
        json!({"subtype":"ui_push"}).as_object().unwrap(),
        true,
        &allowed,
    );
    assert_eq!(push["response"]["subtype"], "success");
    let elicit = handle_inbound_control_request(
        "r7",
        json!({"subtype":"elicitation"}).as_object().unwrap(),
        true,
        &allowed,
    );
    assert_eq!(elicit["response"]["response"]["action"], "cancel");
    let unknown = handle_inbound_control_request(
        "r8",
        json!({"subtype":"mystery"}).as_object().unwrap(),
        true,
        &allowed,
    );
    assert_eq!(unknown["response"]["subtype"], "error");

    // Auto-compact window parsing.
    assert_eq!(parse_valid_auto_compact_window(Some("200k")), Some(200_000));
    assert_eq!(parse_valid_auto_compact_window(Some("1M")), Some(1_000_000));
    assert_eq!(parse_valid_auto_compact_window(Some("99k")), None);
    assert_eq!(parse_valid_auto_compact_window(Some("0100k")), None);
    assert_eq!(parse_valid_auto_compact_window(Some("2m")), None);

    // Cache-miss allowlist & <synthetic> skip.
    assert_eq!(
        parse_claude_cache_miss_cause(&json!({
            "model": "claude-sonnet-4-6",
            "diagnostics": { "cache_miss_cause": { "type": "tools_changed" } }
        }))
        .as_deref(),
        Some("tools_changed")
    );
    assert_eq!(
        parse_claude_cache_miss_cause(&json!({
            "model": "<synthetic>",
            "diagnostics": { "cache_miss_cause": "tools_changed" }
        })),
        None
    );
    assert_eq!(
        parse_claude_cache_miss_cause(&json!({
            "model": "claude-sonnet-4-6",
            "diagnostics": { "cache_miss_cause": "untrusted_vendor_leak" }
        })),
        None
    );
}

#[cfg(unix)]
#[test]
fn p15_24_multi_claude_config_dir_isolation_usage_admission_and_owners() {
    let root = unique_dir("profiles");
    let default_home = root.join("default-claude");
    let profiles_root = root.join("claude-cli-profiles");
    let prof_a = profiles_root.join("team-a");
    let prof_b = profiles_root.join("team-b");
    std::fs::create_dir_all(&default_home).unwrap();
    std::fs::create_dir_all(&prof_a).unwrap();
    std::fs::create_dir_all(&prof_b).unwrap();
    set_mode_0700(&profiles_root);
    set_mode_0700(&prof_a);
    set_mode_0700(&prof_b);

    assert!(valid_claude_profile_slug("team-a"));
    assert!(!valid_claude_profile_slug("default"));
    assert!(!valid_claude_profile_slug("../escape"));
    assert!(!valid_claude_profile_slug("UPPER"));

    let iso_a = resolve_claude_profile_isolation(&profiles_root, &default_home, "team-a")
        .expect("resolve team-a");
    let iso_b = resolve_claude_profile_isolation(&profiles_root, &default_home, "team-b")
        .expect("resolve team-b");
    assert_ne!(iso_a.config_dir, iso_b.config_dir);
    assert_ne!(iso_a.authority, iso_b.authority);

    // Overlap with default ~/.claude (existing OR nonexistent nested child) must be rejected.
    let err = resolve_claude_profile_isolation(&root, &default_home, "default-claude");
    assert!(err.is_err());
    let nonexistent_nested = prof_a.join("future-default-claude");
    assert!(
        resolve_claude_profile_isolation(&profiles_root, &nonexistent_nested, "team-a").is_err()
    );

    // Env scrubbing pins canonical CLAUDE_CONFIG_DIR and never leaks ANTHROPIC_API_KEY.
    let mut host = BTreeMap::new();
    host.insert("PATH".into(), "/usr/bin".into());
    host.insert("ANTHROPIC_API_KEY".into(), "sk-ant-secret".into());
    host.insert("CLAUDE_CONFIG_DIR".into(), "/hijack".into());
    host.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), "250k".into());
    let env_a = build_claude_cli_env(&host, "/tmp/ws", &iso_a, true);
    assert!(!env_a.contains_key("ANTHROPIC_API_KEY"));
    assert_eq!(
        env_a.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(
            std::fs::canonicalize(&prof_a)
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        env_a
            .get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .map(String::as_str),
        Some("250000")
    );
    assert_eq!(
        env_a.get("MCP_CONNECTION_NONBLOCKING").map(String::as_str),
        Some("0")
    );

    // Usage admission: paid spend guard, account exhaustion, model-scoped exhaustion.
    let mut admission = ClaudeUsageAdmission::default();
    let paid_denied = admission.check("acct-a", "opus", true, 10_000);
    assert!(!paid_denied.allowed);
    admission.set_paid_usage_allowed("acct-a", true);
    assert!(admission.check("acct-a", "opus", true, 10_000).allowed);

    admission.record_model_exhausted("acct-a", "opus", 20_000);
    let opus_blocked = admission.check("acct-a", "opus", false, 15_000);
    assert!(!opus_blocked.allowed);
    assert_eq!(opus_blocked.scope, Some(ClaudeAdmissionScope::Model));
    assert!(admission.check("acct-a", "sonnet", false, 15_000).allowed);

    admission.record_account_exhausted("acct-a", 30_000);
    let acct_blocked = admission.check("acct-a", "sonnet", false, 15_000);
    assert!(!acct_blocked.allowed);
    assert_eq!(acct_blocked.scope, Some(ClaudeAdmissionScope::Account));

    // Tool-call owner isolation across profiles.
    let mut owners = ClaudeToolCallOwnerStore::default();
    owners.remember("call-1", &iso_a, 1_000);
    assert!(owners.matches_profile("call-1", &iso_a, 2_000));
    assert!(!owners.matches_profile("call-1", &iso_b, 2_000));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p15_24_structured_output_schema_and_validation() {
    let schema = json!({
        "type": "object",
        "properties": {
            "status": { "type": "string", "enum": ["ok", "fail"] },
            "count": { "type": "integer" }
        },
        "required": ["status", "count"],
        "additionalProperties": false
    });
    validate_claude_core_schema(&schema).expect("valid core schema");
    let valid = validate_claude_structured_output(Some(&schema), r#"{"status":"ok","count":3}"#)
        .expect("valid output");
    assert_eq!(valid["count"], 3);

    // Extra property rejected.
    assert!(
        validate_claude_structured_output(
            Some(&schema),
            r#"{"status":"ok","count":3,"extra":true}"#
        )
        .is_err()
    );
    // Unsupported keyword rejected.
    assert!(validate_claude_core_schema(&json!({ "type": "object", "oneOf": [] })).is_err());
    // Non-object root rejected.
    assert!(validate_claude_core_schema(&json!({ "type": "array" })).is_err());
}

#[cfg(unix)]
#[test]
fn p15_24_d12_nine_case_parity_with_fake_cli_harness() {
    let dir = unique_dir("d12-harness");
    let env = build_claude_cli_env(
        &capture_current_process_env(),
        &dir.to_string_lossy(),
        &ClaudeProfileIsolation {
            profile_name: "default".into(),
            is_default: true,
            config_dir: None,
            authority: "default".into(),
        },
        false,
    );

    // Persistent multi-turn fake CLI supporting:
    // Case 1 (live reuse), Case 2 (--resume cold start), Case 3 (keep_alive),
    // Case 4 (declared tool capture), Case 5 (undeclared Bash deny),
    // Case 6 (hook/elicitation fail-closed), Case 7 (structured output pass/fail),
    // Case 8 (truncated stream -> corrupted session refusal), Case 9 (cache_miss telemetry).
    let fake_cli = write_fake_claude_cli(
        &dir,
        r#"
mode="normal"
for arg in "$@"; do
  case "$arg" in
    --mode=*) mode="${arg#--mode=}" ;;
  esac
done
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"req_1_init0001","response":{"commands":[]}}}\n'
      ;;
    *'"type":"user"'*)
      if [ "$mode" = "truncate" ]; then
        printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}}\n'
        exit 1
      fi
      printf '{"type":"keep_alive"}\n'
      printf '{"type":"assistant","model":"claude-sonnet-4-6","diagnostics":{"cache_miss_cause":"tools_changed"}}\n'
      if [ "$mode" = "tools" ]; then
        printf '{"type":"control_request","request_id":"cli_1","request":{"subtype":"can_use_tool","tool_name":"mcp__opencodex__lookup","tool_use_id":"call_42","input":{"q":"rust"}}}\n'
        IFS= read -r _r1
        printf '{"type":"control_request","request_id":"cli_2","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"call_99","input":{"cmd":"rm"}}}\n'
        IFS= read -r _r2
        printf '{"type":"control_request","request_id":"cli_3","request":{"subtype":"hook_callback","callback_id":"hk1"}}\n'
        IFS= read -r _r3
        printf '{"type":"control_request","request_id":"cli_4","request":{"subtype":"elicitation"}}\n'
        IFS= read -r _r4
      fi
      if [ "$mode" = "json-ok" ]; then
        printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"{\\"ok\\":true}"}}}\n'
      elif [ "$mode" = "json-bad" ]; then
        printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"not-json"}}}\n'
      else
        printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello-from-cli"}}}\n'
      fi
      printf '{"type":"result","subtype":"success","is_error":false,"session_id":"sess-d12-1","usage":{"input_tokens":12,"output_tokens":7}}\n'
      if [ "$mode" = "oneshot" ]; then
        exit 0
      fi
      ;;
  esac
done
"#,
    );

    // Cases 1, 3, 9: initial turn + persistent live reuse + keep_alive + cache_miss telemetry.
    let mut pool = CliSessionPool::new(SessionPoolConfig::default());
    let fp = base_fingerprint();
    let h_u1 = sha256_hex("u1");
    let spec = ChildSpawnSpec::new(&fake_cli, vec![], env.clone());
    let t1 = run_claude_cli_turn(
        &mut pool,
        &spec,
        &ClaudeTurnRequest {
            owner_key: "owner-1",
            fingerprint: fp.clone(),
            message_hashes: vec![h_u1.clone()],
            returned_tool_call_ids: vec![],
            user_prompt: "first",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: None,
            expect_json_object: false,
            now_ms: 1_000,
        },
    )
    .expect("turn 1");
    assert_eq!(t1.text, "hello-from-cli");
    assert_eq!(t1.keep_alive_count, 1);
    assert_eq!(t1.cache_miss_causes, vec!["tools_changed"]);
    assert!(!t1.reused_live_session);

    let t2 = run_claude_cli_turn(
        &mut pool,
        &spec,
        &ClaudeTurnRequest {
            owner_key: "owner-1",
            fingerprint: fp.clone(),
            message_hashes: vec![
                h_u1.clone(),
                sha256_hex("assistant:hello-from-cli"),
                sha256_hex("u2"),
            ],
            returned_tool_call_ids: vec![],
            user_prompt: "second",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: None,
            expect_json_object: false,
            now_ms: 2_000,
        },
    )
    .expect("turn 2 live reuse");
    assert!(t2.reused_live_session);
    assert_eq!(t2.resumed_session_id.as_deref(), Some("sess-d12-1"));

    // Case 2: cold --resume when live child exits.
    let mut cold_pool = CliSessionPool::new(SessionPoolConfig {
        max_live_sessions: 0,
        ..SessionPoolConfig::default()
    });
    let oneshot_spec = ChildSpawnSpec::new(&fake_cli, vec!["--mode=oneshot".into()], env.clone());
    let c1 = run_claude_cli_turn(
        &mut cold_pool,
        &oneshot_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-cold",
            fingerprint: fp.clone(),
            message_hashes: vec![h_u1.clone()],
            returned_tool_call_ids: vec![],
            user_prompt: "first",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: None,
            expect_json_object: false,
            now_ms: 1_000,
        },
    )
    .expect("cold turn 1");
    assert_eq!(c1.session_id.as_deref(), Some("sess-d12-1"));
    let c2 = run_claude_cli_turn(
        &mut cold_pool,
        &oneshot_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-cold",
            fingerprint: fp.clone(),
            message_hashes: vec![
                h_u1.clone(),
                sha256_hex("assistant:hello-from-cli"),
                sha256_hex("u2"),
            ],
            returned_tool_call_ids: vec![],
            user_prompt: "second",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: None,
            expect_json_object: false,
            now_ms: 2_000,
        },
    )
    .expect("cold turn 2 resume");
    assert!(!c2.reused_live_session);
    assert_eq!(c2.resumed_session_id.as_deref(), Some("sess-d12-1"));

    // Cases 4, 5, 6: declared tool allowed & captured; Bash denied; hook error; elicitation cancel.
    let tools_spec = ChildSpawnSpec::new(&fake_cli, vec!["--mode=tools".into()], env.clone());
    let allowed: BTreeSet<String> = ["mcp__opencodex__lookup".into()].into_iter().collect();
    let t_tools = run_claude_cli_turn(
        &mut pool,
        &tools_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-tools",
            fingerprint: fp.clone(),
            message_hashes: vec![h_u1.clone()],
            returned_tool_call_ids: vec![],
            user_prompt: "tools",
            allowed_tool_names: allowed.clone(),
            structured_schema: None,
            expect_json_object: false,
            now_ms: 3_000,
        },
    )
    .expect("tools turn");
    assert_eq!(t_tools.captured_tools.len(), 1);
    assert_eq!(t_tools.captured_tools[0].id, "call_42");
    assert_eq!(t_tools.control_responses_sent.len(), 4);
    assert_eq!(
        t_tools.control_responses_sent[0]["response"]["response"]["behavior"],
        "allow"
    );
    assert_eq!(
        t_tools.control_responses_sent[1]["response"]["response"]["behavior"],
        "deny"
    );
    assert_eq!(
        t_tools.control_responses_sent[2]["response"]["subtype"],
        "error"
    );
    assert_eq!(
        t_tools.control_responses_sent[3]["response"]["response"]["action"],
        "cancel"
    );

    // Follow-up turn returning captured tool call ID resumes the live session.
    let t_tools_resume = run_claude_cli_turn(
        &mut pool,
        &tools_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-tools",
            fingerprint: fp.clone(),
            message_hashes: vec![
                h_u1.clone(),
                sha256_hex("assistant:hello-from-cli"),
                sha256_hex("tool_result:call_42"),
            ],
            returned_tool_call_ids: vec!["call_42".into()],
            user_prompt: "after tool",
            allowed_tool_names: allowed,
            structured_schema: None,
            expect_json_object: false,
            now_ms: 3_500,
        },
    )
    .expect("tools follow-up resume");
    assert!(t_tools_resume.reused_live_session);

    // Case 7: structured output conformance pass & fail.
    let schema: Value = json!({
        "type": "object",
        "properties": { "ok": { "type": "boolean" } },
        "required": ["ok"],
        "additionalProperties": false
    });
    let ok_spec = ChildSpawnSpec::new(&fake_cli, vec!["--mode=json-ok".into()], env.clone());
    let t_ok = run_claude_cli_turn(
        &mut pool,
        &ok_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-json-ok",
            fingerprint: fp.clone(),
            message_hashes: vec![h_u1.clone()],
            returned_tool_call_ids: vec![],
            user_prompt: "json",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: Some(&schema),
            expect_json_object: false,
            now_ms: 4_000,
        },
    )
    .expect("json ok");
    assert_eq!(t_ok.structured_output, Some(json!({ "ok": true })));
    assert!(t_ok.error.is_none());

    let bad_spec = ChildSpawnSpec::new(&fake_cli, vec!["--mode=json-bad".into()], env.clone());
    let t_bad = run_claude_cli_turn(
        &mut pool,
        &bad_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-json-bad",
            fingerprint: fp.clone(),
            message_hashes: vec![h_u1.clone()],
            returned_tool_call_ids: vec![],
            user_prompt: "json",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: Some(&schema),
            expect_json_object: false,
            now_ms: 4_500,
        },
    )
    .expect("json bad");
    assert!(t_bad.error.is_some());

    // Case 8: truncated stream marks session corrupted (0 broken resumes).
    let trunc_spec = ChildSpawnSpec::new(&fake_cli, vec!["--mode=truncate".into()], env);
    let trunc_err = run_claude_cli_turn(
        &mut pool,
        &trunc_spec,
        &ClaudeTurnRequest {
            owner_key: "owner-1",
            fingerprint: fp,
            message_hashes: vec![h_u1],
            returned_tool_call_ids: vec![],
            user_prompt: "boom",
            allowed_tool_names: BTreeSet::new(),
            structured_schema: None,
            expect_json_object: false,
            now_ms: 5_000,
        },
    );
    assert!(trunc_err.is_err());

    pool.shutdown_all();
    cold_pool.shutdown_all();
    let _ = std::fs::remove_dir_all(&dir);
}
