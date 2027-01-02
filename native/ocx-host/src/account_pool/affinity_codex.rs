//! ChatGPT / Codex thread affinity store (24h idle TTL, 2,048 max entries, 60s re-check,
//! 10m transient bypass preserving binding, refresh hand-off vs new-login invalidation,
//! and hashed thread IDs only on disk).
//!
//! Mirrors `src/codex/routing/thread-affinity.ts` and `src/codex/routing/transient-hold-dispatch.ts`.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::codex::MAIN_CODEX_ACCOUNT_ID;
use super::file_store::{
    atomic_write_private_file, domain_digest, is_lower_hex_64, read_bounded_regular_file,
};

pub const CODEX_THREAD_AFFINITY_IDLE_TTL_MS: u64 = 24 * 60 * 60_000;
pub const CODEX_THREAD_AFFINITY_MAX_ENTRIES: usize = 2_048;
pub const CODEX_THREAD_AFFINITY_REEVAL_INTERVAL_MS: u64 = 60_000;
pub const CODEX_TRANSIENT_AFFINITY_HOLD_MS: u64 = 10 * 60_000;
pub const MAX_CODEX_AFFINITY_FILE_BYTES: usize = 1_048_576;
const MAX_ACCOUNT_ID_LEN: usize = 512;

pub fn codex_thread_row_digest(thread_id: &str) -> String {
    domain_digest("opencodex/codex-affinity/conversation/v1", thread_id)
}

pub fn codex_thread_identity_fence(identity: &str) -> String {
    domain_digest("opencodex/codex-affinity/identity/v1", identity)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodexThreadScope {
    Legacy,
    Shared,
    Reserve,
    ModelDetour { base: String, model: String },
}

impl CodexThreadScope {
    pub fn is_model_detour(&self) -> bool {
        matches!(self, Self::ModelDetour { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexThreadAffinityEntry {
    pub account_id: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_fence: Option<String>,
    pub created_at_ms: u64,
    pub last_used_at_ms: u64,
    pub last_reeval_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_hold_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_detour_account_id: Option<String>,
}

impl CodexThreadAffinityEntry {
    pub fn is_expired(&self, now_ms: u64, idle_ttl_ms: u64) -> bool {
        now_ms < self.last_used_at_ms || now_ms.saturating_sub(self.last_used_at_ms) > idle_ttl_ms
    }

    /// 60s re-evaluation gate to prevent per-request flapping.
    pub fn should_reevaluate_quota(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_reeval_at_ms) >= CODEX_THREAD_AFFINITY_REEVAL_INTERVAL_MS
    }

    /// True once the 10-minute transient bypass hold has expired and binding should be released.
    pub fn is_transient_hold_expired(&self, now_ms: u64) -> bool {
        self.transient_hold_since_ms
            .is_some_and(|since| now_ms.saturating_sub(since) > CODEX_TRANSIENT_AFFINITY_HOLD_MS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexAffinityLookup {
    Bound {
        account_id: String,
        needs_quota_reeval: bool,
    },
    /// Primary binding is preserved during a <= 10m transient bypass while detouring to sibling.
    TransientBypass {
        bound_account_id: String,
        detour_account_id: String,
    },
    Released {
        reason: CodexAffinityReleaseReason,
    },
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexAffinityReleaseReason {
    Expired,
    GenerationChanged,
    TransientHoldExpired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedCodexRow {
    thread_digest: String,
    scope: CodexThreadScope,
    entry: CodexThreadAffinityEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedCodexAffinityFile {
    version: u32,
    rows: Vec<PersistedCodexRow>,
}

/// ChatGPT thread affinity store keyed strictly by SHA-256 thread digests (zero raw thread IDs).
#[derive(Debug)]
pub struct CodexThreadAffinityStore {
    rows: HashMap<(String, CodexThreadScope), CodexThreadAffinityEntry>,
    max_entries: usize,
    idle_ttl_ms: u64,
    max_file_bytes: usize,
}

impl Default for CodexThreadAffinityStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexThreadAffinityStore {
    pub fn new() -> Self {
        Self::with_limits(
            CODEX_THREAD_AFFINITY_MAX_ENTRIES,
            CODEX_THREAD_AFFINITY_IDLE_TTL_MS,
        )
    }

    pub fn with_limits(max_entries: usize, idle_ttl_ms: u64) -> Self {
        Self::with_file_cap(max_entries, idle_ttl_ms, MAX_CODEX_AFFINITY_FILE_BYTES)
    }

    pub fn with_file_cap(max_entries: usize, idle_ttl_ms: u64, max_file_bytes: usize) -> Self {
        Self {
            rows: HashMap::new(),
            max_entries: max_entries.max(1),
            idle_ttl_ms,
            max_file_bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn bind(
        &mut self,
        raw_thread_id: &str,
        scope: CodexThreadScope,
        account_id: impl Into<String>,
        generation: u64,
        identity: Option<&str>,
        now_ms: u64,
    ) {
        if raw_thread_id.trim().is_empty() {
            return;
        }
        self.prune_expired(now_ms);
        let thread_digest = codex_thread_row_digest(raw_thread_id);
        let account_id = account_id.into();
        let key = (thread_digest, scope);
        let created_at_ms = self
            .rows
            .get(&key)
            .map_or(now_ms, |prev| prev.created_at_ms);
        let entry = CodexThreadAffinityEntry {
            generation: if account_id == MAIN_CODEX_ACCOUNT_ID {
                0
            } else {
                generation
            },
            account_id,
            identity_fence: identity.map(codex_thread_identity_fence),
            created_at_ms,
            last_used_at_ms: now_ms,
            last_reeval_at_ms: now_ms,
            transient_hold_since_ms: None,
            transient_detour_account_id: None,
        };
        self.rows.insert(key, entry);
        self.evict_lru();
    }

    /// Resolve a thread binding, honoring 24h TTL, live generation/identity fence,
    /// 60s re-evaluation cadence, and 10m transient bypass (preserving the primary binding).
    pub fn resolve(
        &mut self,
        raw_thread_id: &str,
        scope: &CodexThreadScope,
        live_generations: &BTreeMap<String, (u64, Option<String>)>,
        bound_is_transiently_degraded: bool,
        detour_candidate: Option<&str>,
        now_ms: u64,
    ) -> CodexAffinityLookup {
        if raw_thread_id.trim().is_empty() {
            return CodexAffinityLookup::None;
        }
        let key = (codex_thread_row_digest(raw_thread_id), scope.clone());
        let Some(entry) = self.rows.get_mut(&key) else {
            return CodexAffinityLookup::None;
        };
        if entry.is_expired(now_ms, self.idle_ttl_ms) {
            self.rows.remove(&key);
            return CodexAffinityLookup::Released {
                reason: CodexAffinityReleaseReason::Expired,
            };
        }
        let gen_live = if entry.account_id == MAIN_CODEX_ACCOUNT_ID {
            entry.generation == 0
        } else {
            live_generations
                .get(&entry.account_id)
                .is_some_and(|(gen_num, identity)| {
                    *gen_num == entry.generation
                        && match (&entry.identity_fence, identity) {
                            (Some(fence), Some(id)) => codex_thread_identity_fence(id) == *fence,
                            (None, _) => true,
                            (Some(_), None) => false,
                        }
                })
        };
        if !gen_live {
            self.rows.remove(&key);
            return CodexAffinityLookup::Released {
                reason: CodexAffinityReleaseReason::GenerationChanged,
            };
        }

        if bound_is_transiently_degraded {
            let hold_since = *entry.transient_hold_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(hold_since) > CODEX_TRANSIENT_AFFINITY_HOLD_MS {
                self.rows.remove(&key);
                return CodexAffinityLookup::Released {
                    reason: CodexAffinityReleaseReason::TransientHoldExpired,
                };
            }
            if let Some(detour) = detour_candidate.filter(|d| *d != entry.account_id) {
                entry.transient_detour_account_id = Some(detour.to_owned());
                entry.last_used_at_ms = now_ms;
                return CodexAffinityLookup::TransientBypass {
                    bound_account_id: entry.account_id.clone(),
                    detour_account_id: detour.to_owned(),
                };
            }
        } else {
            entry.transient_hold_since_ms = None;
            entry.transient_detour_account_id = None;
        }

        let needs_quota_reeval = entry.should_reevaluate_quota(now_ms);
        if needs_quota_reeval {
            entry.last_reeval_at_ms = now_ms;
        }
        entry.last_used_at_ms = now_ms;
        CodexAffinityLookup::Bound {
            account_id: entry.account_id.clone(),
            needs_quota_reeval,
        }
    }

    /// Token refresh preserves affinity: advances bound entries from `from_gen` to `from_gen + 1`
    /// only when the login identity matches.
    pub fn hand_off_generation(
        &mut self,
        account_id: &str,
        from_generation: u64,
        to_generation: u64,
        identity: Option<&str>,
    ) -> usize {
        if account_id == MAIN_CODEX_ACCOUNT_ID || to_generation != from_generation.saturating_add(1)
        {
            return 0;
        }
        let expected_fence = identity.map(codex_thread_identity_fence);
        let mut updated = 0;
        for entry in self.rows.values_mut() {
            if entry.account_id != account_id || entry.generation != from_generation {
                continue;
            }
            if entry.identity_fence.is_some() && entry.identity_fence != expected_fence {
                continue;
            }
            entry.generation = to_generation;
            updated += 1;
        }
        updated
    }

    /// New login clears all affinity bindings for `account_id`.
    pub fn clear_for_new_login(&mut self, account_id: &str) -> usize {
        let before = self.rows.len();
        self.rows.retain(|_, v| v.account_id != account_id);
        before - self.rows.len()
    }

    pub fn peek_entry(
        &self,
        raw_thread_id: &str,
        scope: &CodexThreadScope,
    ) -> Option<&CodexThreadAffinityEntry> {
        let key = (codex_thread_row_digest(raw_thread_id), scope.clone());
        self.rows.get(&key)
    }

    /// Persist hashed thread affinity snapshot (zero raw thread IDs, bounded to `max_file_bytes`).
    pub fn save_to_path(&self, path: &Path) -> io::Result<PathBuf> {
        let mut persist_rows: Vec<PersistedCodexRow> = self
            .rows
            .iter()
            .filter(|(k, e)| {
                is_lower_hex_64(&k.0)
                    && e.account_id != MAIN_CODEX_ACCOUNT_ID
                    && !e.account_id.is_empty()
                    && e.account_id.len() <= MAX_ACCOUNT_ID_LEN
                    && e.identity_fence.as_deref().is_some_and(is_lower_hex_64)
            })
            .map(|((thread_digest, scope), entry)| PersistedCodexRow {
                thread_digest: thread_digest.clone(),
                scope: scope.clone(),
                entry: entry.clone(),
            })
            .collect();
        persist_rows.sort_by(|a, b| {
            a.scope
                .is_model_detour()
                .cmp(&b.scope.is_model_detour())
                .then_with(|| b.entry.last_used_at_ms.cmp(&a.entry.last_used_at_ms))
                .then_with(|| a.thread_digest.cmp(&b.thread_digest))
        });
        let encoded = loop {
            let payload = PersistedCodexAffinityFile {
                version: 1,
                rows: persist_rows.clone(),
            };
            let bytes = serde_json::to_vec(&payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if bytes.len() <= self.max_file_bytes || persist_rows.is_empty() {
                break bytes;
            }
            persist_rows.pop();
        };
        atomic_write_private_file(path, &encoded)?;
        Ok(path.to_path_buf())
    }

    pub fn load_from_path(&mut self, path: &Path, now_ms: u64) -> io::Result<usize> {
        let bytes = match read_bounded_regular_file(path, self.max_file_bytes) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let parsed: PersistedCodexAffinityFile = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.version != 1 {
            return Ok(0);
        }
        self.rows.clear();
        for row in parsed.rows {
            if !is_lower_hex_64(&row.thread_digest)
                || !row
                    .entry
                    .identity_fence
                    .as_deref()
                    .is_some_and(is_lower_hex_64)
                || row.entry.account_id.is_empty()
                || row.entry.account_id.len() > MAX_ACCOUNT_ID_LEN
                || row.entry.account_id == MAIN_CODEX_ACCOUNT_ID
                || row
                    .entry
                    .transient_detour_account_id
                    .as_deref()
                    .is_some_and(|d| d.is_empty() || d.len() > MAX_ACCOUNT_ID_LEN)
                || row.entry.is_expired(now_ms, self.idle_ttl_ms)
                || row.entry.created_at_ms > now_ms
            {
                continue;
            }
            let key = (row.thread_digest, row.scope);
            let replace = self
                .rows
                .get(&key)
                .is_none_or(|prev| prev.last_used_at_ms < row.entry.last_used_at_ms);
            if replace {
                self.rows.insert(key, row.entry);
            }
        }
        self.evict_lru();
        Ok(self.rows.len())
    }

    fn prune_expired(&mut self, now_ms: u64) {
        self.rows
            .retain(|_, v| !v.is_expired(now_ms, self.idle_ttl_ms));
    }

    /// Evicts model-detour entries before base scopes, oldest `last_used_at_ms` first.
    fn evict_lru(&mut self) {
        while self.rows.len() > self.max_entries {
            let victim = self
                .rows
                .iter()
                .min_by(|((da, sa), va), ((db, sb), vb)| {
                    (!sa.is_model_detour())
                        .cmp(&(!sb.is_model_detour()))
                        .then_with(|| va.last_used_at_ms.cmp(&vb.last_used_at_ms))
                        .then_with(|| da.cmp(db))
                        .then_with(|| sa.cmp(sb))
                })
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    self.rows.remove(&k);
                }
                None => break,
            }
        }
    }
}
