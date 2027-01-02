use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::accounts_and_keys::atomic_io::{
    assert_not_symlink, ensure_private_dir, read_file_no_symlink, sha256_hex,
    write_file_atomic_private,
};
use crate::accounts_and_keys::key_store::{
    ApiKeyPoolEntry, ManagedProviderRow, is_inline_api_key, is_provider_api_key_paused,
    resolve_api_key_reference,
};
use crate::accounts_and_keys::keychain::KeychainBackend;
use crate::secret::SecretString;

pub const API_KEY_COOLDOWN_FILE: &str = "api-key-cooldowns.json";
pub const COOLDOWN_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_COOLDOWN_MS: i64 = 60_000;
pub const MAX_COOLDOWN_MS: i64 = 10 * 60_000;
pub const ANTHROPIC_BILLING_COOLDOWN_MS: i64 = 60 * 60_000;
pub const MAX_QUOTA_COOLDOWN_MS: i64 = 32 * 24 * 60 * 60 * 1_000;
pub const CONCURRENT_LIMIT_COOLDOWN_MS: i64 = 5_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CooldownRow {
    pub provider: String,
    pub key_id: String,
    pub generation: String,
    pub cooldown_until: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_spent_until: Option<i64>,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub all_epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CooldownFileDocument {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_reader: Option<u32>,
    #[serde(default)]
    pub rows: Vec<CooldownRow>,
    #[serde(default)]
    pub epochs: BTreeMap<String, u64>,
    #[serde(default)]
    pub all_epoch: u64,
}

impl Default for CooldownFileDocument {
    fn default() -> Self {
        Self {
            version: COOLDOWN_SCHEMA_VERSION,
            min_reader: None,
            rows: Vec::new(),
            epochs: BTreeMap::new(),
            all_epoch: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownEntry {
    pub generation: String,
    pub cooldown_until: i64,
    pub quota_spent_until: Option<i64>,
    pub persistable: bool,
    pub epoch: u64,
    pub all_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CooldownReason {
    RateLimit { retry_after_ms: Option<i64> },
    QuotaExhausted { reset_at_ms: Option<i64> },
    Unauthorized,
    AnthropicBilling,
    ConcurrentLimit { retry_after_ms: Option<i64> },
}

#[derive(Debug, Clone)]
pub struct SelectedApiKey {
    pub key_id: String,
    pub reference: String,
    pub secret: SecretString,
    pub generation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySelectionError {
    Paused,
    AllInCooldown { earliest_until_ms: i64 },
    NoUsableKey,
}

pub fn compute_cooldown_generation(provider: &str, key_id: &str, credential: &str) -> String {
    let mut payload = Vec::with_capacity(26 + provider.len() + key_id.len() + credential.len());
    payload.extend_from_slice(b"ocx-api-key-cooldown/v1\0");
    payload.extend_from_slice(provider.as_bytes());
    payload.push(0);
    payload.extend_from_slice(key_id.as_bytes());
    payload.push(0);
    payload.extend_from_slice(credential.as_bytes());
    sha256_hex(&payload)[..24].to_owned()
}

pub fn compute_cooldown_until(reason: CooldownReason, now_ms: i64) -> (i64, Option<i64>) {
    match reason {
        CooldownReason::RateLimit { retry_after_ms } => {
            let dur = retry_after_ms
                .unwrap_or(DEFAULT_COOLDOWN_MS)
                .clamp(1_000, MAX_COOLDOWN_MS);
            (now_ms.saturating_add(dur), None)
        }
        CooldownReason::QuotaExhausted { reset_at_ms } => {
            let dur = reset_at_ms
                .map(|target| target.saturating_sub(now_ms))
                .unwrap_or(DEFAULT_COOLDOWN_MS)
                .clamp(1_000, MAX_QUOTA_COOLDOWN_MS);
            let until = now_ms.saturating_add(dur);
            (until, Some(until))
        }
        CooldownReason::Unauthorized => (now_ms.saturating_add(MAX_COOLDOWN_MS), None),
        CooldownReason::AnthropicBilling => {
            let until = now_ms.saturating_add(ANTHROPIC_BILLING_COOLDOWN_MS);
            (until, Some(until))
        }
        CooldownReason::ConcurrentLimit { retry_after_ms } => {
            let dur = retry_after_ms
                .unwrap_or(CONCURRENT_LIMIT_COOLDOWN_MS)
                .clamp(1_000, MAX_COOLDOWN_MS);
            (now_ms.saturating_add(dur), None)
        }
    }
}

pub struct ApiKeyFailoverStore {
    file_path: PathBuf,
    entries: HashMap<(String, String), CooldownEntry>,
    epochs: BTreeMap<String, u64>,
    all_epoch: u64,
    pending_clear_providers: HashSet<String>,
    pending_clear_all: bool,
    rotation_cursors: HashMap<String, usize>,
    forward_format_locked: bool,
}

impl ApiKeyFailoverStore {
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self {
            file_path: config_dir.as_ref().join(API_KEY_COOLDOWN_FILE),
            entries: HashMap::new(),
            epochs: BTreeMap::new(),
            all_epoch: 0,
            pending_clear_providers: HashSet::new(),
            pending_clear_all: false,
            rotation_cursors: HashMap::new(),
            forward_format_locked: false,
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn is_forward_format_locked(&self) -> bool {
        self.forward_format_locked
    }

    fn read_disk_doc(&mut self) -> Result<Option<CooldownFileDocument>, String> {
        let Some(bytes) = read_file_no_symlink(&self.file_path)? else {
            return Ok(None);
        };
        let Ok(raw_val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return Ok(None);
        };
        let version = raw_val.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
        let min_reader = raw_val
            .get("minReader")
            .and_then(|v| v.as_u64())
            .unwrap_or(1);
        if version > u64::from(COOLDOWN_SCHEMA_VERSION)
            || min_reader > u64::from(COOLDOWN_SCHEMA_VERSION)
        {
            self.forward_format_locked = true;
            return Ok(None);
        }
        Ok(serde_json::from_value::<CooldownFileDocument>(raw_val).ok())
    }

    pub fn load_from_disk(&mut self, now_ms: i64) -> Result<(), String> {
        if let Some(doc) = self.read_disk_doc()? {
            self.adopt_disk_doc(doc, now_ms);
        }
        Ok(())
    }

    fn adopt_disk_doc(&mut self, doc: CooldownFileDocument, now_ms: i64) {
        if doc.all_epoch > self.all_epoch {
            self.all_epoch = doc.all_epoch;
            self.entries.retain(|_, v| v.all_epoch == self.all_epoch);
        }
        for (prov, ep) in doc.epochs {
            let local = self.epochs.get(&prov).copied().unwrap_or(0);
            if ep > local {
                self.epochs.insert(prov.clone(), ep);
                self.entries.retain(|(p, _), v| p != &prov || v.epoch == ep);
            }
        }
        for row in doc.rows {
            if row.cooldown_until <= now_ms {
                continue;
            }
            if row.all_epoch != self.all_epoch {
                continue;
            }
            let expected_ep = self.epochs.get(&row.provider).copied().unwrap_or(0);
            if row.epoch != expected_ep {
                continue;
            }
            let clamped_quota = row
                .quota_spent_until
                .filter(|&q| q > now_ms)
                .map(|q| q.min(row.cooldown_until));
            let key = (row.provider, row.key_id);
            match self.entries.get_mut(&key) {
                Some(existing) if existing.generation == row.generation => {
                    existing.cooldown_until = existing.cooldown_until.max(row.cooldown_until);
                    existing.quota_spent_until = match (existing.quota_spent_until, clamped_quota) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    existing.persistable = true;
                }
                _ => {
                    self.entries.insert(
                        key,
                        CooldownEntry {
                            generation: row.generation,
                            cooldown_until: row.cooldown_until,
                            quota_spent_until: clamped_quota,
                            persistable: true,
                            epoch: row.epoch,
                            all_epoch: row.all_epoch,
                        },
                    );
                }
            }
        }
    }

    pub fn set_cooldown(
        &mut self,
        provider: &str,
        key_id: &str,
        raw_reference: &str,
        credential: &str,
        reason: CooldownReason,
        now_ms: i64,
    ) -> i64 {
        let (until, quota_until) = compute_cooldown_until(reason, now_ms);
        let generation = compute_cooldown_generation(provider, key_id, credential);
        let persistable = is_inline_api_key(raw_reference);
        let ep = self.epochs.get(provider).copied().unwrap_or(0);
        let key = (provider.to_owned(), key_id.to_owned());
        match self.entries.get_mut(&key) {
            Some(existing) if existing.generation == generation => {
                existing.cooldown_until = existing.cooldown_until.max(until);
                existing.quota_spent_until = match (existing.quota_spent_until, quota_until) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                existing.persistable |= persistable;
                existing.epoch = ep;
                existing.all_epoch = self.all_epoch;
                existing.cooldown_until
            }
            _ => {
                self.entries.insert(
                    key,
                    CooldownEntry {
                        generation,
                        cooldown_until: until,
                        quota_spent_until: quota_until,
                        persistable,
                        epoch: ep,
                        all_epoch: self.all_epoch,
                    },
                );
                until
            }
        }
    }

    pub fn get_cooldown_until(
        &mut self,
        provider: &str,
        key_id: &str,
        generation: Option<&str>,
        now_ms: i64,
    ) -> Option<i64> {
        let key = (provider.to_owned(), key_id.to_owned());
        let entry = self.entries.get(&key)?;
        if entry.cooldown_until <= now_ms {
            self.entries.remove(&key);
            return None;
        }
        if let Some(expected_gen) = generation
            && entry.generation != expected_gen
        {
            return None;
        }
        Some(entry.cooldown_until)
    }

    pub fn is_in_cooldown(
        &mut self,
        provider: &str,
        key_id: &str,
        generation: &str,
        now_ms: i64,
    ) -> bool {
        self.get_cooldown_until(provider, key_id, Some(generation), now_ms)
            .is_some()
    }

    pub fn clear_provider(&mut self, provider: &str) {
        let next_ep = self.epochs.get(provider).copied().unwrap_or(0) + 1;
        self.epochs.insert(provider.to_owned(), next_ep);
        self.pending_clear_providers.insert(provider.to_owned());
        self.entries.retain(|(p, _), _| p != provider);
        self.rotation_cursors.remove(provider);
    }

    pub fn clear_all(&mut self) {
        self.all_epoch += 1;
        self.pending_clear_all = true;
        self.pending_clear_providers.clear();
        self.entries.clear();
        self.rotation_cursors.clear();
    }

    pub fn forget_rotation_cursor(&mut self, provider: &str) {
        self.rotation_cursors.remove(provider);
    }

    pub fn flush_to_disk(&mut self, now_ms: i64) -> Result<(), String> {
        if self.forward_format_locked {
            return Ok(());
        }
        let _lock = acquire_cooldown_flush_lock(&self.file_path)?;

        // Read disk state under lock and raise pending clear epochs above disk so concurrent
        // writers' rows are never resurrected after a local clear. Keep pending-clear flags
        // until the atomic disk write succeeds so retries never lose them.
        if let Some(doc) = self.read_disk_doc()? {
            if self.pending_clear_all {
                let raised = self.all_epoch.max(doc.all_epoch.saturating_add(1));
                self.all_epoch = raised;
                for entry in self.entries.values_mut() {
                    entry.all_epoch = raised;
                }
            }
            for prov in self.pending_clear_providers.clone() {
                let disk_ep = doc.epochs.get(&prov).copied().unwrap_or(0);
                let local_ep = self.epochs.get(&prov).copied().unwrap_or(0);
                let raised = local_ep.max(disk_ep.saturating_add(1));
                self.epochs.insert(prov.clone(), raised);
                for ((p, _), entry) in &mut self.entries {
                    if p == &prov {
                        entry.epoch = raised;
                    }
                }
            }
            self.adopt_disk_doc(doc, now_ms);
        }
        if self.forward_format_locked {
            return Ok(());
        }

        let mut rows: Vec<CooldownRow> = self
            .entries
            .iter()
            .filter(|(_, e)| e.persistable && e.cooldown_until > now_ms)
            .filter(|((prov, _), e)| {
                e.all_epoch == self.all_epoch
                    && e.epoch == self.epochs.get(prov).copied().unwrap_or(0)
            })
            .map(|((prov, key_id), e)| CooldownRow {
                provider: prov.clone(),
                key_id: key_id.clone(),
                generation: e.generation.clone(),
                cooldown_until: e.cooldown_until,
                quota_spent_until: e.quota_spent_until.filter(|&q| q > now_ms),
                epoch: e.epoch,
                all_epoch: e.all_epoch,
            })
            .collect();
        rows.sort_by(|a, b| {
            a.provider
                .cmp(&b.provider)
                .then_with(|| a.key_id.cmp(&b.key_id))
        });

        let doc = CooldownFileDocument {
            version: COOLDOWN_SCHEMA_VERSION,
            min_reader: None,
            rows,
            epochs: self.epochs.clone(),
            all_epoch: self.all_epoch,
        };
        let json = serde_json::to_vec_pretty(&doc).map_err(|e| format!("serialize failed: {e}"))?;
        write_file_atomic_private(&self.file_path, &json)?;
        self.pending_clear_all = false;
        self.pending_clear_providers.clear();
        Ok(())
    }

    pub fn select_provider_api_key(
        &mut self,
        provider_name: &str,
        provider: &ManagedProviderRow,
        env_snapshot: &HashMap<String, String>,
        keychain: &dyn KeychainBackend,
        now_ms: i64,
        rotate: bool,
    ) -> Result<SelectedApiKey, KeySelectionError> {
        if is_provider_api_key_paused(provider, None) {
            return Err(KeySelectionError::Paused);
        }

        let candidates: Vec<ApiKeyPoolEntry> = if provider.api_key_pool.is_empty() {
            match provider.api_key.as_deref() {
                Some(raw) if !raw.trim().is_empty() => vec![ApiKeyPoolEntry {
                    id: sha256_hex(raw.as_bytes())[..8].to_owned(),
                    key: raw.to_owned(),
                    label: None,
                    disabled: false,
                    pause_revision: None,
                    pause_details: None,
                }],
                _ => return Err(KeySelectionError::NoUsableKey),
            }
        } else {
            provider.api_key_pool.clone()
        };

        let n = candidates.len();
        let start_idx = if rotate {
            self.rotation_cursors
                .get(provider_name)
                .copied()
                .unwrap_or(0)
                % n
        } else if let Some(active) = provider.api_key.as_deref() {
            candidates
                .iter()
                .position(|e| e.key == active && !e.disabled)
                .unwrap_or(0)
        } else {
            0
        };

        let mut earliest_cooldown: Option<i64> = None;
        for offset in 0..n {
            let idx = (start_idx + offset) % n;
            let entry = &candidates[idx];
            if entry.disabled {
                continue;
            }
            let Some(secret) = resolve_api_key_reference(&entry.key, env_snapshot, keychain) else {
                continue;
            };
            let generation =
                compute_cooldown_generation(provider_name, &entry.id, secret.expose_secret());
            if let Some(until) =
                self.get_cooldown_until(provider_name, &entry.id, Some(&generation), now_ms)
            {
                earliest_cooldown = Some(earliest_cooldown.map_or(until, |e| e.min(until)));
                continue;
            }
            if rotate {
                self.rotation_cursors
                    .insert(provider_name.to_owned(), (idx + 1) % n);
            }
            return Ok(SelectedApiKey {
                key_id: entry.id.clone(),
                reference: entry.key.clone(),
                secret,
                generation,
            });
        }

        if let Some(earliest_until_ms) = earliest_cooldown {
            Err(KeySelectionError::AllInCooldown { earliest_until_ms })
        } else {
            Err(KeySelectionError::NoUsableKey)
        }
    }
}

fn acquire_cooldown_flush_lock(cooldown_path: &Path) -> Result<std::fs::File, String> {
    if let Some(parent) = cooldown_path.parent() {
        ensure_private_dir(parent)?;
    }
    let lock_path = cooldown_path.with_extension("lock");
    assert_not_symlink(&lock_path)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("open cooldown lock failed: {e}"))?;
    file.lock()
        .map_err(|e| format!("lock cooldown file failed: {e}"))?;
    Ok(file)
}
