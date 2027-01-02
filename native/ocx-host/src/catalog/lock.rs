//! Cross-engine SQLite `BEGIN IMMEDIATE` write serialization and sealed write permits
//! (`src/codex/catalog-write-serialization.ts`, `src/codex/user-identity.ts`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use ocx_config::{ConfigLockError, SqliteImmediateLock};
use sha2::{Digest, Sha256};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

const POSIX_PRIVATE_DIR_MODE: u32 = 0o700;
const POSIX_LOCK_FILE_MODE: u32 = 0o600;
const POSIX_TMP_REQUIRED_MODE: u32 = 0o1003;

#[cfg(unix)]
pub(crate) fn posix_nofollow_flag() -> i32 {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    return 0x20000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return 0x10000;
    #[cfg(target_os = "macos")]
    return 0x0100;
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
        ),
        target_os = "macos"
    )))]
    return 0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogWriteIntent {
    Refresh,
    Restore,
    Cache,
}

impl CatalogWriteIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Restore => "restore",
            Self::Cache => "cache",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogWriteOptions {
    pub intent: CatalogWriteIntent,
    pub writer: String,
    pub lock_config: CatalogLockConfig,
}

impl CatalogWriteOptions {
    pub fn new(intent: CatalogWriteIntent, writer: impl Into<String>) -> Self {
        Self {
            intent,
            writer: writer.into(),
            lock_config: CatalogLockConfig::default(),
        }
    }

    pub fn with_lock_config(mut self, lock_config: CatalogLockConfig) -> Self {
        self.lock_config = lock_config;
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogLockConfig {
    /// Override runtime root for isolated tests (avoids touching system `/tmp`).
    pub runtime_root: Option<PathBuf>,
    /// Override expected POSIX uid (defaults to effective uid via `/proc/self`).
    pub expected_uid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockUnavailableReason {
    Busy,
    Database,
    UnsafePath,
    ForeignOwner,
    OwnerUnknown,
}

impl LockUnavailableReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Database => "database",
            Self::UnsafePath => "unsafe-path",
            Self::ForeignOwner => "foreign-owner",
            Self::OwnerUnknown => "owner-unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogSerializationOutcome<T> {
    Completed(T),
    Unavailable(LockUnavailableReason),
}

/// Sealed authorization token minted only inside `with_catalog_write_serialization`.
#[derive(Debug)]
pub struct CatalogWritePermit {
    id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogWritePermitRefusal {
    pub message: String,
}

impl CatalogWritePermitRefusal {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CatalogWritePermitRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CatalogWritePermitRefusal {}

#[derive(Debug, Clone)]
struct PermitRegistration {
    canonical_codex_home: PathBuf,
    intent: CatalogWriteIntent,
    writer: String,
    live: bool,
}

static PERMIT_SEQ: AtomicU64 = AtomicU64::new(1);

fn permit_registry() -> &'static Mutex<HashMap<u64, PermitRegistration>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, PermitRegistration>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_lock_paths() -> &'static Mutex<HashSet<PathBuf>> {
    static PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    PATHS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Verifies that `permit` is live and authorizes `owning_codex_home`.
pub fn assert_catalog_write_permit(
    permit: &CatalogWritePermit,
    owning_codex_home: &Path,
) -> Result<(), CatalogWritePermitRefusal> {
    let reg = permit_registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = reg.get(&permit.id) else {
        return Err(CatalogWritePermitRefusal::new(
            "The catalog write permit was not minted by the serialization owner.",
        ));
    };
    if !entry.live {
        return Err(CatalogWritePermitRefusal::new(
            "The catalog write permit belongs to a released acquisition.",
        ));
    }
    if entry.canonical_codex_home != owning_codex_home {
        return Err(CatalogWritePermitRefusal::new(
            "The catalog write permit authorizes a different CODEX_HOME.",
        ));
    }
    Ok(())
}

/// Returns `(intent, writer)` for a live permit.
pub fn catalog_write_permit_context(
    permit: &CatalogWritePermit,
) -> Result<(CatalogWriteIntent, String), CatalogWritePermitRefusal> {
    let reg = permit_registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = reg.get(&permit.id).filter(|entry| entry.live) else {
        return Err(CatalogWritePermitRefusal::new(
            "The catalog write permit is not live.",
        ));
    };
    Ok((entry.intent, entry.writer.clone()))
}

/// Proves whether a permit is currently live without exposing registry internals.
pub fn is_catalog_write_permit_live(permit: &CatalogWritePermit) -> bool {
    permit_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&permit.id)
        .is_some_and(|entry| entry.live)
}

#[cfg(unix)]
fn probe_process_uid() -> Option<u32> {
    static CACHED_UID: OnceLock<u32> = OnceLock::new();
    if let Some(&uid) = CACHED_UID.get() {
        return Some(uid);
    }
    if let Ok(meta) = fs::metadata("/proc/self") {
        let uid = meta.uid();
        let _ = CACHED_UID.set(uid);
        return Some(uid);
    }
    let tmp = resolve_trusted_posix_tmp().ok()?;
    let pid = std::process::id();
    for attempt in 0..16u32 {
        let probe_path = tmp.join(format!(".ocx-uid-probe-{pid}-{attempt}"));
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .mode(POSIX_LOCK_FILE_MODE)
            .custom_flags(posix_nofollow_flag());
        match opts.open(&probe_path) {
            Ok(file) => {
                let uid = file.metadata().ok().map(|m| m.uid());
                drop(file);
                let _ = fs::remove_file(&probe_path);
                if let Some(uid) = uid {
                    let _ = CACHED_UID.set(uid);
                    return Some(uid);
                }
                return None;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
fn effective_posix_uid(override_uid: Option<u32>) -> Result<u32, LockUnavailableReason> {
    if let Some(uid) = override_uid {
        return Ok(uid);
    }
    probe_process_uid().ok_or(LockUnavailableReason::UnsafePath)
}

#[cfg(unix)]
fn assert_private_posix_dir(path: &Path, uid: u32) -> Result<(), LockUnavailableReason> {
    let meta = fs::symlink_metadata(path).map_err(|_| LockUnavailableReason::UnsafePath)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(LockUnavailableReason::UnsafePath);
    }
    if meta.uid() != uid || (meta.permissions().mode() & 0o777) != POSIX_PRIVATE_DIR_MODE {
        return Err(LockUnavailableReason::UnsafePath);
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_private_posix_dir(path: &Path, uid: u32) -> Result<(), LockUnavailableReason> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(POSIX_PRIVATE_DIR_MODE);
    match builder.create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(LockUnavailableReason::UnsafePath),
    }
    assert_private_posix_dir(path, uid)
}

#[cfg(unix)]
fn resolve_trusted_posix_tmp() -> Result<PathBuf, LockUnavailableReason> {
    let real_tmp = fs::canonicalize("/tmp").map_err(|_| LockUnavailableReason::UnsafePath)?;
    let meta = fs::metadata(&real_tmp).map_err(|_| LockUnavailableReason::UnsafePath)?;
    if !meta.file_type().is_dir() || meta.uid() != 0 {
        return Err(LockUnavailableReason::UnsafePath);
    }
    if (meta.permissions().mode() & POSIX_TMP_REQUIRED_MODE) != POSIX_TMP_REQUIRED_MODE {
        return Err(LockUnavailableReason::UnsafePath);
    }
    Ok(real_tmp)
}

/// Resolves `<runtimeRoot>/catalog-write-locks/<sha256(canonicalCodexHome)>.sqlite`,
/// matching `resolveCodexCatalogSerializationDatabasePath` in `src/codex/user-identity.ts`.
pub fn resolve_catalog_lock_path(
    canonical_codex_home: &Path,
    config: &CatalogLockConfig,
) -> Result<PathBuf, LockUnavailableReason> {
    if !canonical_codex_home.is_absolute() {
        return Err(LockUnavailableReason::UnsafePath);
    }
    let home_str = canonical_codex_home
        .to_str()
        .ok_or(LockUnavailableReason::UnsafePath)?;

    #[cfg(unix)]
    let locks_dir = {
        let uid = effective_posix_uid(config.expected_uid)?;
        let root = match &config.runtime_root {
            Some(custom) => {
                if !custom.is_absolute() {
                    return Err(LockUnavailableReason::UnsafePath);
                }
                ensure_private_posix_dir(custom, uid)?;
                fs::canonicalize(custom).map_err(|_| LockUnavailableReason::UnsafePath)?
            }
            None => {
                let real_tmp = resolve_trusted_posix_tmp()?;
                let root = real_tmp.join(format!("opencodex-runtime-v1-{uid}"));
                ensure_private_posix_dir(&root, uid)?;
                root
            }
        };
        let locks = root.join("catalog-write-locks");
        ensure_private_posix_dir(&locks, uid)?;
        locks
    };

    #[cfg(not(unix))]
    let locks_dir = {
        let root = config.runtime_root.clone().unwrap_or_else(|| {
            std::env::temp_dir()
                .join("OpenCodex")
                .join("Runtime")
                .join("v1")
        });
        let locks = root.join("catalog-write-locks");
        fs::create_dir_all(&locks).map_err(|_| LockUnavailableReason::UnsafePath)?;
        locks
    };

    let digest = sha256_hex(home_str.as_bytes());
    Ok(locks_dir.join(format!("{digest}.sqlite")))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

struct InProcessLockGuard {
    path: PathBuf,
}

impl Drop for InProcessLockGuard {
    fn drop(&mut self) {
        active_lock_paths()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
    }
}

struct PermitRevokeGuard {
    permit_id: u64,
}

impl Drop for PermitRevokeGuard {
    fn drop(&mut self) {
        let mut reg = permit_registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = reg.get_mut(&self.permit_id) {
            entry.live = false;
        }
        reg.remove(&self.permit_id);
    }
}

#[derive(Debug, Clone, Copy)]
struct VerifiedLockIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn prepare_verified_lock_file(
    db_path: &Path,
    config: &CatalogLockConfig,
) -> Result<VerifiedLockIdentity, LockUnavailableReason> {
    #[cfg(unix)]
    let uid = effective_posix_uid(config.expected_uid)?;
    #[cfg(not(unix))]
    let _ = config;

    let mut was_absent = false;
    match fs::symlink_metadata(db_path) {
        Ok(before) => {
            if before.file_type().is_symlink() || !before.file_type().is_file() {
                return Err(LockUnavailableReason::UnsafePath);
            }
            #[cfg(unix)]
            if before.uid() != uid || (before.permissions().mode() & 0o777) != POSIX_LOCK_FILE_MODE
            {
                return Err(LockUnavailableReason::UnsafePath);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            was_absent = true;
        }
        Err(_) => return Err(LockUnavailableReason::UnsafePath),
    }

    let mut safe_opts = OpenOptions::new();
    safe_opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        safe_opts.mode(POSIX_LOCK_FILE_MODE);
        let flags = posix_nofollow_flag();
        if flags != 0 {
            safe_opts.custom_flags(flags);
        }
    }

    let file = safe_opts.open(db_path).map_err(|err| {
        if err.raw_os_error() == Some(40) || err.raw_os_error() == Some(62) {
            LockUnavailableReason::UnsafePath
        } else {
            LockUnavailableReason::Database
        }
    })?;

    let lstat = fs::symlink_metadata(db_path).map_err(|_| LockUnavailableReason::UnsafePath)?;
    let fd_meta = file
        .metadata()
        .map_err(|_| LockUnavailableReason::UnsafePath)?;
    if lstat.file_type().is_symlink()
        || !lstat.file_type().is_file()
        || !fd_meta.file_type().is_file()
    {
        return Err(LockUnavailableReason::UnsafePath);
    }
    #[cfg(unix)]
    let identity = {
        if lstat.dev() != fd_meta.dev() || lstat.ino() != fd_meta.ino() || fd_meta.uid() != uid {
            return Err(LockUnavailableReason::UnsafePath);
        }
        if was_absent && (fd_meta.permissions().mode() & 0o777) != POSIX_LOCK_FILE_MODE {
            file.set_permissions(fs::Permissions::from_mode(POSIX_LOCK_FILE_MODE))
                .map_err(|_| LockUnavailableReason::UnsafePath)?;
        }
        let verified_meta = file
            .metadata()
            .map_err(|_| LockUnavailableReason::UnsafePath)?;
        if (verified_meta.permissions().mode() & 0o777) != POSIX_LOCK_FILE_MODE {
            return Err(LockUnavailableReason::UnsafePath);
        }
        VerifiedLockIdentity {
            dev: verified_meta.dev(),
            ino: verified_meta.ino(),
        }
    };
    #[cfg(not(unix))]
    let identity = {
        let _ = was_absent;
        VerifiedLockIdentity {}
    };

    let real = fs::canonicalize(db_path).map_err(|_| LockUnavailableReason::UnsafePath)?;
    if !same_canonical_lock_path(&real, db_path) {
        return Err(LockUnavailableReason::UnsafePath);
    }

    Ok(identity)
}

fn same_canonical_lock_path(real: &Path, expected: &Path) -> bool {
    #[cfg(windows)]
    {
        let norm = |p: &Path| {
            let s = p.to_string_lossy();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
        };
        norm(real) == norm(expected)
    }
    #[cfg(not(windows))]
    {
        real == expected
    }
}

fn verify_opened_lock_path(
    db_path: &Path,
    config: &CatalogLockConfig,
    expected: VerifiedLockIdentity,
) -> Result<(), LockUnavailableReason> {
    let lstat = fs::symlink_metadata(db_path).map_err(|_| LockUnavailableReason::UnsafePath)?;
    if lstat.file_type().is_symlink() || !lstat.file_type().is_file() {
        return Err(LockUnavailableReason::UnsafePath);
    }
    #[cfg(unix)]
    if lstat.dev() != expected.dev
        || lstat.ino() != expected.ino
        || lstat.uid() != effective_posix_uid(config.expected_uid)?
        || (lstat.permissions().mode() & 0o777) != POSIX_LOCK_FILE_MODE
    {
        return Err(LockUnavailableReason::UnsafePath);
    }
    #[cfg(not(unix))]
    let _ = (config, expected);
    fs::canonicalize(db_path)
        .ok()
        .is_some_and(|real| same_canonical_lock_path(&real, db_path))
        .then_some(())
        .ok_or(LockUnavailableReason::UnsafePath)
}

fn acquire_sqlite_lock(
    db_path: &Path,
    config: &CatalogLockConfig,
) -> Result<SqliteImmediateLock, LockUnavailableReason> {
    let identity = prepare_verified_lock_file(db_path, config)?;
    let map_err = |err: ConfigLockError| {
        if err.is_busy() {
            LockUnavailableReason::Busy
        } else {
            LockUnavailableReason::Database
        }
    };
    let mut lock = SqliteImmediateLock::open(db_path).map_err(map_err)?;
    verify_opened_lock_path(db_path, config, identity)?;
    lock.begin_immediate().map_err(map_err)?;
    Ok(lock)
}

/// Acquires the cross-engine SQLite `BEGIN IMMEDIATE` catalog write lock for
/// `canonical_codex_home` and runs `write` synchronously with a live `CatalogWritePermit`
/// that is revoked before the transaction releases.
pub fn with_catalog_write_serialization<T, F>(
    canonical_codex_home: &Path,
    options: &CatalogWriteOptions,
    write: F,
) -> CatalogSerializationOutcome<T>
where
    F: FnOnce(&CatalogWritePermit) -> T,
{
    let db_path = match resolve_catalog_lock_path(canonical_codex_home, &options.lock_config) {
        Ok(path) => path,
        Err(reason) => return CatalogSerializationOutcome::Unavailable(reason),
    };
    let _in_proc = {
        let mut active = active_lock_paths()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !active.insert(db_path.clone()) {
            return CatalogSerializationOutcome::Unavailable(LockUnavailableReason::Busy);
        }
        InProcessLockGuard {
            path: db_path.clone(),
        }
    };
    let sqlite_lock = match acquire_sqlite_lock(&db_path, &options.lock_config) {
        Ok(lock) => lock,
        Err(reason) => return CatalogSerializationOutcome::Unavailable(reason),
    };

    let permit_id = PERMIT_SEQ.fetch_add(1, Ordering::Relaxed);
    permit_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            permit_id,
            PermitRegistration {
                canonical_codex_home: canonical_codex_home.to_path_buf(),
                intent: options.intent,
                writer: options.writer.clone(),
                live: true,
            },
        );

    let permit = CatalogWritePermit { id: permit_id };
    let value = {
        // Revokes permit on normal return OR panic BEFORE SQLite releases the transaction.
        let _revoke_guard = PermitRevokeGuard { permit_id };
        write(&permit)
    };
    let _ = sqlite_lock.commit();
    CatalogSerializationOutcome::Completed(value)
}
