use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::accounts_and_keys::atomic_io::{
    assert_not_symlink, ensure_private_dir, read_file_no_symlink, sha256_hex,
};
use crate::secret::SecretString;

#[derive(Debug, Clone)]
pub struct StoredAccountCredential {
    pub account_id: String,
    pub email: Option<String>,
    pub alias: Option<String>,
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshCommitError {
    NotFound,
    TombstonedDuringRefresh { tombstone_generation: u64 },
    GenerationMismatch { expected: u64, current: u64 },
    WalError(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum WalRecord {
    Put {
        account_id: String,
        email: Option<String>,
        alias: Option<String>,
        access_token_hash: String,
        generation: u64,
        at_ms: i64,
    },
    Refresh {
        account_id: String,
        expected_generation: u64,
        new_generation: u64,
        access_token_hash: String,
        at_ms: i64,
    },
    Tombstone {
        account_id: String,
        generation: u64,
        deleted_at_ms: i64,
    },
}

/// Durable account store with logout-during-refresh tombstone WAL so WAL recovery never
/// resurrects logged-out accounts.
#[derive(Default)]
pub struct AccountTombstoneWal {
    live: BTreeMap<String, StoredAccountCredential>,
    tombstones: BTreeMap<String, (u64, i64)>,
}

impl AccountTombstoneWal {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_explicit_login(
        &mut self,
        wal_path: &Path,
        account_id: &str,
        email: Option<String>,
        alias: Option<String>,
        access_token: SecretString,
        refresh_token: Option<SecretString>,
        now_ms: i64,
    ) -> Result<u64, String> {
        let prev_gen = self
            .live
            .get(account_id)
            .map(|r| r.generation)
            .or_else(|| self.tombstones.get(account_id).map(|(g, _)| *g))
            .unwrap_or(0);
        let next_gen = prev_gen + 1;
        let rec = WalRecord::Put {
            account_id: account_id.to_owned(),
            email: email.clone(),
            alias: alias.clone(),
            access_token_hash: sha256_hex(access_token.expose_secret().as_bytes())[..16].to_owned(),
            generation: next_gen,
            at_ms: now_ms,
        };
        append_wal_record(wal_path, &rec)?;
        self.tombstones.remove(account_id);
        self.live.insert(
            account_id.to_owned(),
            StoredAccountCredential {
                account_id: account_id.to_owned(),
                email,
                alias,
                access_token,
                refresh_token,
                generation: next_gen,
            },
        );
        Ok(next_gen)
    }

    pub fn tombstone_account(
        &mut self,
        wal_path: &Path,
        account_id: &str,
        now_ms: i64,
    ) -> Result<u64, String> {
        let prev_gen = self
            .live
            .get(account_id)
            .map(|r| r.generation)
            .or_else(|| self.tombstones.get(account_id).map(|(g, _)| *g))
            .unwrap_or(0);
        let next_gen = prev_gen + 1;
        let rec = WalRecord::Tombstone {
            account_id: account_id.to_owned(),
            generation: next_gen,
            deleted_at_ms: now_ms,
        };
        append_wal_record(wal_path, &rec)?;
        self.live.remove(account_id);
        self.tombstones
            .insert(account_id.to_owned(), (next_gen, now_ms));
        Ok(next_gen)
    }

    pub fn commit_refresh(
        &mut self,
        wal_path: &Path,
        account_id: &str,
        expected_generation: u64,
        new_access_token: SecretString,
        new_refresh_token: Option<SecretString>,
        now_ms: i64,
    ) -> Result<u64, RefreshCommitError> {
        if let Some(&(tomb_gen, _)) = self.tombstones.get(account_id) {
            return Err(RefreshCommitError::TombstonedDuringRefresh {
                tombstone_generation: tomb_gen,
            });
        }
        let Some(existing) = self.live.get(account_id) else {
            return Err(RefreshCommitError::NotFound);
        };
        if existing.generation != expected_generation {
            return Err(RefreshCommitError::GenerationMismatch {
                expected: expected_generation,
                current: existing.generation,
            });
        }
        let next_gen = existing.generation + 1;
        let rec = WalRecord::Refresh {
            account_id: account_id.to_owned(),
            expected_generation,
            new_generation: next_gen,
            access_token_hash: sha256_hex(new_access_token.expose_secret().as_bytes())[..16]
                .to_owned(),
            at_ms: now_ms,
        };
        append_wal_record(wal_path, &rec).map_err(RefreshCommitError::WalError)?;
        if let Some(entry) = self.live.get_mut(account_id) {
            entry.access_token = new_access_token;
            if let Some(rt) = new_refresh_token {
                entry.refresh_token = Some(rt);
            }
            entry.generation = next_gen;
        }
        Ok(next_gen)
    }

    pub fn recover_from_wal(wal_path: &Path) -> Result<Self, String> {
        let mut store = Self::new();
        let Some(bytes) = read_file_no_symlink(wal_path)? else {
            return Ok(store);
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<WalRecord>(trimmed) else {
                continue;
            };
            match rec {
                WalRecord::Put {
                    account_id,
                    email,
                    alias,
                    generation,
                    ..
                } => {
                    if let Some(&(tomb_gen, _)) = store.tombstones.get(&account_id)
                        && generation <= tomb_gen
                    {
                        continue;
                    }
                    if let Some(existing) = store.live.get(&account_id)
                        && generation <= existing.generation
                    {
                        continue;
                    }
                    store.tombstones.remove(&account_id);
                    store.live.insert(
                        account_id.clone(),
                        StoredAccountCredential {
                            account_id,
                            email,
                            alias,
                            access_token: SecretString::new(""),
                            refresh_token: None,
                            generation,
                        },
                    );
                }
                WalRecord::Refresh {
                    account_id,
                    expected_generation,
                    new_generation,
                    ..
                } => {
                    if store.tombstones.contains_key(&account_id)
                        || new_generation <= expected_generation
                    {
                        continue;
                    }
                    if let Some(entry) = store.live.get_mut(&account_id)
                        && entry.generation == expected_generation
                    {
                        entry.generation = new_generation;
                    }
                }
                WalRecord::Tombstone {
                    account_id,
                    generation,
                    deleted_at_ms,
                } => {
                    let prior_live = store
                        .live
                        .get(&account_id)
                        .map(|r| r.generation)
                        .unwrap_or(0);
                    let prior_tomb = store
                        .tombstones
                        .get(&account_id)
                        .map(|(g, _)| *g)
                        .unwrap_or(0);
                    if generation >= prior_live && generation >= prior_tomb {
                        store.live.remove(&account_id);
                        store
                            .tombstones
                            .insert(account_id, (generation, deleted_at_ms));
                    }
                }
            }
        }
        Ok(store)
    }

    pub fn is_live(&self, account_id: &str) -> bool {
        self.live.contains_key(account_id)
    }

    pub fn is_tombstoned(&self, account_id: &str) -> bool {
        self.tombstones.contains_key(account_id)
    }

    pub fn live_generation(&self, account_id: &str) -> Option<u64> {
        self.live.get(account_id).map(|r| r.generation)
    }
}

fn append_wal_record(wal_path: &Path, rec: &WalRecord) -> Result<(), String> {
    if let Some(parent) = wal_path.parent() {
        ensure_private_dir(parent)?;
    }
    assert_not_symlink(wal_path)?;
    let mut line = serde_json::to_string(rec).map_err(|e| format!("serialize wal: {e}"))?;
    line.push('\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(wal_path)
        .map_err(|e| format!("open wal failed: {e}"))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("write wal failed: {e}"))?;
    file.sync_all().map_err(|e| format!("sync wal failed: {e}"))
}
