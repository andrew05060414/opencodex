//! Interactive stream-json turn execution for `claude-cli` (P15-24, fake CLI harness parity).

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::child_process::{ChildSpawnSpec, ManagedChild};
use super::claude_cli::{
    CLAUDE_MAX_LINE_BYTES, ClaudeInboundFrame, build_initialize_control_request,
    classify_claude_inbound_frame, handle_inbound_control_request, parse_claude_cache_miss_cause,
};
use super::claude_cli_schema::validate_claude_structured_output;
use super::session_pool::{
    ClaimRequest, CliSessionPool, PooledSessionEntry, ResumeRefusalReason, SessionFingerprint,
    sha256_hex,
};

#[derive(Debug, Clone, PartialEq)]
pub struct CapturedToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeTurnOutcome {
    pub session_id: Option<String>,
    pub text: String,
    pub captured_tools: Vec<CapturedToolCall>,
    pub structured_output: Option<Value>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_miss_causes: Vec<String>,
    pub keep_alive_count: usize,
    pub control_responses_sent: Vec<Value>,
    pub reused_live_session: bool,
    pub resumed_session_id: Option<String>,
    pub error: Option<String>,
}

const INIT_REQUEST_ID: &str = "req_1_init0001";

pub struct ClaudeTurnRequest<'a> {
    pub owner_key: &'a str,
    pub fingerprint: SessionFingerprint,
    pub message_hashes: Vec<String>,
    pub returned_tool_call_ids: Vec<String>,
    pub user_prompt: &'a str,
    pub allowed_tool_names: BTreeSet<String>,
    pub structured_schema: Option<&'a Value>,
    pub expect_json_object: bool,
    pub now_ms: u64,
}

fn acquire_turn_child(
    pool: &mut CliSessionPool,
    spawn_spec: &ChildSpawnSpec,
    req: &ClaudeTurnRequest<'_>,
) -> Result<(ManagedChild, bool, Option<String>), String> {
    let claim = pool.claim(&ClaimRequest {
        owner_key: req.owner_key,
        fingerprint: &req.fingerprint,
        incoming_message_hashes: &req.message_hashes,
        returned_tool_call_ids: &req.returned_tool_call_ids,
        owner_aborted: false,
        now_ms: req.now_ms,
    });
    match claim {
        Ok(claimed) => {
            if let Some(live) = claimed.live {
                Ok((live, true, Some(claimed.session_id)))
            } else {
                let mut spec = spawn_spec.clone();
                spec.args.push(format!("--resume={}", claimed.session_id));
                let child = ManagedChild::spawn(&spec)
                    .map_err(|e| format!("failed to spawn claude-cli resume process: {e}"))?;
                Ok((child, false, Some(claimed.session_id)))
            }
        }
        Err(ResumeRefusalReason::SessionRetiredCorrupted) => {
            Err("refusing to resume corrupted claude-cli session".to_owned())
        }
        Err(_) => {
            let child = ManagedChild::spawn(spawn_spec)
                .map_err(|e| format!("failed to spawn claude-cli process: {e}"))?;
            Ok((child, false, None))
        }
    }
}

fn handshake_initialize(child: &mut ManagedChild) -> Result<(), String> {
    let init_req = build_initialize_control_request(INIT_REQUEST_ID);
    child
        .write_line(&init_req.to_string())
        .map_err(|e| format!("failed to send initialize control_request: {e}"))?;
    let line = child
        .read_line_bounded(CLAUDE_MAX_LINE_BYTES)
        .map_err(|e| format!("failed reading initialize response: {e}"))?
        .ok_or_else(|| "claude-cli exited before initialize response".to_owned())?;
    let parsed: Value =
        serde_json::from_str(&line).map_err(|e| format!("invalid JSON during initialize: {e}"))?;
    match classify_claude_inbound_frame(&parsed) {
        ClaudeInboundFrame::ControlResponseSuccess { request_id, .. }
            if request_id == INIT_REQUEST_ID =>
        {
            Ok(())
        }
        ClaudeInboundFrame::ControlResponseSuccess { request_id, .. } => Err(format!(
            "claude-cli initialize request_id mismatch: expected {INIT_REQUEST_ID}, got {request_id}"
        )),
        ClaudeInboundFrame::ControlResponseError { error, .. } => {
            Err(format!("claude-cli initialize failed: {error}"))
        }
        _ => Err("unexpected frame before initialize control_response".to_owned()),
    }
}

fn process_control_request(
    child: &mut ManagedChild,
    req: &ClaudeTurnRequest<'_>,
    request_id: &str,
    request: &serde_json::Map<String, Value>,
    seen_tool_ids: &mut BTreeSet<String>,
    outcome: &mut ClaudeTurnOutcome,
) -> Result<(), String> {
    if request.get("subtype").and_then(Value::as_str) == Some("can_use_tool")
        && let Some(tool_name) = request.get("tool_name").and_then(Value::as_str)
        && req.allowed_tool_names.contains(tool_name)
    {
        let id = request
            .get("tool_use_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() && seen_tool_ids.insert(id.clone()) {
            outcome.captured_tools.push(CapturedToolCall {
                id,
                name: tool_name.to_owned(),
                input: request.get("input").cloned().unwrap_or_else(|| json!({})),
            });
        }
    }
    let reply = handle_inbound_control_request(request_id, request, true, &req.allowed_tool_names);
    child
        .write_line(&reply.to_string())
        .map_err(|e| format!("failed to write control_response: {e}"))?;
    outcome.control_responses_sent.push(reply);
    Ok(())
}

fn process_message_frame(msg: &Value, outcome: &mut ClaudeTurnOutcome) -> bool {
    if let Some(cause) = parse_claude_cache_miss_cause(msg) {
        outcome.cache_miss_causes.push(cause);
    }
    match msg.get("type").and_then(Value::as_str) {
        Some("stream_event") => {
            if let Some(text) = msg.pointer("/event/delta/text").and_then(Value::as_str) {
                outcome.text.push_str(text);
            }
            false
        }
        Some("result") => {
            if let Some(sid) = msg.get("session_id").and_then(Value::as_str) {
                outcome.session_id = Some(sid.to_owned());
            }
            outcome.input_tokens = msg
                .pointer("/usage/input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            outcome.output_tokens = msg
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if msg.get("is_error").and_then(Value::as_bool) == Some(true) {
                outcome.error = Some(
                    msg.get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("claude-cli reported turn error")
                        .to_owned(),
                );
            }
            true
        }
        _ => false,
    }
}

fn drive_turn_stream(
    child: &mut ManagedChild,
    req: &ClaudeTurnRequest<'_>,
    outcome: &mut ClaudeTurnOutcome,
) -> Result<(), String> {
    let user_msg = json!({
        "type": "user",
        "message": { "role": "user", "content": req.user_prompt },
    });
    child
        .write_line(&user_msg.to_string())
        .map_err(|e| format!("failed to send user message frame: {e}"))?;

    let mut seen_tool_ids = BTreeSet::new();
    while let Some(line) = child
        .read_line_bounded(CLAUDE_MAX_LINE_BYTES)
        .map_err(|e| format!("claude-cli stream read error: {e}"))?
    {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value =
            serde_json::from_str(&line).map_err(|e| format!("malformed stream-json frame: {e}"))?;
        match classify_claude_inbound_frame(&parsed) {
            ClaudeInboundFrame::KeepAlive => outcome.keep_alive_count += 1,
            ClaudeInboundFrame::ControlRequest {
                request_id,
                request,
            } => {
                process_control_request(
                    child,
                    req,
                    &request_id,
                    &request,
                    &mut seen_tool_ids,
                    outcome,
                )?;
            }
            ClaudeInboundFrame::ControlCancelRequest { .. }
            | ClaudeInboundFrame::ControlResponseSuccess { .. }
            | ClaudeInboundFrame::ControlResponseError { .. } => {}
            ClaudeInboundFrame::Message(msg) => {
                if process_message_frame(&msg, outcome) {
                    return Ok(());
                }
            }
        }
    }
    Err("claude-cli terminated without terminal result frame".to_owned())
}

/// Drives a stream-json interactive turn against a real or fake Claude CLI executable.
pub fn run_claude_cli_turn(
    pool: &mut CliSessionPool,
    spawn_spec: &ChildSpawnSpec,
    req: &ClaudeTurnRequest<'_>,
) -> Result<ClaudeTurnOutcome, String> {
    let (mut child, reused_live, resumed_id) = acquire_turn_child(pool, spawn_spec, req)?;

    if !reused_live && let Err(err) = handshake_initialize(&mut child) {
        pool.mark_corrupted(req.owner_key, resumed_id.as_deref());
        return Err(err);
    }

    let mut outcome = ClaudeTurnOutcome {
        session_id: resumed_id.clone(),
        text: String::new(),
        captured_tools: Vec::new(),
        structured_output: None,
        input_tokens: 0,
        output_tokens: 0,
        cache_miss_causes: Vec::new(),
        keep_alive_count: 0,
        control_responses_sent: Vec::new(),
        reused_live_session: reused_live,
        resumed_session_id: resumed_id,
        error: None,
    };

    if let Err(err) = drive_turn_stream(&mut child, req, &mut outcome) {
        pool.mark_corrupted(req.owner_key, outcome.session_id.as_deref());
        return Err(err);
    }

    if outcome.error.is_none() && (req.structured_schema.is_some() || req.expect_json_object) {
        match validate_claude_structured_output(req.structured_schema, &outcome.text) {
            Ok(valid) => outcome.structured_output = Some(valid),
            Err(err) => outcome.error = Some(err.message),
        }
    }

    if outcome.error.is_none()
        && let Some(sid) = outcome.session_id.clone()
    {
        let keep_live = child.is_alive().then_some(child);
        let mut expected_hashes = req.message_hashes.clone();
        expected_hashes.push(sha256_hex(&format!("assistant:{}", outcome.text)));
        pool.keep(
            PooledSessionEntry {
                owner_key: req.owner_key.to_owned(),
                session_id: sid,
                fingerprint: req.fingerprint.clone(),
                expected_prefix_hashes: expected_hashes,
                pending_tool_call_ids: outcome
                    .captured_tools
                    .iter()
                    .map(|t| t.id.clone())
                    .collect(),
                created_at_ms: req.now_ms,
                last_used_at_ms: req.now_ms,
                live: keep_live,
                corrupted: false,
            },
            req.now_ms,
        );
    }

    Ok(outcome)
}
