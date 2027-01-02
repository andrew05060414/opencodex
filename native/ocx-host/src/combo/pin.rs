//! Combo tool-loop pinning & process-local session recall matching
//! `src/server/responses/combo-tool-loop-pin.ts` and `combo-session-recall.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use hyper::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Clock, ComboTargetSpec, target_key};

pub const COMBO_TOOL_LOOP_PIN_REASON: &str = "combo-tool-loop-pin";
pub const RECALL_CAPACITY: usize = 256;
pub const RECALL_TTL_MS: u64 = 30 * 60 * 1_000;
pub const RECALL_MODEL_BYTES_MAX: usize = 1024;
pub const RECALL_TOTAL_BYTES_MAX: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteIdentityInput {
    pub provider_name: String,
    pub model_id: String,
    pub adapter: String,
    pub auth_mode: Option<String>,
    pub base_url: Option<String>,
    pub responses_path: Option<String>,
    pub chat_completions_path: Option<String>,
    pub model_adapter: Option<String>,
    pub google_mode: Option<String>,
    pub project: Option<String>,
    pub location: Option<String>,
    pub codex_account_id: Option<String>,
    pub codex_account_mode: Option<String>,
}

/// Stable SHA-256 hex identity of a serving route without retaining raw URLs.
pub fn combo_tool_loop_route_identity(input: &RouteIdentityInput) -> String {
    let payload = json!([
        input.provider_name,
        input.model_id,
        input.adapter,
        input.auth_mode,
        input.base_url,
        input.responses_path,
        input.chat_completions_path,
        input.model_adapter,
        input.google_mode,
        input.project,
        input.location,
        input.codex_account_id,
        input.codex_account_mode,
    ]);
    let digest = Sha256::digest(payload.to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn session_lane_from_headers(headers: &HeaderMap) -> Option<String> {
    for name in [
        "x-codex-parent-thread-id",
        "thread-id",
        "x-session-id",
        "session-id",
    ] {
        if let Some(val) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.len() <= 512 {
                let digest = Sha256::digest(format!("{name}:{trimmed}").as_bytes());
                return Some(digest.iter().map(|b| format!("{b:02x}")).collect());
            }
        }
    }
    None
}

pub fn combo_tool_loop_lane(
    headers: &HeaderMap,
    quota_only: bool,
    claude_bridge_pool_session: Option<&str>,
) -> Option<String> {
    if quota_only
        && let Some(session) = claude_bridge_pool_session
        && !session.trim().is_empty()
    {
        return Some(format!("claude-bridge:{}", session.trim()));
    }
    session_lane_from_headers(headers)
}

fn is_tool_output_item(item: &Value) -> bool {
    item.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.ends_with("_output"))
}

fn last_non_developer_item(items: &[Value]) -> Option<&Value> {
    items.iter().rev().find(|item| {
        item.as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            != Some("developer")
    })
}

/// True when the request resumes an assistant turn by returning tool results.
pub fn is_tool_loop_continuation(body: &Value) -> bool {
    let Some(obj) = body.as_object() else {
        return false;
    };
    if let Some(input) = obj.get("input").and_then(Value::as_array) {
        return last_non_developer_item(input).is_some_and(is_tool_output_item);
    }
    if let Some(messages) = obj.get("messages").and_then(Value::as_array) {
        return last_non_developer_item(messages).is_some_and(|item| {
            item.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        });
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecalledComboTarget {
    pub combo_id: String,
    pub provider: String,
    pub model: String,
    pub route_identity: Option<String>,
    pub serving_model: Option<String>,
    pub turn_effort: Option<Option<String>>,
}

#[derive(Debug, Clone)]
struct RecallEntry {
    target: RecalledComboTarget,
    response_model: String,
    at_ms: u64,
    bytes: usize,
    orphaned: bool,
}

#[derive(Default)]
struct RecallInner {
    entries: HashMap<String, RecallEntry>,
    recency: VecDeque<String>,
    total_bytes: usize,
    config_generation: u64,
}

impl RecallInner {
    fn remove_entry(&mut self, lane: &str) -> bool {
        if let Some(removed) = self.entries.remove(lane) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            self.recency.retain(|k| k != lane);
            return true;
        }
        false
    }
}

pub struct ToolLoopRecallStore {
    clock: Arc<dyn Clock>,
    inner: Mutex<RecallInner>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinnedPickResult {
    Pinned {
        target_key: String,
        provider: String,
        model: String,
        turn_effort: Option<Option<String>>,
    },
    QuotaExhausted,
    NotPinned,
}

impl ToolLoopRecallStore {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            inner: Mutex::new(RecallInner::default()),
        }
    }

    pub fn current_generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config_generation
    }

    pub fn advance_generation(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.config_generation = inner.config_generation.saturating_add(1);
        inner.config_generation
    }

    pub fn remember(
        &self,
        lane: &str,
        target: RecalledComboTarget,
        response_model: &str,
        writer_generation: u64,
    ) -> bool {
        if lane.is_empty() || target.combo_id.is_empty() || response_model.trim().is_empty() {
            return false;
        }
        let bytes = response_model.len();
        if bytes > RECALL_MODEL_BYTES_MAX {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if target.route_identity.is_none() && writer_generation < inner.config_generation {
            return false;
        }
        inner.remove_entry(lane);
        let at_ms = self.clock.now_epoch_ms();
        inner.entries.insert(
            lane.to_owned(),
            RecallEntry {
                target,
                response_model: response_model.to_owned(),
                at_ms,
                bytes,
                orphaned: false,
            },
        );
        inner.recency.push_back(lane.to_owned());
        inner.total_bytes = inner.total_bytes.saturating_add(bytes);

        while inner.entries.len() > RECALL_CAPACITY || inner.total_bytes > RECALL_TOTAL_BYTES_MAX {
            let Some(oldest) = inner.recency.front().cloned() else {
                break;
            };
            if oldest == lane {
                break;
            }
            inner.remove_entry(&oldest);
        }
        true
    }

    pub fn recall_combo_for_model(&self, lane: &str, model: &str) -> Option<String> {
        if lane.is_empty() || model.is_empty() || model.contains('/') {
            return None;
        }
        let now = self.clock.now_epoch_ms();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.entries.get(lane)?;
        if entry.orphaned || now.saturating_sub(entry.at_ms) >= RECALL_TTL_MS {
            return None;
        }
        (entry.response_model == model).then(|| entry.target.combo_id.clone())
    }

    pub fn recall_target(&self, lane: &str, combo_id: &str) -> Option<RecalledComboTarget> {
        let now = self.clock.now_epoch_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.entries.get(lane)?;
        if entry.target.combo_id != combo_id {
            return None;
        }
        if entry.orphaned || now.saturating_sub(entry.at_ms) >= RECALL_TTL_MS {
            let should_delete = (entry.target.route_identity.is_none()
                && entry.target.serving_model.is_none())
                || now.saturating_sub(entry.at_ms) >= RECALL_TTL_MS;
            if should_delete {
                inner.remove_entry(lane);
            }
            return None;
        }
        Some(entry.target.clone())
    }

    pub fn sweep_expired(&self) -> usize {
        let now = self.clock.now_epoch_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| now.saturating_sub(e.at_ms) >= RECALL_TTL_MS)
            .map(|(k, _)| k.clone())
            .collect();
        let count = expired.len();
        for lane in expired {
            inner.remove_entry(&lane);
        }
        count
    }

    /// Resolve a pinned target for a tool-loop continuation without mutating rotation state.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_tool_loop_pin<F, Q, R>(
        &self,
        combo_id: &str,
        lane: Option<&str>,
        body: &Value,
        targets: &[ComboTargetSpec],
        quota_only: bool,
        eligible: F,
        quota_exhausted: Q,
        route_identity_matches: R,
    ) -> PinnedPickResult
    where
        F: Fn(&ComboTargetSpec) -> bool,
        Q: Fn(&ComboTargetSpec) -> bool,
        R: Fn(&ComboTargetSpec, Option<&str>) -> bool,
    {
        if !is_tool_loop_continuation(body) {
            return PinnedPickResult::NotPinned;
        }
        let Some(lane) = lane else {
            return PinnedPickResult::NotPinned;
        };
        let Some(previous) = self.recall_target(lane, combo_id) else {
            return PinnedPickResult::NotPinned;
        };
        let prev_key = target_key(&previous.provider, &previous.model);
        let Some(pinned) = targets
            .iter()
            .find(|t| t.target_key() == prev_key && !t.disabled)
        else {
            return PinnedPickResult::NotPinned;
        };
        if quota_only
            && (previous.route_identity.is_none()
                || !route_identity_matches(pinned, previous.route_identity.as_deref()))
        {
            return PinnedPickResult::NotPinned;
        }
        if quota_only && quota_exhausted(pinned) {
            return PinnedPickResult::QuotaExhausted;
        }
        if !eligible(pinned) {
            return PinnedPickResult::NotPinned;
        }
        PinnedPickResult::Pinned {
            target_key: prev_key,
            provider: pinned.provider.clone(),
            model: pinned.model.clone(),
            turn_effort: previous.turn_effort,
        }
    }
}
