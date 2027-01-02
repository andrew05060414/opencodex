//! P14-56: Data-plane diagnostics snapshot backing the 4 Phase-14 management routes:
//! - `GET /api/claude/inbound-debug`
//! - `GET /api/debug/injection-logs`
//! - `GET /api/debug/usage-logs`
//! - `GET /api/metrics`
//!
//! Privacy invariant: ZERO prompt text, ZERO raw credentials, ZERO thread/message IDs.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde_json::{Value, json};

pub use crate::endpoints::metrics::KiroQuotaMetricRow;
use crate::endpoints::metrics::MetricsState;
use crate::endpoints::stream_util::{ephemeral_tag, fill_csprng_salt, truncate_utf8_bytes};
use crate::endpoints::types::{EndpointRequest, EndpointResponse, UsageRecord};
use crate::secret::redact_text;

const CLAUDE_RING_LIMIT: usize = 20;
const CLAUDE_MAX_VALUE_BYTES: usize = 8 * 1024;
const CLAUDE_MAX_METADATA_KEYS: usize = 64;
const CLAUDE_MAX_ROW_BYTES: usize = 32 * 1024;
const INJECTION_MAX_LINES: usize = 2_000;
const INJECTION_MAX_LINE_BYTES: usize = 16 * 1024;
const USAGE_DEBUG_MAX_LINES: usize = 200;
const USAGE_DEBUG_KEEP_LINES: usize = 100;
const USAGE_DEBUG_SAMPLE_BYTES: usize = 2_048;
const DEFAULT_LOG_LIMIT: usize = 500;
const MAX_LOG_LIMIT: usize = 2_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeInboundDebugEntry {
    pub id: u64,
    pub at: i64,
    pub endpoint: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_keys: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_keys_dropped: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_truncated: Option<bool>,
    pub has_metadata_user_id: bool,
    pub has_system: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_previous_message_id: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_beta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_tag: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugLogEntry {
    pub seq: u64,
    pub at: i64,
    pub line: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDebugRecord {
    pub ts: i64,
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub upstream_content_type: Option<String>,
    pub upstream_status: u16,
    pub body_kind: String,
    pub body_sample: String,
    pub extracted_usage: Option<Value>,
}

/// Process-scoped data-plane diagnostics store for the 4 Phase-14 management routes.
pub struct DataPlaneDiagnostics {
    salt: [u8; 16],
    claude_debug_enabled: AtomicBool,
    metrics_enabled: AtomicBool,
    claude_ring: Mutex<(u64, VecDeque<ClaudeInboundDebugEntry>)>,
    injection_logs: Mutex<(u64, VecDeque<DebugLogEntry>)>,
    usage_logs: Mutex<(u64, VecDeque<DebugLogEntry>)>,
    metrics: Mutex<MetricsState>,
}

impl DataPlaneDiagnostics {
    pub fn new(metrics_enabled: bool, process_start_seconds: f64) -> Self {
        Self {
            salt: fill_csprng_salt(),
            claude_debug_enabled: AtomicBool::new(false),
            metrics_enabled: AtomicBool::new(metrics_enabled),
            claude_ring: Mutex::new((0, VecDeque::new())),
            injection_logs: Mutex::new((0, VecDeque::new())),
            usage_logs: Mutex::new((0, VecDeque::new())),
            metrics: Mutex::new(MetricsState::new(process_start_seconds)),
        }
    }

    pub fn set_claude_debug_enabled(&self, enabled: bool) {
        self.claude_debug_enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.claude_ring
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .1
                .clear();
        }
    }

    pub fn set_metrics_enabled(&self, enabled: bool) {
        self.metrics_enabled.store(enabled, Ordering::Release);
    }

    pub fn set_kiro_quota_rows(&self, rows: Vec<KiroQuotaMetricRow>) {
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .kiro_rows = rows;
    }

    /// Capture allowlisted scalar fields from an inbound Claude request.
    /// Prompt messages, raw system text, raw user_id, and thread/message IDs are NEVER stored.
    pub fn capture_claude_inbound(
        &self,
        endpoint: &str,
        body: &Value,
        resolved_model: Option<&str>,
        anthropic_beta: Option<&str>,
        now_ms: i64,
    ) {
        if !self.claude_debug_enabled.load(Ordering::Acquire) {
            return;
        }
        let Some(obj) = body.as_object() else {
            return;
        };
        let model = truncate_utf8_bytes(
            &redact_text(
                obj.get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
            ),
            CLAUDE_MAX_VALUE_BYTES,
        );
        let thinking = obj.get("thinking").and_then(Value::as_object);
        let output_cfg = obj.get("output_config").and_then(Value::as_object);
        let metadata = obj.get("metadata").and_then(Value::as_object);
        let user_id = metadata
            .and_then(|m| m.get("user_id"))
            .and_then(Value::as_str);
        let system_text = extract_system_text(obj.get("system"));
        let thread = obj.get("thread").and_then(Value::as_object);
        let thread_type = thread
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            .filter(|t| *t == "create" || *t == "continue")
            .map(str::to_owned);
        let has_prev = thread.map(|t| {
            t.get("previous_message_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        });
        let (meta_keys, dropped) = match metadata {
            Some(m) => {
                let total = m.len();
                let kept = m
                    .keys()
                    .take(CLAUDE_MAX_METADATA_KEYS)
                    .map(|k| truncate_utf8_bytes(&redact_text(k), CLAUDE_MAX_VALUE_BYTES))
                    .collect();
                (
                    Some(kept),
                    (total > CLAUDE_MAX_METADATA_KEYS).then(|| total - CLAUDE_MAX_METADATA_KEYS),
                )
            }
            None => (None, None),
        };
        let mut guard = self.claude_ring.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.saturating_add(1);
        let mut entry = ClaudeInboundDebugEntry {
            id: guard.0,
            at: now_ms,
            endpoint: endpoint.to_owned(),
            model,
            resolved_model: resolved_model
                .map(|m| truncate_utf8_bytes(&redact_text(m), CLAUDE_MAX_VALUE_BYTES)),
            stream: obj.get("stream").and_then(Value::as_bool),
            max_tokens: obj.get("max_tokens").and_then(Value::as_u64),
            thinking_type: thinking
                .and_then(|t| t.get("type"))
                .and_then(Value::as_str)
                .map(|s| truncate_utf8_bytes(&redact_text(s), CLAUDE_MAX_VALUE_BYTES)),
            thinking_budget_tokens: thinking
                .and_then(|t| t.get("budget_tokens"))
                .and_then(Value::as_u64),
            output_config_effort: output_cfg
                .and_then(|c| c.get("effort"))
                .and_then(Value::as_str)
                .map(|s| truncate_utf8_bytes(&redact_text(s), CLAUDE_MAX_VALUE_BYTES)),
            metadata_keys: meta_keys,
            metadata_keys_dropped: dropped,
            row_truncated: None,
            has_metadata_user_id: user_id.is_some(),
            has_system: system_text.is_some(),
            thread_type,
            has_previous_message_id: has_prev,
            anthropic_beta: anthropic_beta
                .map(|s| truncate_utf8_bytes(&redact_text(s), CLAUDE_MAX_VALUE_BYTES)),
            user_id_tag: user_id.map(|u| ephemeral_tag(&self.salt, u)),
            system_tag: system_text.as_deref().map(|s| ephemeral_tag(&self.salt, s)),
        };
        bound_claude_entry(&mut entry);
        guard.1.push_back(entry);
        while guard.1.len() > CLAUDE_RING_LIMIT {
            guard.1.pop_front();
        }
    }

    pub fn record_injection_log(&self, line: &str, now_ms: i64) {
        let safe = truncate_utf8_bytes(&redact_text(line), INJECTION_MAX_LINE_BYTES);
        let mut guard = self
            .injection_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.saturating_add(1);
        let seq = guard.0;
        guard.1.push_back(DebugLogEntry {
            seq,
            at: now_ms,
            line: safe,
        });
        while guard.1.len() > INJECTION_MAX_LINES {
            guard.1.pop_front();
        }
    }

    pub fn record_usage_debug(&self, mut record: UsageDebugRecord) {
        let redacted = redact_text(&record.body_sample);
        record.body_sample = if redacted.len() <= USAGE_DEBUG_SAMPLE_BYTES {
            redacted
        } else {
            let cut = truncate_utf8_bytes(&redacted, USAGE_DEBUG_SAMPLE_BYTES);
            let rem = redacted.len().saturating_sub(cut.len());
            format!("{cut}... [+{rem} more]")
        };
        record.provider = redact_text(&record.provider);
        record.model = redact_text(&record.model);
        let line = serde_json::to_string(&record).unwrap_or_else(|_| "{}".to_owned());
        let mut guard = self.usage_logs.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.saturating_add(1);
        let seq = guard.0;
        guard.1.push_back(DebugLogEntry {
            seq,
            at: record.ts,
            line,
        });
        if guard.1.len() > USAGE_DEBUG_MAX_LINES {
            let drop_n = guard.1.len().saturating_sub(USAGE_DEBUG_KEEP_LINES);
            guard.1.drain(..drop_n);
        }
    }

    pub fn record_usage_metric(&self, entry: &UsageRecord) {
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(entry);
    }

    pub fn handle_route(&self, req: &EndpointRequest) -> Option<EndpointResponse> {
        if !req.method.eq_ignore_ascii_case("GET") {
            return None;
        }
        match req.path.as_str() {
            "/api/claude/inbound-debug" => Some(self.snapshot_claude_inbound()),
            "/api/debug/injection-logs" => {
                Some(self.snapshot_debug_logs(&self.injection_logs, req))
            }
            "/api/debug/usage-logs" => Some(self.snapshot_debug_logs(&self.usage_logs, req)),
            "/api/metrics" => Some(self.snapshot_metrics()),
            _ => None,
        }
    }

    fn snapshot_claude_inbound(&self) -> EndpointResponse {
        let enabled = self.claude_debug_enabled.load(Ordering::Acquire);
        let guard = self.claude_ring.lock().unwrap_or_else(|e| e.into_inner());
        let entries: Vec<&ClaudeInboundDebugEntry> = guard.1.iter().rev().collect();
        EndpointResponse::json(200, &json!({ "enabled": enabled, "entries": entries }))
            .with_header("cache-control", "no-store")
    }

    fn snapshot_debug_logs(
        &self,
        ring: &Mutex<(u64, VecDeque<DebugLogEntry>)>,
        req: &EndpointRequest,
    ) -> EndpointResponse {
        let after = req
            .query_param("after")
            .or_else(|| req.query_param("since"))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let limit = req
            .query_param("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .map(|n| n.clamp(1, MAX_LOG_LIMIT))
            .unwrap_or(DEFAULT_LOG_LIMIT);
        let guard = ring.lock().unwrap_or_else(|e| e.into_inner());
        let filtered: Vec<&DebugLogEntry> = guard
            .1
            .iter()
            .filter(|e| after == 0 || e.seq > after)
            .collect();
        let start = filtered.len().saturating_sub(limit);
        EndpointResponse::json(200, &json!(filtered[start..]))
            .with_header("cache-control", "no-store")
    }

    pub fn snapshot_metrics(&self) -> EndpointResponse {
        if !self.metrics_enabled.load(Ordering::Acquire) {
            return EndpointResponse::json(
                404,
                &json!({ "error": { "code": "not_found", "message": "metrics export is disabled" } }),
            )
            .with_header("cache-control", "no-store");
        }
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .render()
    }
}

fn extract_system_text(system: Option<&Value>) -> Option<String> {
    match system? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(arr) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|b| {
                    let o = b.as_object()?;
                    (o.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| o.get("text").and_then(Value::as_str))?
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        _ => None,
    }
}

fn bound_claude_entry(entry: &mut ClaudeInboundDebugEntry) {
    while serde_json::to_string(entry).map_or(0, |s| s.len()) > CLAUDE_MAX_ROW_BYTES {
        if let Some(keys) = entry.metadata_keys.as_mut()
            && !keys.is_empty()
        {
            keys.pop();
            entry.metadata_keys_dropped = Some(entry.metadata_keys_dropped.unwrap_or(0) + 1);
            entry.row_truncated = Some(true);
            continue;
        }
        if entry.anthropic_beta.take().is_some()
            || entry.resolved_model.take().is_some()
            || entry.output_config_effort.take().is_some()
            || entry.thinking_type.take().is_some()
        {
            entry.row_truncated = Some(true);
            continue;
        }
        break;
    }
}
