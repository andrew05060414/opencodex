//! Subagent spawn detection, collaboration surface detection, managed `[agents]`
//! defaults transformation, and parent-session account-affinity preservation.
//! Matches `src/server/effort-policy.ts`, `src/server/responses/collaboration.ts`,
//! `src/codex/subagent-defaults.ts`, and `src/codex/lineage.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use hyper::HeaderMap;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::combo::Clock;

pub const MANAGED_SUBAGENT_DEFAULT_MARKER: &str = "# Managed by opencodex: native subagent default";
pub const MANAGED_AGENTS_TABLE_MARKER: &str =
    "# Managed by opencodex: native subagent defaults table";

pub const LINEAGE_COMPONENT_MAX_BYTES: usize = 512;
pub const LINEAGE_IDLE_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
pub const LINEAGE_MAX_ENTRIES: usize = 2048;
pub const LINEAGE_MAX_SCOPES: usize = 64;

/// Exact match for Codex spawned-child subagent requests (`src/server/effort-policy.ts:10-21`).
pub fn is_thread_spawn_request(headers: &HeaderMap) -> bool {
    if headers
        .get("x-openai-subagent")
        .and_then(|v| v.to_str().ok())
        == Some("collab_spawn")
    {
        return true;
    }
    headers
        .get("x-codex-turn-metadata")
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_thread_spawn_turn_metadata)
}

pub fn is_thread_spawn_turn_metadata(turn_meta: &str) -> bool {
    if turn_meta.is_empty() {
        return false;
    }
    serde_json::from_str::<Value>(turn_meta)
        .ok()
        .and_then(|v| {
            v.get("subagent_kind")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .as_deref()
        == Some("thread_spawn")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollabSurface {
    V1,
    V2,
}

#[derive(Debug, Clone)]
pub struct ToolDecl {
    pub name: String,
    pub namespace: Option<String>,
}

/// Detect collaboration surface (`v1` vs `v2`) from declared tools (`collaboration.ts:249-280`).
pub fn detect_collab_surface(tools: &[ToolDecl]) -> Option<CollabSurface> {
    let mut namespaced_spawn = false;
    let mut flat_spawn = false;
    let mut v1_only = false;
    let mut v2_only = false;

    for t in tools {
        match t.name.as_str() {
            "spawn_agent" => {
                if t.namespace.is_some() {
                    namespaced_spawn = true;
                } else {
                    flat_spawn = true;
                }
            }
            "send_input" | "resume_agent" | "close_agent" => v1_only = true,
            "send_message" | "followup_task" | "interrupt_agent" | "list_agents" => v2_only = true,
            _ => {}
        }
    }
    if !namespaced_spawn && !flat_spawn {
        return None;
    }
    if namespaced_spawn && flat_spawn {
        return None;
    }
    if v1_only && v2_only {
        return None;
    }
    if v1_only {
        return Some(CollabSurface::V1);
    }
    if v2_only {
        return Some(CollabSurface::V2);
    }
    if namespaced_spawn {
        Some(CollabSurface::V1)
    } else {
        Some(CollabSurface::V2)
    }
}

#[derive(Debug, Clone)]
struct AffinityRecord {
    account_id: String,
    cohort_key: String,
    last_used_ms: u64,
}

const LINEAGE_MAX_THREADS_PER_SCOPE: usize = LINEAGE_MAX_ENTRIES * 4;

#[derive(Default)]
struct ScopeAffinity {
    by_cohort: HashMap<String, AffinityRecord>,
    by_thread: HashMap<String, String>,
    thread_order: VecDeque<String>,
    order: VecDeque<String>,
    last_used_ms: u64,
}

impl ScopeAffinity {
    fn insert_thread(&mut self, tid: String, cohort: String) {
        if self.by_thread.contains_key(&tid) {
            self.thread_order.retain(|k| k != &tid);
        }
        self.by_thread.insert(tid.clone(), cohort);
        self.thread_order.push_back(tid);
        while self.by_thread.len() > LINEAGE_MAX_THREADS_PER_SCOPE {
            let Some(oldest) = self.thread_order.pop_front() else {
                break;
            };
            self.by_thread.remove(&oldest);
        }
    }
}

/// Process-local, caller-isolated parent-session account-affinity store.
/// Preserves the parent session's serving account across spawned subagents and grandchildren.
pub struct ParentSessionAffinityStore {
    clock: Arc<dyn Clock>,
    secret_salt: [u8; 32],
    scopes: Mutex<HashMap<String, ScopeAffinity>>,
}

impl ParentSessionAffinityStore {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let mut salt = [0u8; 32];
        let _ = getrandom::fill(&mut salt);
        Self {
            clock,
            secret_salt: salt,
            scopes: Mutex::new(HashMap::new()),
        }
    }

    fn scope_key(&self, headers: &HeaderMap) -> String {
        let Some(auth) = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return "local".to_owned();
        };
        let mut hasher = Sha256::new();
        hasher.update(self.secret_salt);
        hasher.update(b"scope\0");
        hasher.update(auth.as_bytes());
        hex_digest(hasher.finalize())
    }

    fn cohort_key(&self, anchor: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.secret_salt);
        hasher.update(b"opencodex-app-pool-affinity-v1\0");
        hasher.update(anchor.as_bytes());
        hasher.update(b"\0");
        hasher.update(anchor.as_bytes());
        format!("app:{}", hex_digest(hasher.finalize()))
    }

    fn bounded_header(headers: &HeaderMap, name: &str) -> Option<String> {
        let raw = headers.get(name)?.to_str().ok()?.trim();
        if raw.is_empty() || raw.len() > LINEAGE_COMPONENT_MAX_BYTES {
            return None;
        }
        Some(raw.to_owned())
    }

    /// Record the serving account for a parent (or root) session turn.
    pub fn bind_account(&self, headers: &HeaderMap, account_id: &str) -> Option<String> {
        if account_id.trim().is_empty() {
            return None;
        }
        let thread_id = Self::bounded_header(headers, "thread-id");
        let session_id = Self::bounded_header(headers, "session-id");
        let parent_id = Self::bounded_header(headers, "x-codex-parent-thread-id");
        let anchor = session_id
            .as_deref()
            .or(parent_id.as_deref())
            .or(thread_id.as_deref())?;
        let now = self.clock.now_epoch_ms();
        let scope_id = self.scope_key(headers);

        let mut scopes = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        if !scopes.contains_key(&scope_id)
            && scopes.len() >= LINEAGE_MAX_SCOPES
            && let Some(oldest_scope) = scopes
                .iter()
                .min_by_key(|(_, s)| s.last_used_ms)
                .map(|(k, _)| k.clone())
        {
            scopes.remove(&oldest_scope);
        }
        let scope = scopes.entry(scope_id).or_default();
        scope.last_used_ms = now;

        let cohort = if let Some(ref pid) = parent_id
            && let Some(parent_cohort) = scope.by_thread.get(pid)
        {
            parent_cohort.clone()
        } else {
            self.cohort_key(anchor)
        };

        scope.order.retain(|k| k != &cohort);
        scope.order.push_back(cohort.clone());
        scope.by_cohort.insert(
            cohort.clone(),
            AffinityRecord {
                account_id: account_id.to_owned(),
                cohort_key: cohort.clone(),
                last_used_ms: now,
            },
        );
        if let Some(tid) = thread_id {
            scope.insert_thread(tid, cohort.clone());
        }
        if let Some(pid) = parent_id
            && !scope.by_thread.contains_key(&pid)
        {
            scope.insert_thread(pid, cohort.clone());
        }
        while scope.by_cohort.len() > LINEAGE_MAX_ENTRIES {
            let Some(oldest) = scope.order.pop_front() else {
                break;
            };
            scope.by_cohort.remove(&oldest);
            scope.by_thread.retain(|_, v| v != &oldest);
            scope
                .thread_order
                .retain(|t| scope.by_thread.contains_key(t));
        }
        Some(cohort)
    }

    /// Resolve the parent session's bound serving account for a spawned subagent request.
    pub fn resolve_parent_account(&self, headers: &HeaderMap) -> Option<String> {
        let session_id = Self::bounded_header(headers, "session-id");
        let parent_id = Self::bounded_header(headers, "x-codex-parent-thread-id");
        let thread_id = Self::bounded_header(headers, "thread-id");
        let now = self.clock.now_epoch_ms();
        let scope_id = self.scope_key(headers);

        let mut scopes = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let scope = scopes.get_mut(&scope_id)?;

        // Check parent thread record first, then shared session cohort, then own thread.
        let mut candidate_cohorts = Vec::new();
        if let Some(ref pid) = parent_id {
            if let Some(c) = scope.by_thread.get(pid) {
                candidate_cohorts.push(c.clone());
            }
            candidate_cohorts.push(self.cohort_key(pid));
        }
        if let Some(ref sid) = session_id {
            candidate_cohorts.push(self.cohort_key(sid));
        }
        if let Some(ref tid) = thread_id
            && let Some(c) = scope.by_thread.get(tid)
        {
            candidate_cohorts.push(c.clone());
        }

        for cohort in candidate_cohorts {
            if let Some(rec) = scope.by_cohort.get(&cohort)
                && now.saturating_sub(rec.last_used_ms) <= LINEAGE_IDLE_TTL_MS
            {
                let acct = rec.account_id.clone();
                let matched_cohort = rec.cohort_key.clone();
                if let Some(tid) = thread_id {
                    scope.insert_thread(tid, matched_cohort);
                }
                return Some(acct);
            }
        }
        None
    }
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSubagentDefaults {
    pub model: String,
    pub reasoning_effort: Option<String>,
}

fn is_toml_key_assignment(trimmed: &str, key: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    rest.trim_start().starts_with('=')
}

/// Ownership-aware update of `[agents]` defaults in Codex `config.toml`.
/// Refuses to overwrite user-owned entries (entries without the opencodex marker).
pub fn transform_managed_subagent_defaults(
    content: &str,
    defaults: Option<&ManagedSubagentDefaults>,
) -> Result<String, String> {
    let lines: Vec<&str> = content.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 6);
    let mut in_agents = false;
    let mut saw_agents = false;
    let mut skip_next_managed_assignment = false;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if skip_next_managed_assignment {
            skip_next_managed_assignment = false;
            continue;
        }
        if trimmed.starts_with('[') {
            in_agents = trimmed == "[agents]";
            if in_agents {
                saw_agents = true;
            }
        }
        if trimmed == MANAGED_SUBAGENT_DEFAULT_MARKER {
            if !in_agents {
                return Err("orphaned managed subagent default marker".to_owned());
            }
            let next = lines.get(idx + 1).map(|l| l.trim()).unwrap_or("");
            if is_toml_key_assignment(next, "default_subagent_model")
                || is_toml_key_assignment(next, "default_subagent_reasoning_effort")
            {
                skip_next_managed_assignment = true;
                continue;
            }
            return Err("orphaned managed subagent default marker".to_owned());
        }
        if in_agents
            && defaults.is_some()
            && (is_toml_key_assignment(trimmed, "default_subagent_model")
                || is_toml_key_assignment(trimmed, "default_subagent_reasoning_effort"))
        {
            return Err("user-owned subagent default conflict".to_owned());
        }
        out.push((*line).to_owned());
    }

    if let Some(d) = defaults {
        if d.model.trim().is_empty() {
            return Err("managed subagent model must be non-empty".to_owned());
        }
        if !saw_agents {
            if !out.is_empty() && !out.last().unwrap().is_empty() {
                out.push(String::new());
            }
            out.push(MANAGED_AGENTS_TABLE_MARKER.to_owned());
            out.push("[agents]".to_owned());
        }
        let insert_at = out
            .iter()
            .position(|l| l.trim() == "[agents]")
            .map(|p| p + 1)
            .unwrap_or(out.len());
        let mut injected = vec![
            MANAGED_SUBAGENT_DEFAULT_MARKER.to_owned(),
            format!("default_subagent_model = {}", serde_json::json!(d.model)),
        ];
        if let Some(ref eff) = d.reasoning_effort {
            injected.push(MANAGED_SUBAGENT_DEFAULT_MARKER.to_owned());
            injected.push(format!(
                "default_subagent_reasoning_effort = {}",
                serde_json::json!(eff)
            ));
        }
        out.splice(insert_at..insert_at, injected);
    } else if let Some(agents_idx) = out.iter().position(|l| l.trim() == "[agents]")
        && agents_idx > 0
        && out[agents_idx - 1].trim() == MANAGED_AGENTS_TABLE_MARKER
    {
        let mut end = agents_idx + 1;
        while end < out.len() && !out[end].trim().starts_with('[') {
            end += 1;
        }
        let body_empty = out[agents_idx + 1..end].iter().all(|l| l.trim().is_empty());
        if body_empty {
            let start = agents_idx - 1;
            out.drain(start..end);
            while out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
        } else {
            out.remove(agents_idx - 1);
        }
    }

    let mut result = out.join("\n");
    if (content.ends_with('\n') && !result.is_empty()) || !result.is_empty() {
        result.push('\n');
    }
    Ok(result)
}
