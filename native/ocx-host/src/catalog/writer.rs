//! Atomic Codex catalog, pristine backup, and `models_cache.json` writer
//! (`src/codex/internal/catalog-writer.ts`, `src/codex/catalog/catalog-read.ts`).

use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::catalog::entry_derive::is_ocx_counted_routed_entry;
use crate::catalog::lock::{
    CatalogWriteIntent, CatalogWritePermit, CatalogWritePermitRefusal, assert_catalog_write_permit,
    catalog_write_permit_context,
};
use crate::catalog::ordered_json::{OrderedJson, OrderedObject, parse_ordered_json};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCatalogFileWrite {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogBackupPublication {
    Written,
    Preserved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogFileReplacement {
    Written,
    Unchanged,
    RefusedUnbackedRoutedClear,
    RefusedEmptyOverwrite,
}

#[derive(Debug)]
pub enum CatalogWriteError {
    Permit(CatalogWritePermitRefusal),
    SymlinkUnresolvable(PathBuf),
    ValidationFailed(String),
    Io(io::Error),
}

impl From<CatalogWritePermitRefusal> for CatalogWriteError {
    fn from(err: CatalogWritePermitRefusal) -> Self {
        Self::Permit(err)
    }
}

impl From<io::Error> for CatalogWriteError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for CatalogWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permit(err) => write!(f, "{err}"),
            Self::SymlinkUnresolvable(path) => {
                write!(
                    f,
                    "refusing to replace unresolvable symlink: {}",
                    path.display()
                )
            }
            Self::ValidationFailed(msg) => write!(f, "pre-rename validation failed: {msg}"),
            Self::Io(err) => write!(f, "catalog write IO error: {err}"),
        }
    }
}

impl std::error::Error for CatalogWriteError {}

/// Legacy immutable pristine backup path (`$OPENCODEX_HOME/catalog-backup.json`).
pub fn legacy_catalog_backup_path(config_dir: &Path) -> PathBuf {
    config_dir.join("catalog-backup.json")
}

fn resolve_lexical_path(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Catalog-path-keyed immutable pristine backup path (`catalog-backup-<sha256_16>.json`).
pub fn catalog_backup_path_for(config_dir: &Path, catalog_path: &Path) -> PathBuf {
    let resolved = resolve_lexical_path(catalog_path);
    let raw = resolved.to_string_lossy();
    #[cfg(windows)]
    let normalized = raw.to_lowercase();
    #[cfg(not(windows))]
    let normalized = raw.into_owned();

    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(&mut hex, "{b:02x}");
    }
    config_dir.join(format!("catalog-backup-{hex}.json"))
}

/// Returns `true` when prepared bytes differ from what is currently on disk.
pub fn prepared_bytes_differ_from_disk(prepared: &PreparedCatalogFileWrite) -> bool {
    match fs::read(&prepared.path) {
        Ok(on_disk) => on_disk != prepared.content.as_bytes(),
        Err(_) => true,
    }
}

fn resolve_write_target(path: &Path) -> Result<PathBuf, CatalogWriteError> {
    match fs::canonicalize(path) {
        Ok(real) => Ok(real),
        Err(_) => match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Err(CatalogWriteError::SymlinkUnresolvable(path.to_path_buf()))
            }
            Ok(_) => Ok(path.to_path_buf()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(path.to_path_buf()),
            Err(err) => Err(CatalogWriteError::Io(err)),
        },
    }
}

fn open_private_new(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

fn sync_parent_dir_best_effort(parent: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
}

fn scrub_and_remove_temp(temp_path: &Path) {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        let flags = crate::catalog::lock::posix_nofollow_flag();
        if flags != 0 {
            opts.custom_flags(flags);
        }
    }
    if let Ok(file) = opts.open(temp_path) {
        let _ = file.set_len(0);
    }
    let _ = fs::remove_file(temp_path);
}

fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Atomically writes `content` to `path` via unique private temp file (`0o600`),
/// `write_all`, fd-based `0o600` permissions, `sync_all`, optional `validate_before_rename`,
/// atomic `rename`, and parent directory `sync_all`.
pub fn atomic_write_file(
    path: &Path,
    content: &[u8],
    validate_before_rename: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), CatalogWriteError> {
    let target = resolve_write_target(path)?;
    let parent = target.parent().ok_or_else(|| {
        CatalogWriteError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path has no parent directory",
        ))
    })?;
    if !parent.exists() {
        create_private_dir_all(parent)?;
    }

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("catalog.json");
    let pid = std::process::id();
    let mut allocated: Option<(PathBuf, File)> = None;
    for _ in 0..32 {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.ocx.{pid}.{seq}.tmp"));
        match open_private_new(&candidate) {
            Ok(file) => {
                allocated = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(CatalogWriteError::Io(err)),
        }
    }
    let (temp_path, mut file) = allocated.ok_or_else(|| {
        CatalogWriteError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate unique temp file",
        ))
    })?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(content)?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        scrub_and_remove_temp(&temp_path);
        return Err(CatalogWriteError::Io(err));
    }

    if let Some(validate) = validate_before_rename
        && let Err(msg) = validate()
    {
        scrub_and_remove_temp(&temp_path);
        return Err(CatalogWriteError::ValidationFailed(msg));
    }

    if let Err(err) = fs::rename(&temp_path, &target) {
        scrub_and_remove_temp(&temp_path);
        return Err(CatalogWriteError::Io(err));
    }
    sync_parent_dir_best_effort(parent);
    Ok(())
}

/// Counts OpenCodex-authored routed rows (`ocxRoutedRowCount` in `routed-removal.ts`),
/// excluding foreign user-authored rows and account-bound `account-selector-v1` native rows.
pub fn count_routed_rows_in_json(content: &str) -> Option<usize> {
    let parsed = parse_ordered_json(content).ok()?;
    let models = parsed.as_object()?.get_array("models")?;
    Some(
        models
            .iter()
            .filter(|entry| entry.as_object().is_some_and(is_ocx_counted_routed_entry))
            .count(),
    )
}

fn count_total_models_in_json(content: &str) -> Option<usize> {
    let parsed = parse_ordered_json(content).ok()?;
    Some(parsed.as_object()?.get_array("models")?.len())
}

/// Replaces the active Codex catalog atomically under a live `CatalogWritePermit`.
///
/// Guarantees:
/// - Rejects `CatalogWriteIntent::Cache` permits.
/// - Skips disk writes when bytes are byte-identical (preserving mtime).
/// - Never overwrites a valid non-empty existing catalog with an empty `models: []`
///   list during `Refresh` (protects against upstream probe failures).
/// - Refuses `Refresh` that drops routed rows to 0 unless `config_file_backed` is `true`.
pub fn replace_active_codex_catalog(
    permit: &CatalogWritePermit,
    owning_codex_home: &Path,
    prepared: &PreparedCatalogFileWrite,
    config_file_backed: bool,
    validate_before_rename: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<CatalogFileReplacement, CatalogWriteError> {
    assert_catalog_write_permit(permit, owning_codex_home)?;
    let (intent, _writer) = catalog_write_permit_context(permit)?;
    if intent == CatalogWriteIntent::Cache {
        return Err(CatalogWriteError::Permit(CatalogWritePermitRefusal::new(
            "A models-cache permit cannot replace the Codex catalog.",
        )));
    }

    let on_disk = fs::read_to_string(&prepared.path).ok();
    if on_disk.as_deref() == Some(prepared.content.as_str()) {
        if let Some(validate) = validate_before_rename {
            validate().map_err(CatalogWriteError::ValidationFailed)?;
        }
        return Ok(CatalogFileReplacement::Unchanged);
    }

    let models_before = on_disk.as_deref().and_then(count_total_models_in_json);
    let models_after = count_total_models_in_json(&prepared.content);
    if intent == CatalogWriteIntent::Refresh
        && models_before.unwrap_or(0) > 0
        && models_after == Some(0)
    {
        return Ok(CatalogFileReplacement::RefusedEmptyOverwrite);
    }

    let routed_before = on_disk.as_deref().and_then(count_routed_rows_in_json);
    let routed_after = count_routed_rows_in_json(&prepared.content);
    if intent == CatalogWriteIntent::Refresh
        && routed_before.unwrap_or(0) > 0
        && routed_after == Some(0)
        && !config_file_backed
    {
        return Ok(CatalogFileReplacement::RefusedUnbackedRoutedClear);
    }

    atomic_write_file(
        &prepared.path,
        prepared.content.as_bytes(),
        validate_before_rename,
    )?;
    Ok(CatalogFileReplacement::Written)
}

fn publish_no_replace_backup(
    prepared: &PreparedCatalogFileWrite,
) -> Result<CatalogBackupPublication, CatalogWriteError> {
    let target = resolve_write_target(&prepared.path)?;
    let parent = target.parent().ok_or_else(|| {
        CatalogWriteError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup path has no parent directory",
        ))
    })?;
    if !parent.exists() {
        create_private_dir_all(parent)?;
    }

    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("catalog-backup.json");
    let mut allocated: Option<(PathBuf, File)> = None;
    for _ in 0..32 {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.ocx.{pid}.backup.{seq}.tmp"));
        match open_private_new(&candidate) {
            Ok(file) => {
                allocated = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(CatalogWriteError::Io(err)),
        }
    }
    let (temp_path, mut file) = allocated.ok_or_else(|| {
        CatalogWriteError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate unique backup temp file",
        ))
    })?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(prepared.content.as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        scrub_and_remove_temp(&temp_path);
        return Err(CatalogWriteError::Io(err));
    }

    match fs::hard_link(&temp_path, &target) {
        Ok(()) => {
            let _ = fs::remove_file(&temp_path);
            sync_parent_dir_best_effort(parent);
            Ok(CatalogBackupPublication::Written)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            scrub_and_remove_temp(&temp_path);
            Ok(CatalogBackupPublication::Preserved)
        }
        Err(err) => {
            scrub_and_remove_temp(&temp_path);
            Err(CatalogWriteError::Io(err))
        }
    }
}

/// Atomically publishes the hashed pristine backup without clobbering an existing one.
pub fn publish_hashed_codex_catalog_backup(
    permit: &CatalogWritePermit,
    owning_codex_home: &Path,
    prepared: &PreparedCatalogFileWrite,
) -> Result<CatalogBackupPublication, CatalogWriteError> {
    assert_catalog_write_permit(permit, owning_codex_home)?;
    publish_no_replace_backup(prepared)
}

/// Atomically publishes the legacy pristine backup without clobbering an existing one.
pub fn publish_legacy_codex_catalog_backup(
    permit: &CatalogWritePermit,
    owning_codex_home: &Path,
    prepared: &PreparedCatalogFileWrite,
) -> Result<CatalogBackupPublication, CatalogWriteError> {
    assert_catalog_write_permit(permit, owning_codex_home)?;
    publish_no_replace_backup(prepared)
}

/// Builds the exact TS `models_cache.json` wrapper bytes (`fetched_at`, `client_version`,
/// `models`, 2-space pretty JSON + trailing `\n`).
pub fn format_codex_models_cache(models: Vec<OrderedJson>) -> Result<String, serde_json::Error> {
    let mut wrapper = OrderedObject::new();
    wrapper.insert("fetched_at", OrderedJson::string("2000-01-01T00:00:00Z"));
    wrapper.insert("client_version", OrderedJson::string("0.0.0"));
    wrapper.insert("models", OrderedJson::Array(models));
    OrderedJson::Object(wrapper).to_pretty_json_with_newline()
}

/// Replaces Codex's `models_cache.json` atomically under a live `CatalogWritePermit`.
pub fn replace_codex_models_cache(
    permit: &CatalogWritePermit,
    owning_codex_home: &Path,
    prepared: &PreparedCatalogFileWrite,
) -> Result<CatalogFileReplacement, CatalogWriteError> {
    assert_catalog_write_permit(permit, owning_codex_home)?;
    let _ = catalog_write_permit_context(permit)?;
    if !prepared_bytes_differ_from_disk(prepared) {
        return Ok(CatalogFileReplacement::Unchanged);
    }
    atomic_write_file(&prepared.path, prepared.content.as_bytes(), None)?;
    Ok(CatalogFileReplacement::Written)
}
