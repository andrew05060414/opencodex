//! P15-24: `claude-cli` stream-json control codec, multi-`CLAUDE_CONFIG_DIR` isolation,
//! usage admission, and tool-call owner tracking.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

pub use super::claude_cli_schema::{
    CLAUDE_OUTPUT_MAX_BYTES, CLAUDE_OUTPUT_MAX_DEPTH, CLAUDE_SCHEMA_MAX_BYTES,
    CLAUDE_SCHEMA_MAX_DEPTH, CLAUDE_SCHEMA_MAX_NODES, CLAUDE_VALIDATOR_MAX_STEPS,
    StructuredOutputError, validate_claude_core_schema, validate_claude_structured_output,
};
pub use super::claude_cli_turn::{
    CapturedToolCall, ClaudeTurnOutcome, ClaudeTurnRequest, run_claude_cli_turn,
};
use super::env_scrub::{EnvScrubConfig, build_scrubbed_env, resolve_isolated_profile_dir};
use super::session_pool::sha256_hex;

pub const CLAUDE_CLI_PROVIDER_ID: &str = "claude-cli";
pub const DEFAULT_CLAUDE_PROFILE: &str = "default";
pub const MIN_AUTO_COMPACT_WINDOW: u64 = 100_000;
pub const MAX_AUTO_COMPACT_WINDOW: u64 = 1_000_000;
pub const CLAUDE_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
pub const TOOL_CALL_OWNER_TTL_MS: u64 = 24 * 60 * 60 * 1000;
pub const MAX_TOOL_CALL_OWNERS: usize = 1_024;

pub const CLAUDE_CLI_QUIET_ENV: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "1"),
    ("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1"),
    ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1"),
    ("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("DISABLE_INSTALLATION_CHECKS", "1"),
    ("DISABLE_TELEMETRY", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
    ("DISABLE_FEEDBACK_COMMAND", "1"),
    ("CLAUDE_CODE_ENTRYPOINT", "opencodex"),
];

const ALLOWED_CACHE_MISS_CAUSES: &[&str] = &[
    "messages_changed",
    "tools_changed",
    "system_prompt_changed",
    "model_changed",
    "cache_expired",
    "cold_start",
    "prompt_changed",
    "cache_evicted",
];

pub fn valid_claude_profile_slug(name: &str) -> bool {
    if name == DEFAULT_CLAUDE_PROFILE || name.is_empty() || name.len() > 32 {
        return false;
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

pub fn parse_valid_auto_compact_window(raw: Option<&str>) -> Option<u64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.starts_with('0') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let (digits, mult) = match bytes.last().copied() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 1_000u64),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 1_000_000u64),
        _ => (trimmed, 1u64),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.starts_with('0') {
        return None;
    }
    let base: u64 = digits.parse().ok()?;
    let value = base.checked_mul(mult)?;
    (MIN_AUTO_COMPACT_WINDOW..=MAX_AUTO_COMPACT_WINDOW)
        .contains(&value)
        .then_some(value)
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClaudeInboundFrame {
    ControlResponseSuccess {
        request_id: String,
        response: Value,
    },
    ControlResponseError {
        request_id: String,
        error: String,
    },
    ControlRequest {
        request_id: String,
        request: Map<String, Value>,
    },
    ControlCancelRequest {
        request_id: String,
    },
    KeepAlive,
    Message(Value),
}

pub fn classify_claude_inbound_frame(frame: &Value) -> ClaudeInboundFrame {
    let Some(obj) = frame.as_object() else {
        return ClaudeInboundFrame::Message(frame.clone());
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("control_response") => {
            let response = obj.get("response").and_then(Value::as_object);
            let request_id = response
                .and_then(|r| r.get("request_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if response
                .and_then(|r| r.get("subtype"))
                .and_then(Value::as_str)
                == Some("success")
            {
                let payload = response
                    .and_then(|r| r.get("response"))
                    .cloned()
                    .unwrap_or(Value::Null);
                ClaudeInboundFrame::ControlResponseSuccess {
                    request_id,
                    response: payload,
                }
            } else {
                let error = response
                    .and_then(|r| r.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("control request failed")
                    .to_owned();
                ClaudeInboundFrame::ControlResponseError { request_id, error }
            }
        }
        Some("control_request") => ClaudeInboundFrame::ControlRequest {
            request_id: obj
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            request: obj
                .get("request")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        },
        Some("control_cancel_request") => ClaudeInboundFrame::ControlCancelRequest {
            request_id: obj
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        },
        Some("keep_alive") => ClaudeInboundFrame::KeepAlive,
        _ => ClaudeInboundFrame::Message(frame.clone()),
    }
}

pub fn build_control_request(request_id: &str, request: Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    })
}

pub fn build_initialize_control_request(request_id: &str) -> Value {
    build_control_request(request_id, json!({ "subtype": "initialize" }))
}

pub fn build_interrupt_control_request(request_id: &str, cancel_queued: Option<bool>) -> Value {
    let body = match cancel_queued {
        Some(flag) => json!({ "subtype": "interrupt", "cancel_queued": flag }),
        None => json!({ "subtype": "interrupt" }),
    };
    build_control_request(request_id, body)
}

pub fn build_control_cancel(request_id: &str) -> Value {
    json!({
        "type": "control_cancel_request",
        "request_id": request_id,
    })
}

pub fn build_control_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response,
        }
    })
}

pub fn build_control_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": error,
        }
    })
}

/// Fail-closed handler for CLI-to-host `control_request` frames.
pub fn handle_inbound_control_request(
    request_id: &str,
    request: &Map<String, Value>,
    active_turn: bool,
    allowed_tool_names: &BTreeSet<String>,
) -> Value {
    let subtype = request.get("subtype").and_then(Value::as_str).unwrap_or("");
    match subtype {
        "can_use_tool" => {
            let tool_name = request
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tool_use_id = request
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let input = request
                .get("input")
                .and_then(Value::as_object)
                .cloned()
                .map(Value::Object)
                .unwrap_or_else(|| json!({}));
            if !active_turn {
                return build_control_success(
                    request_id,
                    json!({
                        "behavior": "deny",
                        "message": "OpenCodex Claude adapter has no active turn for this tool request.",
                        "toolUseID": tool_use_id,
                    }),
                );
            }
            if !tool_name.is_empty()
                && !tool_use_id.trim().is_empty()
                && allowed_tool_names.contains(tool_name)
            {
                build_control_success(
                    request_id,
                    json!({
                        "behavior": "allow",
                        "updatedInput": input,
                        "toolUseID": tool_use_id,
                    }),
                )
            } else {
                build_control_success(
                    request_id,
                    json!({
                        "behavior": "deny",
                        "message": "Built-in and undeclared tools are disabled in OpenCodex proxy sessions.",
                        "toolUseID": tool_use_id,
                    }),
                )
            }
        }
        "hook_callback" => {
            let id = request
                .get("callback_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            build_control_error(request_id, &format!("No hook callback found for ID: {id}"))
        }
        "mcp_message" => {
            let server = request
                .get("server_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            build_control_error(request_id, &format!("SDK MCP server not found: {server}"))
        }
        "ui_push" => build_control_success(request_id, json!({})),
        "ui_request" | "elicitation" => {
            build_control_success(request_id, json!({ "action": "cancel" }))
        }
        other => build_control_error(
            request_id,
            &format!("Unsupported control request subtype: {other}"),
        ),
    }
}

pub fn parse_claude_cache_miss_cause(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    if obj.get("model").and_then(Value::as_str) == Some("<synthetic>") {
        return None;
    }
    let diag = obj.get("diagnostics").and_then(Value::as_object)?;
    let raw = diag
        .get("cache_miss_cause")
        .or_else(|| diag.get("cacheMissCause"))
        .or_else(|| diag.get("cache_miss_reason"))
        .or_else(|| diag.get("cacheMissReason"))?;
    let cause = match raw {
        Value::String(s) => s.as_str(),
        Value::Object(map) => map
            .get("type")
            .or_else(|| map.get("reason"))
            .and_then(Value::as_str)?,
        _ => return None,
    };
    let normalized = cause.trim().to_ascii_lowercase();
    ALLOWED_CACHE_MISS_CAUSES
        .contains(&normalized.as_str())
        .then_some(normalized)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeProfileIsolation {
    pub profile_name: String,
    pub is_default: bool,
    pub config_dir: Option<PathBuf>,
    pub authority: String,
}

/// Validates and resolves an isolated `CLAUDE_CONFIG_DIR` for a named profile.
/// Named profiles NEVER fall back to default `~/.claude` or the host's default keychain.
pub fn resolve_claude_profile_isolation(
    profiles_root: &Path,
    default_claude_home: &Path,
    profile_name: &str,
) -> Result<ClaudeProfileIsolation, String> {
    if profile_name == DEFAULT_CLAUDE_PROFILE {
        return Ok(ClaudeProfileIsolation {
            profile_name: DEFAULT_CLAUDE_PROFILE.to_owned(),
            is_default: true,
            config_dir: None,
            authority: "default".to_owned(),
        });
    }
    if !valid_claude_profile_slug(profile_name) {
        return Err(format!("invalid Claude CLI profile slug: {profile_name}"));
    }
    let canon_dir =
        resolve_isolated_profile_dir(profiles_root, profile_name, &[default_claude_home])
            .map_err(|e| format!("Claude CLI profile isolation failed: {e}"))?;
    Ok(ClaudeProfileIsolation {
        profile_name: profile_name.to_owned(),
        is_default: false,
        authority: format!("profile:{profile_name}:{}", canon_dir.display()),
        config_dir: Some(canon_dir),
    })
}

pub fn build_claude_cli_env(
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    profile: &ClaudeProfileIsolation,
    is_resume: bool,
) -> BTreeMap<String, String> {
    let mut cfg = EnvScrubConfig::standard(workspace_tmp);
    for (k, v) in CLAUDE_CLI_QUIET_ENV {
        cfg = cfg.pin(*k, *v);
    }
    if let Some(user) = host_env.get("USER").filter(|u| !u.trim().is_empty()) {
        cfg = cfg.pin("USER", user.trim());
    }
    if let Some(dir) = &profile.config_dir {
        cfg = cfg.pin("CLAUDE_CONFIG_DIR", dir.to_string_lossy().into_owned());
    }
    if let Some(window) = parse_valid_auto_compact_window(
        host_env
            .get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .map(String::as_str),
    ) {
        cfg = cfg.pin("CLAUDE_CODE_AUTO_COMPACT_WINDOW", window.to_string());
    }
    if is_resume {
        let nonblocking = match host_env
            .get("MCP_CONNECTION_NONBLOCKING")
            .map(String::as_str)
        {
            Some("0") => "0",
            Some("1") => "1",
            _ => "0",
        };
        cfg = cfg.pin("MCP_CONNECTION_NONBLOCKING", nonblocking);
    }
    build_scrubbed_env(host_env, &cfg)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeAdmissionScope {
    Account,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeAdmissionVerdict {
    pub allowed: bool,
    pub scope: Option<ClaudeAdmissionScope>,
    pub reset_at_ms: Option<u64>,
    pub reason: Option<String>,
}

#[derive(Debug, Default)]
pub struct ClaudeUsageAdmission {
    account_exhausted_until: BTreeMap<String, u64>,
    model_exhausted_until: BTreeMap<(String, String), u64>,
    paid_usage_allowed: BTreeMap<String, bool>,
}

impl ClaudeUsageAdmission {
    pub fn set_paid_usage_allowed(&mut self, account_key: &str, allowed: bool) {
        self.paid_usage_allowed
            .insert(account_key.to_owned(), allowed);
    }

    pub fn record_account_exhausted(&mut self, account_key: &str, reset_at_ms: u64) {
        self.account_exhausted_until
            .insert(account_key.to_owned(), reset_at_ms);
    }

    pub fn record_model_exhausted(
        &mut self,
        account_key: &str,
        model_family: &str,
        reset_at_ms: u64,
    ) {
        self.model_exhausted_until.insert(
            (account_key.to_owned(), model_family.to_ascii_lowercase()),
            reset_at_ms,
        );
    }

    pub fn check(
        &self,
        account_key: &str,
        model_family: &str,
        requires_paid_spend: bool,
        now_ms: u64,
    ) -> ClaudeAdmissionVerdict {
        if requires_paid_spend
            && !self
                .paid_usage_allowed
                .get(account_key)
                .copied()
                .unwrap_or(false)
        {
            return ClaudeAdmissionVerdict {
                allowed: false,
                scope: Some(ClaudeAdmissionScope::Account),
                reset_at_ms: None,
                reason: Some(
                    "Claude CLI paid usage spend is not authorized for this profile".to_owned(),
                ),
            };
        }
        if let Some(&until) = self.account_exhausted_until.get(account_key)
            && until > now_ms
        {
            return ClaudeAdmissionVerdict {
                allowed: false,
                scope: Some(ClaudeAdmissionScope::Account),
                reset_at_ms: Some(until),
                reason: Some("Claude CLI account usage window exhausted".to_owned()),
            };
        }
        if let Some(&until) = self
            .model_exhausted_until
            .get(&(account_key.to_owned(), model_family.to_ascii_lowercase()))
            && until > now_ms
        {
            return ClaudeAdmissionVerdict {
                allowed: false,
                scope: Some(ClaudeAdmissionScope::Model),
                reset_at_ms: Some(until),
                reason: Some(format!("Claude CLI model family {model_family} exhausted")),
            };
        }
        ClaudeAdmissionVerdict {
            allowed: true,
            scope: None,
            reset_at_ms: None,
            reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeToolCallOwner {
    pub profile_name: String,
    pub authority_hash: String,
    pub expires_at_ms: u64,
}

#[derive(Debug, Default)]
pub struct ClaudeToolCallOwnerStore {
    order: VecDeque<String>,
    records: BTreeMap<String, ClaudeToolCallOwner>,
}

impl ClaudeToolCallOwnerStore {
    pub fn remember(&mut self, tool_call_id: &str, profile: &ClaudeProfileIsolation, now_ms: u64) {
        let trimmed = tool_call_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = sha256_hex(trimmed)[..32].to_owned();
        self.records.retain(|_, v| v.expires_at_ms > now_ms);
        self.order.retain(|k| self.records.contains_key(k));
        while self.records.len() >= MAX_TOOL_CALL_OWNERS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.records.remove(&oldest);
        }
        self.order.retain(|k| k != &key);
        self.records.insert(
            key.clone(),
            ClaudeToolCallOwner {
                profile_name: profile.profile_name.clone(),
                authority_hash: sha256_hex(&profile.authority)[..32].to_owned(),
                expires_at_ms: now_ms.saturating_add(TOOL_CALL_OWNER_TTL_MS),
            },
        );
        self.order.push_back(key);
    }

    pub fn lookup(&self, tool_call_id: &str, now_ms: u64) -> Option<&ClaudeToolCallOwner> {
        let key = &sha256_hex(tool_call_id.trim())[..32];
        self.records.get(key).filter(|r| r.expires_at_ms > now_ms)
    }

    pub fn matches_profile(
        &self,
        tool_call_id: &str,
        profile: &ClaudeProfileIsolation,
        now_ms: u64,
    ) -> bool {
        let Some(owner) = self.lookup(tool_call_id, now_ms) else {
            return false;
        };
        owner.profile_name == profile.profile_name
            && (profile.is_default || owner.authority_hash == sha256_hex(&profile.authority)[..32])
    }
}
