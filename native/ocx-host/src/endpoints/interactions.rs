//! P14-60: Gemini Interactions bounded in-memory LRU store and endpoints
//! (`POST /v1beta|v1/interactions`, `GET|DELETE /v1beta|v1/interactions/{id}`,
//! `POST /v1beta|v1/interactions/{id}/cancel`).
//!
//! Enforces strict per-API-key ownership (a foreign key gets 404 on GET, DELETE, cancel,
//! and `previous_interaction_id` chaining), bounded entry/byte caps with oldest/LRU
//! eviction, lazy 24h TTL expiry, and `Cache-Control: no-store` on every response.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::endpoints::chat::{ReasoningReplayCache, handle_chat_completions};
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::gemini::gemini_error;
use crate::endpoints::stream_util::{WorkflowSendTracker, derive_owner_key, fill_csprng_salt};
use crate::endpoints::types::{
    Clock, EndpointCodec, EndpointConfig, EndpointRequest, EndpointResponse, UpstreamTransport,
    UsageCommitGuard,
};

pub const DEFAULT_INTERACTION_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
pub const DEFAULT_MAX_INTERACTIONS: usize = 1_000;
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_MAX_OWNER_INTERACTIONS: usize = 200;
pub const DEFAULT_MAX_OWNER_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const INTERACTION_STORED_HEADER: &str = "x-opencodex-interaction-stored";

#[derive(Debug, Clone, Copy)]
pub struct InteractionsStoreLimits {
    pub ttl_ms: i64,
    pub max_entries: usize,
    pub max_total_bytes: usize,
    pub max_owner_entries: usize,
    pub max_owner_bytes: usize,
    pub max_entry_bytes: usize,
}

impl Default for InteractionsStoreLimits {
    fn default() -> Self {
        Self {
            ttl_ms: DEFAULT_INTERACTION_TTL_MS,
            max_entries: DEFAULT_MAX_INTERACTIONS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_owner_entries: DEFAULT_MAX_OWNER_INTERACTIONS,
            max_owner_bytes: DEFAULT_MAX_OWNER_BYTES,
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredInteraction {
    pub id: String,
    pub owner: String,
    pub history: Vec<Value>,
    pub resource: Value,
    pub bytes: usize,
    pub written_at: i64,
}

#[derive(Debug, Default)]
struct OwnerTotals {
    count: usize,
    bytes: usize,
}

struct StoreInner {
    order: VecDeque<String>,
    entries: HashMap<String, StoredInteraction>,
    owner_totals: HashMap<String, OwnerTotals>,
    total_bytes: usize,
}

impl StoreInner {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            owner_totals: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn drop_id(&mut self, id: &str) -> usize {
        let Some(entry) = self.entries.remove(id) else {
            return 0;
        };
        if let Some(pos) = self.order.iter().position(|x| x == id) {
            self.order.remove(pos);
        }
        self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
        if let Some(totals) = self.owner_totals.get_mut(&entry.owner) {
            totals.count = totals.count.saturating_sub(1);
            totals.bytes = totals.bytes.saturating_sub(entry.bytes);
            if totals.count == 0 {
                self.owner_totals.remove(&entry.owner);
            }
        }
        entry.bytes
    }

    fn touch_lru(&mut self, id: &str) {
        if let Some(pos) = self.order.iter().position(|x| x == id) {
            self.order.remove(pos);
            self.order.push_back(id.to_owned());
        }
    }

    fn sweep_expired(&mut self, now_ms: i64, ttl_ms: i64) {
        let expired: Vec<String> = self
            .entries
            .values()
            .filter(|e| now_ms.saturating_sub(e.written_at) >= ttl_ms)
            .map(|e| e.id.clone())
            .collect();
        for id in expired {
            self.drop_id(&id);
        }
    }
}

/// Process-local bounded in-memory LRU interaction store with owner isolation.
pub struct InteractionsStore {
    salt: [u8; 16],
    limits: InteractionsStoreLimits,
    next_id: AtomicU64,
    inner: Mutex<StoreInner>,
}

impl Default for InteractionsStore {
    fn default() -> Self {
        Self::with_limits(InteractionsStoreLimits::default())
    }
}

impl InteractionsStore {
    pub fn with_limits(limits: InteractionsStoreLimits) -> Self {
        Self {
            salt: fill_csprng_salt(),
            limits,
            next_id: AtomicU64::new(1),
            inner: Mutex::new(StoreInner::new()),
        }
    }

    pub fn next_interaction_id(&self) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("inter_{seq:012x}")
    }

    pub fn owner_for_request(&self, req: &EndpointRequest) -> Option<String> {
        derive_owner_key(
            &self.salt,
            req.caller.api_key_presented.as_ref(),
            req.caller.is_loopback,
        )
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_bytes
    }

    /// Store an interaction under `owner`. Evicts oldest/LRU entries belonging to the same owner
    /// (never another owner's entries!) when capacity is exceeded; atomically refuses if it
    /// still cannot fit.
    pub fn remember(
        &self,
        id: String,
        owner: String,
        history: Vec<Value>,
        resource: Value,
        now_ms: i64,
    ) -> bool {
        let bytes = serde_json::to_string(&history).map_or(0, |s| s.len())
            + serde_json::to_string(&resource).map_or(0, |s| s.len());
        if bytes > self.limits.max_entry_bytes {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sweep_expired(now_ms, self.limits.ttl_ms);

        if let Some(prev) = inner.entries.get(&id)
            && prev.owner != owner
        {
            return false;
        }
        let prev_bytes = inner.entries.get(&id).map_or(0, |e| e.bytes);
        let extra_count = usize::from(!inner.entries.contains_key(&id));
        let owner_cur = inner.owner_totals.get(&owner);
        let owner_count_after = owner_cur.map_or(0, |t| t.count) + extra_count;
        let owner_bytes_after = owner_cur
            .map_or(0, |t| t.bytes)
            .saturating_sub(prev_bytes)
            .saturating_add(bytes);
        let global_count_after = inner.entries.len() + extra_count;
        let global_bytes_after = inner
            .total_bytes
            .saturating_sub(prev_bytes)
            .saturating_add(bytes);

        let mut count_needed = owner_count_after
            .saturating_sub(self.limits.max_owner_entries)
            .max(global_count_after.saturating_sub(self.limits.max_entries));
        let mut bytes_needed = owner_bytes_after
            .saturating_sub(self.limits.max_owner_bytes)
            .max(global_bytes_after.saturating_sub(self.limits.max_total_bytes));

        let mut to_evict = Vec::new();
        if count_needed > 0 || bytes_needed > 0 {
            for candidate_id in &inner.order {
                let Some(cand) = inner.entries.get(candidate_id) else {
                    continue;
                };
                if cand.owner != owner || cand.id == id {
                    continue;
                }
                to_evict.push(cand.id.clone());
                count_needed = count_needed.saturating_sub(1);
                bytes_needed = bytes_needed.saturating_sub(cand.bytes);
                if count_needed == 0 && bytes_needed == 0 {
                    break;
                }
            }
            if count_needed > 0 || bytes_needed > 0 {
                return false;
            }
        }

        for evict_id in to_evict {
            inner.drop_id(&evict_id);
        }
        inner.drop_id(&id);
        inner.order.push_back(id.clone());
        inner.total_bytes = inner.total_bytes.saturating_add(bytes);
        let totals = inner.owner_totals.entry(owner.clone()).or_default();
        totals.count += 1;
        totals.bytes = totals.bytes.saturating_add(bytes);
        inner.entries.insert(
            id.clone(),
            StoredInteraction {
                id,
                owner,
                history,
                resource,
                bytes,
                written_at: now_ms,
            },
        );
        true
    }

    /// Recall an interaction iff it exists, is unexpired, and belongs to `owner`.
    /// Touches LRU order on hit.
    pub fn recall(&self, id: &str, owner: Option<&str>, now_ms: i64) -> Option<StoredInteraction> {
        let owner = owner?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired = inner
            .entries
            .get(id)
            .is_some_and(|e| now_ms.saturating_sub(e.written_at) >= self.limits.ttl_ms);
        if expired {
            inner.drop_id(id);
            return None;
        }
        let matches = inner.entries.get(id).is_some_and(|e| e.owner == owner);
        if !matches {
            return None;
        }
        inner.touch_lru(id);
        inner.entries.get(id).cloned()
    }

    /// Delete an interaction iff it exists, is unexpired, and belongs to `owner`.
    pub fn forget(&self, id: &str, owner: Option<&str>, now_ms: i64) -> bool {
        let Some(owner) = owner else {
            return false;
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let valid_owner = inner.entries.get(id).is_some_and(|e| {
            e.owner == owner && now_ms.saturating_sub(e.written_at) < self.limits.ttl_ms
        });
        if !valid_owner {
            return false;
        }
        inner.drop_id(id) > 0
    }

    /// Evict oldest entry across all owners for process memory-budget relief.
    pub fn evict_oldest_for_budget(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(oldest) = inner.order.front().cloned() else {
            return 0;
        };
        inner.drop_id(&oldest)
    }
}

/// Handle `GET|DELETE /v1beta|v1/interactions/{id}` and `POST /v1beta|v1/interactions/{id}/cancel`.
pub fn handle_interaction_resource(
    req: &EndpointRequest,
    id: &str,
    is_cancel: bool,
    store: &InteractionsStore,
    clock: &dyn Clock,
) -> EndpointResponse {
    let resp = if req.caller.auth_via_x_api_key {
        gemini_error(401, "opencodex API key required")
    } else {
        let owner = store.owner_for_request(req);
        let now_ms = clock.now_ms();
        if is_cancel {
            if store.recall(id, owner.as_deref(), now_ms).is_some() {
                gemini_error(400, "only background interactions can be cancelled")
            } else {
                gemini_error(404, "interaction not found")
            }
        } else if req.method.eq_ignore_ascii_case("DELETE") {
            if store.forget(id, owner.as_deref(), now_ms) {
                EndpointResponse::json(200, &json!({}))
            } else {
                gemini_error(404, "interaction not found")
            }
        } else if let Some(entry) = store.recall(id, owner.as_deref(), now_ms) {
            EndpointResponse::json(200, &entry.resource)
        } else {
            gemini_error(404, "interaction not found")
        }
    };
    resp.with_header("cache-control", "no-store")
}

/// Handle `POST /v1beta|v1/interactions`.
#[allow(clippy::too_many_arguments)]
pub async fn handle_interaction_create(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    store: &InteractionsStore,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    let resp = run_interaction_create(
        req,
        config,
        transport,
        codec,
        store,
        usage_guard,
        diagnostics,
        workflow,
        reasoning_cache,
        clock,
    )
    .await;
    resp.with_header("cache-control", "no-store")
}

#[allow(clippy::too_many_arguments)]
async fn run_interaction_create(
    req: &EndpointRequest,
    config: &EndpointConfig,
    transport: &dyn UpstreamTransport,
    codec: &dyn EndpointCodec,
    store: &InteractionsStore,
    usage_guard: &UsageCommitGuard,
    diagnostics: &DataPlaneDiagnostics,
    workflow: &WorkflowSendTracker,
    reasoning_cache: &ReasoningReplayCache,
    clock: &dyn Clock,
) -> EndpointResponse {
    if req.caller.auth_via_x_api_key {
        return gemini_error(401, "opencodex API key required");
    }
    if config.draining {
        return gemini_error(503, "Server is shutting down");
    }
    if req.body.len() > config.max_inbound_body_bytes {
        return gemini_error(413, "request body too large");
    }
    let body: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(v) if v.is_object() => v,
        _ => return gemini_error(400, "invalid JSON body"),
    };
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return gemini_error(400, "model is required");
    };
    let owner = store.owner_for_request(req);
    let now_ms = clock.now_ms();
    let prev_id = body
        .get("previous_interaction_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut history: Vec<Value> = Vec::new();
    if let Some(pid) = prev_id {
        let Some(prev) = store.recall(pid, owner.as_deref(), now_ms) else {
            return gemini_error(404, "interaction not found");
        };
        history.extend(prev.history);
    }

    let input_text = match body.get("input") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Array(parts)) if !parts.is_empty() => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str).or_else(|| p.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return gemini_error(400, "input is required"),
    };
    let user_msg = json!({ "role": "user", "content": input_text });
    let mut messages = history.clone();
    if let Some(sys) = body.get("system_instruction").and_then(Value::as_str) {
        messages.insert(0, json!({ "role": "system", "content": sys }));
    }
    messages.push(user_msg.clone());

    let chat_body = json!({
        "model": model,
        "stream": false,
        "messages": messages,
    });
    let mut inner_req = req.clone();
    inner_req.path = "/v1/chat/completions".to_owned();
    inner_req.body = bytes::Bytes::from(chat_body.to_string());

    let inner = handle_chat_completions(
        &inner_req,
        config,
        transport,
        codec,
        usage_guard,
        diagnostics,
        workflow,
        reasoning_cache,
        clock,
    )
    .await;
    if inner.status < 200 || inner.status >= 300 {
        return gemini_error(inner.status, "interaction upstream request failed");
    }
    let Ok(chat_json) = inner.json_body() else {
        return gemini_error(502, "invalid upstream response");
    };
    let answer_text = chat_json
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let interaction_id = store.next_interaction_id();
    let mut resource = json!({
        "id": interaction_id,
        "model": model,
        "status": "completed",
        "created": now_ms,
        "outputs": [{ "type": "text", "text": answer_text }],
    });
    if let Some(pid) = prev_id
        && let Some(obj) = resource.as_object_mut()
    {
        obj.insert("previous_interaction_id".to_owned(), json!(pid));
    }

    let wants_store = body.get("store").and_then(Value::as_bool).unwrap_or(true);
    let mut out = EndpointResponse::json(200, &resource);
    if wants_store {
        let mut next_history = history;
        next_history.push(user_msg);
        next_history.push(json!({ "role": "assistant", "content": answer_text }));
        let kept = owner.is_some_and(|o| {
            store.remember(
                interaction_id,
                o,
                next_history,
                resource.clone(),
                clock.now_ms(),
            )
        });
        out = out
            .with_header(
                INTERACTION_STORED_HEADER,
                if kept { "true" } else { "false" },
            )
            .with_header("access-control-expose-headers", INTERACTION_STORED_HEADER);
    }
    out
}
