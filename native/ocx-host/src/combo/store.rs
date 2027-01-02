//! Persistent combo target cooldown store matching `src/combos/cooldown-store.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{Clock, SystemClock, target_key};

pub const COOLDOWN_FILE_NAME: &str = "combo-cooldowns.json";
pub const EXHAUSTION_ONLY_MARKER_PREFIX: &str = "\0ocx-exhaustion-only\0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredCooldownRow {
    pub cooldown_until: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_exhausted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exhaustion_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownEntry {
    pub row: StoredCooldownRow,
    pub revision: u64,
}

pub fn cooldown_map_key(combo_id: &str, provider: &str, model: &str) -> String {
    format!("{combo_id}\0{}", target_key(provider, model))
}

pub fn combo_prefix(combo_id: &str) -> String {
    format!("{combo_id}\0")
}

/// Parse `combo-cooldowns.json` bytes with exact TypeScript schema compatibility,
/// including `\0ocx-exhaustion-only\0` companion markers.
pub fn parse_stored_rows_json(text: &str) -> BTreeMap<String, StoredCooldownRow> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
        return BTreeMap::new();
    };
    let mut rows = BTreeMap::new();
    let mut markers: HashMap<String, u64> = HashMap::new();

    for (key, value) in map {
        let Some(obj) = value.as_object() else {
            continue;
        };
        let Some(until) = parse_finite_epoch_ms(obj.get("cooldownUntil")) else {
            continue;
        };
        if let Some(target) = key.strip_prefix(EXHAUSTION_ONLY_MARKER_PREFIX) {
            if !target.is_empty() {
                markers.insert(target.to_owned(), until);
            }
            continue;
        }
        let status = obj
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok());
        let quota_exhausted =
            (obj.get("quotaExhausted") == Some(&Value::Bool(true))).then_some(true);
        let exhaustion_only =
            (obj.get("exhaustionOnly") == Some(&Value::Bool(true))).then_some(true);
        rows.insert(
            key,
            StoredCooldownRow {
                cooldown_until: until,
                status,
                quota_exhausted,
                exhaustion_only,
            },
        );
    }

    for (key, row) in &mut rows {
        if row.quota_exhausted == Some(true)
            && markers.get(key).copied() == Some(row.cooldown_until)
        {
            row.exhaustion_only = Some(true);
        }
    }
    rows
}

fn parse_finite_epoch_ms(value: Option<&Value>) -> Option<u64> {
    let val = value?;
    if let Some(n) = val.as_u64() {
        return Some(n);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f <= (u64::MAX as f64) {
        Some(f as u64)
    } else {
        None
    }
}

/// Serialize cooldown rows to `combo-cooldowns.json` format, emitting companion
/// `\0ocx-exhaustion-only\0` rows for rolling-upgrade compatibility.
pub fn serialize_stored_rows_json(rows: &BTreeMap<String, StoredCooldownRow>) -> String {
    let mut out = Map::new();
    for (key, row) in rows {
        if let Ok(val) = serde_json::to_value(row) {
            out.insert(key.clone(), val);
        }
        if row.exhaustion_only == Some(true) {
            let mut marker = Map::new();
            marker.insert("cooldownUntil".to_owned(), Value::from(row.cooldown_until));
            out.insert(
                format!("{EXHAUSTION_ONLY_MARKER_PREFIX}{key}"),
                Value::Object(marker),
            );
        }
    }
    Value::Object(out).to_string()
}

#[derive(Default)]
struct StoreInner {
    loaded: bool,
    entries: HashMap<String, CooldownEntry>,
    dirty: BTreeSet<String>,
    tombstones: BTreeSet<String>,
    cleared_prefixes: BTreeSet<String>,
    clear_all: bool,
}

/// Disk-backed cooldown map with cross-process max-expiry merge and atomic writes.
pub struct PersistedCooldownStore {
    dir: Option<PathBuf>,
    clock: Arc<dyn Clock>,
    next_rev: AtomicU64,
    inner: Mutex<StoreInner>,
}

impl PersistedCooldownStore {
    pub fn in_memory(clock: Arc<dyn Clock>) -> Self {
        Self {
            dir: None,
            clock,
            next_rev: AtomicU64::new(0),
            inner: Mutex::new(StoreInner {
                loaded: true,
                ..StoreInner::default()
            }),
        }
    }

    pub fn with_dir(dir: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Self {
        Self {
            dir: Some(dir.into()),
            clock,
            next_rev: AtomicU64::new(0),
            inner: Mutex::new(StoreInner::default()),
        }
    }

    pub fn default_with_dir(dir: impl Into<PathBuf>) -> Self {
        Self::with_dir(dir, Arc::new(SystemClock))
    }

    fn file_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(COOLDOWN_FILE_NAME))
    }

    fn alloc_revision(&self) -> u64 {
        self.next_rev.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn ensure_loaded_locked(&self, inner: &mut StoreInner) {
        if inner.loaded {
            return;
        }
        let Some(path) = self.file_path() else {
            inner.loaded = true;
            return;
        };
        let rows = match read_rows_from_file(&path) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        inner.loaded = true;
        let now = self.clock.now_epoch_ms();
        for (key, row) in rows {
            if row.cooldown_until <= now || inner.entries.contains_key(&key) {
                continue;
            }
            let rev = self.alloc_revision();
            inner
                .entries
                .insert(key, CooldownEntry { row, revision: rev });
        }
    }

    pub fn set(&self, key: impl Into<String>, row: StoredCooldownRow) -> u64 {
        let key = key.into();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let rev = self.alloc_revision();
        inner
            .entries
            .insert(key.clone(), CooldownEntry { row, revision: rev });
        inner.dirty.insert(key);
        rev
    }

    pub fn get(&self, key: &str) -> Option<CooldownEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner.entries.get(key).cloned()
    }

    pub fn is_cooling(
        &self,
        combo_id: &str,
        provider: &str,
        model: &str,
    ) -> Option<StoredCooldownRow> {
        let key = cooldown_map_key(combo_id, provider, model);
        let now = self.clock.now_epoch_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        let entry = inner.entries.get(&key)?;
        if entry.row.cooldown_until <= now {
            inner.entries.remove(&key);
            return None;
        }
        Some(entry.row.clone())
    }

    /// Forget a row in memory only; never writes a delete to disk.
    pub fn drop_local(&self, key: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner.entries.remove(key).is_some()
    }

    pub fn clear_persisted(&self, keys: impl IntoIterator<Item = String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        for key in keys {
            inner.entries.remove(&key);
            inner.dirty.remove(&key);
            inner.tombstones.insert(key);
        }
    }

    pub fn clear_prefix_persisted(&self, prefix: impl Into<String>) {
        let prefix = prefix.into();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner.entries.retain(|k, _| !k.starts_with(&prefix));
        inner.dirty.retain(|k| !k.starts_with(&prefix));
        inner.cleared_prefixes.insert(prefix);
    }

    pub fn clear_all_persisted(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded_locked(&mut inner);
        inner.entries.clear();
        inner.dirty.clear();
        inner.tombstones.clear();
        inner.cleared_prefixes.clear();
        inner.clear_all = true;
    }

    /// Overlay dirty changes onto the latest disk file under a cross-process lock file,
    /// keeping max expiry for concurrent writers. Returns `Ok(false)` (preserving dirty
    /// state for retry) if the lock is currently held by another writer.
    pub fn flush(&self) -> std::io::Result<bool> {
        let Some(path) = self.file_path() else {
            return Ok(true);
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.clear_all
            && inner.dirty.is_empty()
            && inner.tombstones.is_empty()
            && inner.cleared_prefixes.is_empty()
        {
            return Ok(true);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let Some(_lock_guard) = acquire_cooldown_file_lock(&path)? else {
            return Ok(false);
        };
        let existing = read_rows_from_file(&path)?;
        let now = self.clock.now_epoch_ms();
        let mut merged = BTreeMap::new();

        if !inner.clear_all {
            for (key, row) in existing {
                if row.cooldown_until <= now {
                    continue;
                }
                if inner.tombstones.contains(&key) {
                    continue;
                }
                if inner.cleared_prefixes.iter().any(|p| key.starts_with(p)) {
                    continue;
                }
                merged.insert(key, row);
            }
        }

        for key in &inner.dirty {
            let Some(own) = inner.entries.get(key) else {
                continue;
            };
            if own.row.cooldown_until <= now {
                continue;
            }
            let keep = match merged.get(key) {
                Some(other) if other.cooldown_until > own.row.cooldown_until => other.clone(),
                _ => own.row.clone(),
            };
            merged.insert(key.clone(), keep);
        }

        let encoded = serialize_stored_rows_json(&merged);
        atomic_write_text(&path, &encoded)?;

        inner.dirty.clear();
        inner.tombstones.clear();
        inner.cleared_prefixes.clear();
        inner.clear_all = false;
        Ok(true)
    }
}

struct CooldownFileLockGuard {
    _file: fs::File,
}

/// Acquire an OS-managed exclusive flock on `combo-cooldowns.json.lock` without unlinking
/// the lock file on drop (preventing inode races and permanently wedged lockfiles on SIGKILL).
fn acquire_cooldown_file_lock(path: &Path) -> std::io::Result<Option<CooldownFileLockGuard>> {
    let lock_path = path.with_extension("json.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    for attempt in 0..4 {
        match file.try_lock() {
            Ok(()) => return Ok(Some(CooldownFileLockGuard { _file: file })),
            Err(fs::TryLockError::WouldBlock) => {
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            Err(fs::TryLockError::Error(err)) => return Err(err),
        }
    }
    Ok(None)
}

fn read_rows_from_file(path: &Path) -> std::io::Result<BTreeMap<String, StoredCooldownRow>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(parse_stored_rows_json(&text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err),
    }
}

fn atomic_write_text(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut nonce = [0u8; 8];
    let _ = getrandom::fill(&mut nonce);
    let suffix = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let tmp_path = parent.join(format!(".{COOLDOWN_FILE_NAME}.{suffix}.tmp"));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}
