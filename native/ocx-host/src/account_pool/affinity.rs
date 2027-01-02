//! Hashed session affinity stores for Generic OAuth (memory-only) and Anthropic (persisted JSON).
//!
//! ZERO raw session IDs ever reach disk. Mirrors `src/oauth/session-affinity-key.ts`,
//! `src/oauth/generic-session-affinity.ts`, and `src/oauth/anthropic-session-affinity-store.ts`.
//! ChatGPT / Codex thread affinity lives in [`super::affinity_codex`] and is re-exported here.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use super::affinity_codex::{
    CODEX_THREAD_AFFINITY_IDLE_TTL_MS, CODEX_THREAD_AFFINITY_MAX_ENTRIES,
    CODEX_THREAD_AFFINITY_REEVAL_INTERVAL_MS, CODEX_TRANSIENT_AFFINITY_HOLD_MS,
    CodexThreadAffinityEntry, CodexThreadAffinityStore, CodexThreadScope,
    codex_thread_identity_fence, codex_thread_row_digest,
};
use super::anthropic::AnthropicInstance;
pub use super::file_store::sha256_hex;
use super::file_store::{
    atomic_write_private_file, domain_digest, is_lower_hex_64, read_bounded_regular_file,
};

pub const AFFINITY_IDLE_TTL_MS: u64 = 24 * 60 * 60_000;
pub const MAX_GENERIC_AFFINITY_ENTRIES: usize = 2_000;
pub const MAX_ANTHROPIC_AFFINITY_ENTRIES: usize = 2_000;
pub const MAX_ANTHROPIC_AFFINITY_FILE_BYTES: usize = 1_048_576;
const MAX_ACCOUNT_ID_LEN: usize = 512;

/// Shared conversation identity precedence (`src/oauth/session-affinity-key.ts`).
pub fn oauth_session_key_from_parts(
    client_thread_id: Option<&str>,
    session_id_header: Option<&str>,
    thread_id_header: Option<&str>,
    prompt_cache_key: Option<&str>,
    prompt_cache_key_is_shared_cohort: bool,
) -> Option<String> {
    let preferred = [client_thread_id, session_id_header, thread_id_header]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());
    if let Some(value) = preferred {
        return Some(if value.len() <= 128 {
            value.to_owned()
        } else {
            sha256_hex(value.as_bytes())
        });
    }
    if prompt_cache_key_is_shared_cohort {
        return None;
    }
    let cache = prompt_cache_key.map(str::trim).filter(|s| !s.is_empty())?;
    Some(if cache.len() <= 128 {
        cache.to_owned()
    } else {
        sha256_hex(cache.as_bytes())
    })
}

/// Exact match with `anthropicAffinityDigest` in `src/oauth/anthropic-session-affinity-store.ts`.
pub fn anthropic_affinity_digest(instance: AnthropicInstance, normalized_key: &str) -> String {
    if normalized_key.is_empty() {
        return String::new();
    }
    domain_digest(
        &format!(
            "opencodex/anthropic-affinity/session/v1/{}",
            instance.as_str()
        ),
        normalized_key,
    )
}

/// Exact match with `anthropicAffinityPath` in `src/oauth/anthropic-session-affinity-store.ts`.
pub fn anthropic_affinity_path(home: &Path, instance: AnthropicInstance) -> PathBuf {
    let id_hash = domain_digest(
        "opencodex/anthropic-affinity/instance/v1",
        instance.as_str(),
    );
    home.join(format!("anthropic-affinity-{id_hash}.json"))
}

/// Exact match with `loginFence` digest in `src/oauth/anthropic-session-affinity-store.ts`.
pub fn anthropic_login_fence(login_id: &str) -> String {
    domain_digest("opencodex/anthropic-affinity/login/v1", login_id)
}

/// In-memory-only Generic OAuth session affinity store (24h TTL, 2,000 entries, LRU eviction).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericAffinityEntry {
    pub account_id: String,
    pub last_used_at_ms: u64,
    pub login_fence: String,
    pub selection_revision: u64,
}

#[derive(Debug, Default)]
pub struct GenericSessionAffinityStore {
    entries: HashMap<String, GenericAffinityEntry>,
    max_entries: usize,
    idle_ttl_ms: u64,
}

impl GenericSessionAffinityStore {
    pub fn new() -> Self {
        Self::with_limits(MAX_GENERIC_AFFINITY_ENTRIES, AFFINITY_IDLE_TTL_MS)
    }

    pub fn with_limits(max_entries: usize, idle_ttl_ms: u64) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries: max_entries.max(1),
            idle_ttl_ms,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn key(provider: &str, raw_session: &str, family: Option<&str>) -> String {
        let digest = sha256_hex(raw_session.as_bytes());
        match family.filter(|f| !f.is_empty()) {
            Some(f) => format!("{provider}\0session:{f}:{digest}"),
            None => format!("{provider}\0session:{digest}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bind(
        &mut self,
        provider: &str,
        raw_session: &str,
        family: Option<&str>,
        account_id: impl Into<String>,
        login_id: &str,
        selection_revision: u64,
        now_ms: u64,
    ) {
        if raw_session.trim().is_empty() {
            return;
        }
        self.prune_expired(now_ms);
        let entry = GenericAffinityEntry {
            account_id: account_id.into(),
            last_used_at_ms: now_ms,
            login_fence: domain_digest("opencodex/generic-affinity/login/v1", login_id),
            selection_revision,
        };
        let scoped_key = Self::key(provider, raw_session, family);
        self.entries.insert(scoped_key, entry.clone());
        if family.is_some() {
            let base_key = Self::key(provider, raw_session, None);
            self.entries.insert(base_key, entry);
        }
        self.evict_lru();
    }

    /// Look up affinity; token refresh preserves `login_id` (hit), while new login or
    /// selection revision change invalidates the entry.
    pub fn get(
        &mut self,
        provider: &str,
        raw_session: &str,
        family: Option<&str>,
        expected_login_ids: &BTreeMap<String, String>,
        current_selection_revision: u64,
        now_ms: u64,
    ) -> Option<String> {
        if raw_session.trim().is_empty() {
            return None;
        }
        let scoped_key = Self::key(provider, raw_session, family);
        if let Some(id) = self.read_key(
            &scoped_key,
            expected_login_ids,
            current_selection_revision,
            now_ms,
        ) {
            return Some(id);
        }
        if family.is_some() {
            let base_key = Self::key(provider, raw_session, None);
            return self.read_key(
                &base_key,
                expected_login_ids,
                current_selection_revision,
                now_ms,
            );
        }
        None
    }

    fn read_key(
        &mut self,
        key: &str,
        expected_login_ids: &BTreeMap<String, String>,
        current_selection_revision: u64,
        now_ms: u64,
    ) -> Option<String> {
        let valid = self.entries.get(key).is_some_and(|e| {
            let expected_fence = expected_login_ids
                .get(&e.account_id)
                .map(|lid| domain_digest("opencodex/generic-affinity/login/v1", lid));
            e.selection_revision == current_selection_revision
                && now_ms >= e.last_used_at_ms
                && now_ms.saturating_sub(e.last_used_at_ms) < self.idle_ttl_ms
                && expected_fence.as_deref() == Some(e.login_fence.as_str())
        });
        if !valid {
            self.entries.remove(key);
            return None;
        }
        let entry = self.entries.get_mut(key)?;
        entry.last_used_at_ms = now_ms;
        Some(entry.account_id.clone())
    }

    pub fn clear_for_account(&mut self, provider: &str, account_id: &str) {
        let prefix = format!("{provider}\0");
        self.entries
            .retain(|k, v| !(k.starts_with(&prefix) && v.account_id == account_id));
    }

    pub fn clear_provider(&mut self, provider: &str) {
        let prefix = format!("{provider}\0");
        self.entries.retain(|k, _| !k.starts_with(&prefix));
    }

    fn prune_expired(&mut self, now_ms: u64) {
        self.entries.retain(|_, v| {
            now_ms >= v.last_used_at_ms
                && now_ms.saturating_sub(v.last_used_at_ms) < self.idle_ttl_ms
        });
    }

    fn evict_lru(&mut self) {
        while self.entries.len() > self.max_entries {
            let oldest = self
                .entries
                .iter()
                .min_by(|(ka, va), (kb, vb)| {
                    va.last_used_at_ms
                        .cmp(&vb.last_used_at_ms)
                        .then_with(|| ka.cmp(kb))
                })
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.entries.remove(&k);
                }
                None => break,
            }
        }
    }
}

/// Persisted Anthropic session affinity entry matching `AnthropicSessionAffinityStore` JSON schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAnthropicAffinityEntry {
    pub session_digest: String,
    pub account_id: String,
    pub last_used_at: u64,
    pub login_fence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedAnthropicAffinityFile {
    version: u32,
    entries: Vec<PersistedAnthropicAffinityEntry>,
}

/// Anthropic session affinity store (24h TTL, 2,000 entries, 1 MiB file cap, persisted JSON).
/// Only SHA-256 session digests and login fences ever reach disk — zero raw session IDs.
#[derive(Debug)]
pub struct AnthropicAffinityStore {
    instance: AnthropicInstance,
    entries: BTreeMap<String, PersistedAnthropicAffinityEntry>,
    max_entries: usize,
    idle_ttl_ms: u64,
    max_file_bytes: usize,
}

impl AnthropicAffinityStore {
    pub fn new(instance: AnthropicInstance) -> Self {
        Self::with_limits(
            instance,
            MAX_ANTHROPIC_AFFINITY_ENTRIES,
            AFFINITY_IDLE_TTL_MS,
            MAX_ANTHROPIC_AFFINITY_FILE_BYTES,
        )
    }

    pub fn with_limits(
        instance: AnthropicInstance,
        max_entries: usize,
        idle_ttl_ms: u64,
        max_file_bytes: usize,
    ) -> Self {
        Self {
            instance,
            entries: BTreeMap::new(),
            max_entries: max_entries.max(1),
            idle_ttl_ms,
            max_file_bytes,
        }
    }

    pub fn instance(&self) -> AnthropicInstance {
        self.instance
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn digest_for(&self, normalized_session_key: &str) -> String {
        anthropic_affinity_digest(self.instance, normalized_session_key)
    }

    pub fn file_path(&self, home: &Path) -> PathBuf {
        anthropic_affinity_path(home, self.instance)
    }

    pub fn bind(
        &mut self,
        normalized_session_key: &str,
        account_id: impl Into<String>,
        login_id: &str,
        now_ms: u64,
    ) -> bool {
        let session_digest = self.digest_for(normalized_session_key);
        let account_id = account_id.into();
        if !is_lower_hex_64(&session_digest)
            || account_id.is_empty()
            || account_id.len() > MAX_ACCOUNT_ID_LEN
            || login_id.trim().is_empty()
        {
            return false;
        }
        let login_fence = anthropic_login_fence(login_id);
        self.entries.insert(
            session_digest.clone(),
            PersistedAnthropicAffinityEntry {
                session_digest,
                account_id,
                last_used_at: now_ms,
                login_fence,
            },
        );
        self.trim_lru();
        true
    }

    /// Look up by normalized session key. Preserves affinity across token refreshes (same
    /// `login_id`), clears affinity on new login (different `login_id`) or TTL expiry.
    pub fn get(
        &mut self,
        normalized_session_key: &str,
        live_login_ids: &BTreeMap<String, String>,
        now_ms: u64,
    ) -> Option<String> {
        let digest = self.digest_for(normalized_session_key);
        if !is_lower_hex_64(&digest) {
            return None;
        }
        let valid = self.entries.get(&digest).is_some_and(|row| {
            let expected = live_login_ids
                .get(&row.account_id)
                .map(|lid| anthropic_login_fence(lid));
            now_ms >= row.last_used_at
                && now_ms.saturating_sub(row.last_used_at) <= self.idle_ttl_ms
                && expected.as_deref() == Some(row.login_fence.as_str())
        });
        if !valid {
            self.entries.remove(&digest);
            return None;
        }
        let row = self.entries.get_mut(&digest)?;
        row.last_used_at = now_ms;
        Some(row.account_id.clone())
    }

    pub fn invalidate_against(
        &mut self,
        live_login_ids: &BTreeMap<String, String>,
        now_ms: u64,
    ) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, row| {
            let expected = live_login_ids
                .get(&row.account_id)
                .map(|lid| anthropic_login_fence(lid));
            row.last_used_at <= now_ms
                && now_ms.saturating_sub(row.last_used_at) <= self.idle_ttl_ms
                && expected.as_deref() == Some(row.login_fence.as_str())
        });
        before - self.entries.len()
    }

    pub fn clear_for_account(&mut self, account_id: &str) {
        self.entries.retain(|_, row| row.account_id != account_id);
    }

    /// Load persisted snapshot from `home` honoring the 1 MiB file cap, rejecting symlinks,
    /// validating SHA-256 digests and login fences, and enforcing TTL + LRU cap.
    pub fn load_from_home(
        &mut self,
        home: &Path,
        live_login_ids: &BTreeMap<String, String>,
        now_ms: u64,
    ) -> io::Result<usize> {
        let path = self.file_path(home);
        let bytes = match read_bounded_regular_file(&path, self.max_file_bytes) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let parsed: PersistedAnthropicAffinityFile = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.version != 1 {
            return Ok(0);
        }
        self.entries.clear();
        for row in parsed.entries {
            if !is_lower_hex_64(&row.session_digest)
                || !is_lower_hex_64(&row.login_fence)
                || row.account_id.is_empty()
                || row.account_id.len() > MAX_ACCOUNT_ID_LEN
                || row.last_used_at > now_ms
                || now_ms.saturating_sub(row.last_used_at) > self.idle_ttl_ms
            {
                continue;
            }
            let expected_fence = live_login_ids
                .get(&row.account_id)
                .map(|lid| anthropic_login_fence(lid));
            if expected_fence.as_deref() != Some(row.login_fence.as_str()) {
                continue;
            }
            let replace = self
                .entries
                .get(&row.session_digest)
                .is_none_or(|prev| prev.last_used_at < row.last_used_at);
            if replace {
                self.entries.insert(row.session_digest.clone(), row);
            }
        }
        self.trim_lru();
        Ok(self.entries.len())
    }

    /// Persist snapshot atomically in TS-compatible JSON format within the 1 MiB file cap.
    pub fn save_to_home(&mut self, home: &Path) -> io::Result<PathBuf> {
        self.trim_lru();
        let path = self.file_path(home);
        let bytes = loop {
            let payload = PersistedAnthropicAffinityFile {
                version: 1,
                entries: self.entries.values().cloned().collect(),
            };
            let encoded = serde_json::to_vec(&payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if encoded.len() <= self.max_file_bytes || self.entries.is_empty() {
                break encoded;
            }
            self.evict_one_oldest();
        };
        atomic_write_private_file(&path, &bytes)?;
        Ok(path)
    }

    fn trim_lru(&mut self) {
        while self.entries.len() > self.max_entries {
            if !self.evict_one_oldest() {
                break;
            }
        }
    }

    fn evict_one_oldest(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .min_by(|(ka, va), (kb, vb)| {
                va.last_used_at
                    .cmp(&vb.last_used_at)
                    .then_with(|| ka.cmp(kb))
            })
            .map(|(k, _)| k.clone());
        match oldest {
            Some(key) => {
                self.entries.remove(&key);
                true
            }
            None => false,
        }
    }
}
