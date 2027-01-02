//! Shared CLI child session pool with corrupted-session refusal and kill-tree retirement.

use std::collections::{BTreeMap, HashSet, VecDeque};

use sha2::{Digest, Sha256};

use super::child_process::ManagedChild;

pub const DEFAULT_LIVE_TTL_MS: u64 = 15 * 60 * 1000;
pub const DEFAULT_RESUME_TTL_MS: u64 = 30 * 60 * 1000;
pub const DEFAULT_MAX_KEPT_SESSIONS: usize = 64;
pub const DEFAULT_MAX_LIVE_SESSIONS: usize = 8;
pub const MAX_RETIRED_SESSIONS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFingerprint {
    pub model_id: String,
    pub effort: String,
    pub thinking_key: String,
    pub system_key: String,
    pub developer_keys: Vec<String>,
    pub tools_key: String,
    pub env_key: String,
    pub profile_name: String,
    pub executable_identity: String,
}

impl SessionFingerprint {
    /// Returns true when `next` preserves every invariant and appends only new developer messages.
    pub fn continues_to(&self, next: &Self) -> bool {
        self.model_id == next.model_id
            && self.effort == next.effort
            && self.thinking_key == next.thinking_key
            && self.system_key == next.system_key
            && self.tools_key == next.tools_key
            && self.env_key == next.env_key
            && self.profile_name == next.profile_name
            && self.executable_identity == next.executable_identity
            && next.developer_keys.len() >= self.developer_keys.len()
            && self
                .developer_keys
                .iter()
                .zip(next.developer_keys.iter())
                .all(|(a, b)| a == b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeRefusalReason {
    NotFound,
    SessionRetiredCorrupted,
    Expired,
    FingerprintDrift,
    PrefixLengthInvalid,
    PrefixHashDrift,
    MissingToolCallIds,
    OwnerAborted,
}

#[derive(Debug)]
pub struct PooledSessionEntry {
    pub owner_key: String,
    pub session_id: String,
    pub fingerprint: SessionFingerprint,
    pub expected_prefix_hashes: Vec<String>,
    pub pending_tool_call_ids: Vec<String>,
    pub created_at_ms: u64,
    pub last_used_at_ms: u64,
    pub live: Option<ManagedChild>,
    pub corrupted: bool,
}

impl PooledSessionEntry {
    pub fn retire_child(&mut self) {
        if let Some(mut child) = self.live.take() {
            child.kill_tree();
        }
    }
}

impl Drop for PooledSessionEntry {
    fn drop(&mut self) {
        self.retire_child();
    }
}

/// Bounded FIFO set of corrupted/retired session IDs that must NEVER be resumed.
#[derive(Debug, Default)]
pub struct RetiredSessions {
    order: VecDeque<String>,
    set: HashSet<String>,
    cap: usize,
}

impl RetiredSessions {
    pub fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            cap: cap.max(1),
        }
    }

    pub fn retire(&mut self, session_id: impl Into<String>) {
        let id = session_id.into();
        if id.is_empty() || self.set.contains(&id) {
            return;
        }
        while self.order.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.set.insert(id.clone());
        self.order.push_back(id);
    }

    pub fn is_retired(&self, session_id: &str) -> bool {
        self.set.contains(session_id)
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct SessionPoolConfig {
    pub live_ttl_ms: u64,
    pub resume_ttl_ms: u64,
    pub max_kept_sessions: usize,
    pub max_live_sessions: usize,
}

impl Default for SessionPoolConfig {
    fn default() -> Self {
        Self {
            live_ttl_ms: DEFAULT_LIVE_TTL_MS,
            resume_ttl_ms: DEFAULT_RESUME_TTL_MS,
            max_kept_sessions: DEFAULT_MAX_KEPT_SESSIONS,
            max_live_sessions: DEFAULT_MAX_LIVE_SESSIONS,
        }
    }
}

#[derive(Debug)]
pub struct ClaimRequest<'a> {
    pub owner_key: &'a str,
    pub fingerprint: &'a SessionFingerprint,
    pub incoming_message_hashes: &'a [String],
    pub returned_tool_call_ids: &'a [String],
    pub owner_aborted: bool,
    pub now_ms: u64,
}

#[derive(Debug)]
pub struct ClaimedSession {
    pub session_id: String,
    pub prefix_count: usize,
    pub delivered_developer_count: usize,
    pub live: Option<ManagedChild>,
}

pub struct CliSessionPool {
    config: SessionPoolConfig,
    entries: BTreeMap<String, PooledSessionEntry>,
    lru_order: VecDeque<String>,
    retired: RetiredSessions,
}

impl Default for CliSessionPool {
    fn default() -> Self {
        Self::new(SessionPoolConfig::default())
    }
}

impl CliSessionPool {
    pub fn new(config: SessionPoolConfig) -> Self {
        Self {
            config,
            entries: BTreeMap::new(),
            lru_order: VecDeque::new(),
            retired: RetiredSessions::new(MAX_RETIRED_SESSIONS),
        }
    }

    pub fn kept_count(&self) -> usize {
        self.entries.len()
    }

    pub fn live_count(&self) -> usize {
        self.entries.values().filter(|e| e.live.is_some()).count()
    }

    pub fn is_session_retired(&self, session_id: &str) -> bool {
        self.retired.is_retired(session_id)
    }

    pub fn mark_corrupted(&mut self, owner_key: &str, session_id: Option<&str>) {
        if let Some(mut entry) = self.entries.remove(owner_key) {
            self.retired.retire(entry.session_id.clone());
            entry.corrupted = true;
            entry.retire_child();
        }
        self.lru_order.retain(|k| k != owner_key);
        if let Some(sid) = session_id {
            self.retired.retire(sid.to_owned());
        }
    }

    pub fn retire_profile(&mut self, profile_name: &str) -> usize {
        let doomed: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.fingerprint.profile_name == profile_name)
            .map(|(k, _)| k.clone())
            .collect();
        let count = doomed.len();
        for key in doomed {
            if let Some(mut entry) = self.entries.remove(&key) {
                entry.retire_child();
            }
            self.lru_order.retain(|k| k != &key);
        }
        count
    }

    pub fn evict_expired(&mut self, now_ms: u64) {
        let mut drop_keys = Vec::new();
        for (key, entry) in &mut self.entries {
            let age = now_ms.saturating_sub(entry.last_used_at_ms);
            if age >= self.config.resume_ttl_ms {
                drop_keys.push(key.clone());
            } else if age >= self.config.live_ttl_ms {
                entry.retire_child();
            }
        }
        for key in drop_keys {
            if let Some(mut entry) = self.entries.remove(&key) {
                entry.retire_child();
            }
            self.lru_order.retain(|k| k != &key);
        }
    }

    /// Store a session for future resume. Refuses to store corrupted or already-retired sessions.
    pub fn keep(&mut self, mut entry: PooledSessionEntry, now_ms: u64) -> bool {
        if entry.corrupted
            || entry.session_id.is_empty()
            || self.retired.is_retired(&entry.session_id)
        {
            self.retired.retire(entry.session_id.clone());
            entry.retire_child();
            return false;
        }
        self.evict_expired(now_ms);
        let owner_key = entry.owner_key.clone();
        if let Some(mut previous) = self.entries.remove(&owner_key) {
            previous.retire_child();
        }
        self.lru_order.retain(|k| k != &owner_key);

        if entry.live.is_some() && self.config.max_live_sessions == 0 {
            entry.retire_child();
        } else if entry.live.is_some() {
            while self.live_count() >= self.config.max_live_sessions {
                let oldest_live = self
                    .lru_order
                    .iter()
                    .find(|k| self.entries.get(*k).is_some_and(|e| e.live.is_some()))
                    .cloned();
                let Some(victim) = oldest_live else {
                    break;
                };
                if let Some(e) = self.entries.get_mut(&victim) {
                    e.retire_child();
                }
            }
        }

        if self.config.max_kept_sessions == 0 {
            entry.retire_child();
            return false;
        }
        while self.entries.len() >= self.config.max_kept_sessions {
            let Some(oldest) = self.lru_order.pop_front() else {
                break;
            };
            if let Some(mut evicted) = self.entries.remove(&oldest) {
                evicted.retire_child();
            }
        }

        entry.last_used_at_ms = now_ms;
        self.lru_order.push_back(owner_key.clone());
        self.entries.insert(owner_key, entry);
        true
    }

    pub fn claim(&mut self, req: &ClaimRequest<'_>) -> Result<ClaimedSession, ResumeRefusalReason> {
        self.evict_expired(req.now_ms);
        let Some(mut entry) = self.entries.remove(req.owner_key) else {
            return Err(ResumeRefusalReason::NotFound);
        };
        self.lru_order.retain(|k| k != req.owner_key);

        if req.owner_aborted {
            entry.retire_child();
            return Err(ResumeRefusalReason::OwnerAborted);
        }
        if entry.corrupted || self.retired.is_retired(&entry.session_id) {
            self.retired.retire(entry.session_id.clone());
            entry.retire_child();
            return Err(ResumeRefusalReason::SessionRetiredCorrupted);
        }
        let age = req.now_ms.saturating_sub(entry.last_used_at_ms);
        if age >= self.config.resume_ttl_ms {
            entry.retire_child();
            return Err(ResumeRefusalReason::Expired);
        }
        if !entry.fingerprint.continues_to(req.fingerprint) {
            entry.retire_child();
            return Err(ResumeRefusalReason::FingerprintDrift);
        }
        let prefix_len = entry.expected_prefix_hashes.len();
        if req.incoming_message_hashes.len() <= prefix_len {
            entry.retire_child();
            return Err(ResumeRefusalReason::PrefixLengthInvalid);
        }
        if req.incoming_message_hashes[..prefix_len] != entry.expected_prefix_hashes[..] {
            entry.retire_child();
            return Err(ResumeRefusalReason::PrefixHashDrift);
        }
        if !entry.pending_tool_call_ids.is_empty() {
            let returned: HashSet<&str> = req
                .returned_tool_call_ids
                .iter()
                .map(String::as_str)
                .collect();
            let all_present = entry
                .pending_tool_call_ids
                .iter()
                .all(|id| returned.contains(id.as_str()));
            if !all_present {
                entry.retire_child();
                return Err(ResumeRefusalReason::MissingToolCallIds);
            }
        }

        let live = if age < self.config.live_ttl_ms {
            entry.live.take().filter(|_| true).and_then(|mut child| {
                if child.is_alive() {
                    Some(child)
                } else {
                    child.kill_tree();
                    None
                }
            })
        } else {
            entry.retire_child();
            None
        };

        Ok(ClaimedSession {
            session_id: entry.session_id.clone(),
            prefix_count: prefix_len,
            delivered_developer_count: entry.fingerprint.developer_keys.len(),
            live,
        })
    }

    pub fn shutdown_all(&mut self) {
        let keys: Vec<String> = self.entries.keys().cloned().collect();
        for key in keys {
            if let Some(mut entry) = self.entries.remove(&key) {
                entry.retire_child();
            }
        }
        self.lru_order.clear();
    }
}

impl Drop for CliSessionPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
