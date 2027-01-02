//! Fail-closed OCP1 write-ahead log (`GrantWalStore`) and durable retired-grant ledger
//! enforcing zero retransmission both in-process and across crashes/restarts.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::secret::{REDACTED, SecretString};
use crate::security::write_secret_file_atomic;

use super::{RotatedTokenNotice, credential_grant_hash};

const RETIRED_FILENAME: &str = "retired.json";

/// Validate a 64-char lowercase hex SHA-256 grant digest (prevents path traversal).
pub fn is_valid_grant_hash(grant: &str) -> bool {
    grant.len() == 64
        && grant
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone)]
pub enum GrantWalRecord {
    Dispatched {
        attempt_id: String,
        started_at_ms: u64,
    },
    Rotated {
        attempt_id: String,
        next_refresh: SecretString,
        needs_login: bool,
        unverified: bool,
    },
    Unknown {
        attempt_id: String,
    },
    BlockedOnDisk,
}

impl fmt::Debug for GrantWalRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dispatched {
                attempt_id,
                started_at_ms,
            } => f
                .debug_struct("Dispatched")
                .field("attempt_id", attempt_id)
                .field("started_at_ms", started_at_ms)
                .finish(),
            Self::Rotated {
                attempt_id,
                needs_login,
                unverified,
                ..
            } => f
                .debug_struct("Rotated")
                .field("attempt_id", attempt_id)
                .field("next_refresh", &REDACTED)
                .field("needs_login", needs_login)
                .field("unverified", unverified)
                .finish(),
            Self::Unknown { attempt_id } => f
                .debug_struct("Unknown")
                .field("attempt_id", attempt_id)
                .finish(),
            Self::BlockedOnDisk => f.write_str("BlockedOnDisk"),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct DiskWalEntry {
    v: u8,
    state: String,
    attempt_id: String,
    issuer: String,
    base_grant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_grant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_refresh: Option<String>,
    #[serde(default)]
    needs_login: bool,
    #[serde(default)]
    unverified: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct DiskRetiredLedger {
    v: u8,
    retired: Vec<String>,
    successors: HashMap<String, String>,
}

#[derive(Default)]
struct WalInner {
    records: HashMap<String, GrantWalRecord>,
    retired: HashSet<String>,
    successors: HashMap<String, String>,
    cleanup_pending_not_sent: HashSet<String>,
    disk_blocked: bool,
}

/// Fail-closed write-ahead log and durable retirement ledger enforcing zero retransmission
/// both within a process and across crashes/restarts.
pub struct GrantWalStore {
    inner: Mutex<WalInner>,
    wal_dir: Option<PathBuf>,
}

impl Default for GrantWalStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl GrantWalStore {
    pub fn in_memory() -> Self {
        Self {
            inner: Mutex::new(WalInner::default()),
            wal_dir: None,
        }
    }

    /// Open a disk-backed WAL directory, eagerly loading all persisted WAL entries
    /// and retired grants. Fails closed on corrupt/unreadable/symlinked/newer-version files.
    pub fn with_disk_dir(dir: PathBuf) -> Self {
        let mut inner = WalInner::default();
        load_disk_wal_dir(&dir, &mut inner);
        Self {
            inner: Mutex::new(inner),
            wal_dir: Some(dir),
        }
    }

    pub fn is_retired(&self, grant: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.retired.contains(grant)
    }

    pub fn record_of(&self, grant: &str) -> Option<GrantWalRecord> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.records.get(grant).cloned()
    }

    pub fn successor_of(&self, grant: &str) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.successors.get(grant).cloned()
    }

    /// Return a recoverable rotated token waiting in WAL for `grant`, if any.
    pub fn pending_rotated(&self, grant: &str) -> Option<RotatedTokenNotice> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.records.get(grant) {
            Some(GrantWalRecord::Rotated {
                next_refresh,
                needs_login,
                unverified,
                ..
            }) => Some(RotatedTokenNotice {
                refresh_token: next_refresh.clone(),
                needs_login: *needs_login,
                unverified: *unverified,
            }),
            _ => None,
        }
    }

    /// Atomically claim a grant as `Dispatched` BEFORE sending any byte over the wire.
    /// Fails closed if the grant hash is invalid, already retired, or already exists on disk.
    pub fn begin_dispatch(
        &self,
        issuer: &str,
        grant: &str,
        attempt_id: String,
        started_at_ms: u64,
    ) -> Result<(), &'static str> {
        if !is_valid_grant_hash(grant) {
            return Err("invalid credential grant hash");
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.disk_blocked {
            return Err("WAL retired ledger unreadable; refusing dispatch");
        }
        if guard.cleanup_pending_not_sent.contains(grant) {
            self.remove_disk_entry(grant)
                .map_err(|_| "pending unsent WAL cleanup failed")?;
            guard.cleanup_pending_not_sent.remove(grant);
            guard.records.remove(grant);
        }
        if guard.retired.contains(grant) {
            return Err("refresh grant already retired");
        }
        if let Some(existing) = guard.records.get(grant) {
            return Err(match existing {
                GrantWalRecord::Dispatched { .. } => "refresh grant already dispatched",
                GrantWalRecord::Rotated { .. } => "refresh grant already rotated",
                GrantWalRecord::Unknown { .. } => "refresh grant outcome unknown",
                GrantWalRecord::BlockedOnDisk => "refresh grant WAL record unreadable on disk",
            });
        }
        let entry = DiskWalEntry {
            v: 1,
            state: "dispatched".to_owned(),
            attempt_id: attempt_id.clone(),
            issuer: issuer.to_owned(),
            base_grant: grant.to_owned(),
            next_grant: None,
            next_refresh: None,
            needs_login: false,
            unverified: false,
        };
        self.create_exclusive_disk_entry(grant, &entry)?;
        guard.records.insert(
            grant.to_owned(),
            GrantWalRecord::Dispatched {
                attempt_id,
                started_at_ms,
            },
        );
        Ok(())
    }

    pub fn record_rotated(
        &self,
        issuer: &str,
        base_grant: &str,
        attempt_id: &str,
        notice: RotatedTokenNotice,
    ) -> Result<String, &'static str> {
        if !is_valid_grant_hash(base_grant) {
            return Err("invalid credential grant hash");
        }
        let next_grant = credential_grant_hash(issuer, &notice.refresh_token);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = DiskWalEntry {
            v: 1,
            state: "rotated".to_owned(),
            attempt_id: attempt_id.to_owned(),
            issuer: issuer.to_owned(),
            base_grant: base_grant.to_owned(),
            next_grant: Some(next_grant.clone()),
            next_refresh: Some(notice.refresh_token.expose_secret().to_owned()),
            needs_login: notice.needs_login,
            unverified: notice.unverified,
        };
        self.replace_disk_entry(base_grant, &entry)?;
        guard.records.insert(
            base_grant.to_owned(),
            GrantWalRecord::Rotated {
                attempt_id: attempt_id.to_owned(),
                next_refresh: notice.refresh_token,
                needs_login: notice.needs_login,
                unverified: notice.unverified,
            },
        );
        if next_grant != base_grant {
            guard.retired.insert(base_grant.to_owned());
            guard
                .successors
                .insert(base_grant.to_owned(), next_grant.clone());
            self.persist_retired_ledger(&guard)?;
        }
        Ok(next_grant)
    }

    pub fn mark_unknown_and_retire(&self, issuer: &str, grant: &str, attempt_id: &str) {
        if !is_valid_grant_hash(grant) {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            guard.records.get(grant),
            Some(GrantWalRecord::Rotated { .. })
        ) {
            guard.retired.insert(grant.to_owned());
            let _ = self.persist_retired_ledger(&guard);
            return;
        }
        let entry = DiskWalEntry {
            v: 1,
            state: "unknown".to_owned(),
            attempt_id: attempt_id.to_owned(),
            issuer: issuer.to_owned(),
            base_grant: grant.to_owned(),
            next_grant: None,
            next_refresh: None,
            needs_login: false,
            unverified: false,
        };
        let _ = self.replace_disk_entry(grant, &entry);
        guard.records.insert(
            grant.to_owned(),
            GrantWalRecord::Unknown {
                attempt_id: attempt_id.to_owned(),
            },
        );
        guard.retired.insert(grant.to_owned());
        let _ = self.persist_retired_ledger(&guard);
    }

    pub fn retire_grant(&self, grant: &str, successor: Option<String>) -> Result<(), &'static str> {
        if !is_valid_grant_hash(grant) {
            return Err("invalid credential grant hash");
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.retired.insert(grant.to_owned());
        if let Some(next) = successor
            && is_valid_grant_hash(&next)
        {
            guard.successors.insert(grant.to_owned(), next);
        }
        self.persist_retired_ledger(&guard)
    }

    pub fn delete_record(&self, grant: &str) -> Result<(), &'static str> {
        if !is_valid_grant_hash(grant) {
            return Err("invalid credential grant hash");
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.remove_disk_entry(grant)?;
        guard.records.remove(grant);
        guard.cleanup_pending_not_sent.remove(grant);
        Ok(())
    }

    /// Delete the WAL record for a proven-unsent or retryable refusal; if unlinking fails,
    /// keep the record blocked and mark it cleanup-pending so the next dispatch retries unlink.
    pub fn delete_unsent_record(&self, grant: &str) -> Result<(), &'static str> {
        if !is_valid_grant_hash(grant) {
            return Err("invalid credential grant hash");
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match self.remove_disk_entry(grant) {
            Ok(()) => {
                guard.records.remove(grant);
                guard.cleanup_pending_not_sent.remove(grant);
                Ok(())
            }
            Err(err) => {
                guard.cleanup_pending_not_sent.insert(grant.to_owned());
                Err(err)
            }
        }
    }

    fn remove_disk_entry(&self, grant: &str) -> Result<(), &'static str> {
        let Some(dir) = &self.wal_dir else {
            return Ok(());
        };
        match fs::remove_file(dir.join(format!("{grant}.json"))) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("failed to remove WAL record from disk"),
        }
    }

    fn create_exclusive_disk_entry(
        &self,
        grant: &str,
        entry: &DiskWalEntry,
    ) -> Result<(), &'static str> {
        let Some(dir) = &self.wal_dir else {
            return Ok(());
        };
        fs::create_dir_all(dir).map_err(|_| "failed to create WAL directory")?;
        let target = dir.join(format!("{grant}.json"));
        match fs::symlink_metadata(&target) {
            Ok(_) => return Err("refresh grant WAL record already exists on disk"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("refresh grant WAL record unreadable on disk"),
        }
        let body = serde_json::to_string(entry).map_err(|_| "failed to serialize WAL entry")?;
        let bytes = format!("{body}\n");
        let mut file = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&target)
            }
            #[cfg(not(unix))]
            {
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&target)
            }
        }
        .map_err(|_| "refresh grant WAL record already exists or could not be created")?;

        if file.write_all(bytes.as_bytes()).is_err() || file.sync_all().is_err() {
            drop(file);
            let _ = fs::remove_file(&target);
            return Err("failed to durably write initial WAL entry");
        }
        Ok(())
    }

    fn replace_disk_entry(&self, grant: &str, entry: &DiskWalEntry) -> Result<(), &'static str> {
        let Some(dir) = &self.wal_dir else {
            return Ok(());
        };
        fs::create_dir_all(dir).map_err(|_| "failed to create WAL directory")?;
        let body = serde_json::to_string(entry).map_err(|_| "failed to serialize WAL entry")?;
        let target = dir.join(format!("{grant}.json"));
        write_secret_file_atomic(dir, &target, &(body + "\n"))
            .map_err(|_| "failed to durably persist WAL entry")
    }

    fn persist_retired_ledger(&self, guard: &WalInner) -> Result<(), &'static str> {
        let Some(dir) = &self.wal_dir else {
            return Ok(());
        };
        fs::create_dir_all(dir).map_err(|_| "failed to create WAL directory")?;
        let mut retired: Vec<String> = guard.retired.iter().cloned().collect();
        retired.sort();
        let ledger = DiskRetiredLedger {
            v: 1,
            retired,
            successors: guard.successors.clone(),
        };
        let body =
            serde_json::to_string(&ledger).map_err(|_| "failed to serialize retired ledger")?;
        let target = dir.join(RETIRED_FILENAME);
        write_secret_file_atomic(dir, &target, &(body + "\n"))
            .map_err(|_| "failed to durably persist retired ledger")
    }
}

fn load_disk_wal_dir(dir: &Path, inner: &mut WalInner) {
    let retired_path = dir.join(RETIRED_FILENAME);
    match fs::symlink_metadata(&retired_path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                inner.disk_blocked = true;
            } else if let Ok(raw) = fs::read_to_string(&retired_path)
                && let Ok(ledger) = serde_json::from_str::<DiskRetiredLedger>(&raw)
                && ledger.v == 1
                && ledger.retired.iter().all(|g| is_valid_grant_hash(g))
                && ledger
                    .successors
                    .iter()
                    .all(|(k, v)| is_valid_grant_hash(k) && is_valid_grant_hash(v))
            {
                inner.retired.extend(ledger.retired);
                inner.successors.extend(ledger.successors);
            } else {
                inner.disk_blocked = true;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => inner.disk_blocked = true,
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(grant) = name_str.strip_suffix(".json") else {
            continue;
        };
        if !is_valid_grant_hash(grant) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            inner
                .records
                .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
            continue;
        };
        if !meta.file_type().is_file() {
            inner
                .records
                .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            inner
                .records
                .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<DiskWalEntry>(&raw) else {
            inner
                .records
                .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
            continue;
        };
        if parsed.v != 1 || parsed.base_grant != grant {
            inner
                .records
                .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
            continue;
        }
        match parsed.state.as_str() {
            "dispatched" => {
                inner.records.insert(
                    grant.to_owned(),
                    GrantWalRecord::Dispatched {
                        attempt_id: parsed.attempt_id,
                        started_at_ms: 0,
                    },
                );
            }
            "unknown" => {
                inner.records.insert(
                    grant.to_owned(),
                    GrantWalRecord::Unknown {
                        attempt_id: parsed.attempt_id,
                    },
                );
                inner.retired.insert(grant.to_owned());
            }
            "rotated" => {
                inner.retired.insert(grant.to_owned());
                let valid_next = parsed.next_refresh.as_deref().filter(|s| !s.is_empty());
                if let Some(rt) = valid_next {
                    let rt_secret = SecretString::new(rt);
                    let computed = credential_grant_hash(&parsed.issuer, &rt_secret);
                    let hash_ok = parsed.next_grant.as_deref().is_none_or(|ng| ng == computed);
                    if hash_ok {
                        inner.records.insert(
                            grant.to_owned(),
                            GrantWalRecord::Rotated {
                                attempt_id: parsed.attempt_id,
                                next_refresh: rt_secret,
                                needs_login: parsed.needs_login,
                                unverified: parsed.unverified,
                            },
                        );
                        if computed != grant {
                            inner.successors.insert(grant.to_owned(), computed);
                        }
                    } else {
                        inner
                            .records
                            .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
                    }
                } else {
                    inner
                        .records
                        .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
                }
            }
            _ => {
                inner
                    .records
                    .insert(grant.to_owned(), GrantWalRecord::BlockedOnDisk);
            }
        }
    }
}
