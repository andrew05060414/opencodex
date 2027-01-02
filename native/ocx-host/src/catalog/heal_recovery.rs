//! Bounded catalog file observation and corrupted/truncated recovery
//! (`src/codex/catalog/heal-observation.ts`).

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::auth::session::open_readonly_nofollow;
use crate::catalog::lock::{
    CatalogLockConfig, CatalogSerializationOutcome, CatalogWriteIntent, CatalogWriteOptions,
    with_catalog_write_serialization,
};
use crate::catalog::multi_agent::trusted_account_bound_native_catalog_slug;
use crate::catalog::ordered_json::{OrderedJson, parse_ordered_json};
use crate::catalog::writer::{
    CatalogFileReplacement, PreparedCatalogFileWrite, catalog_backup_path_for,
    legacy_catalog_backup_path, replace_active_codex_catalog,
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub const CATALOG_HEAL_MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum ObservedCatalogContent {
    Valid {
        catalog: OrderedJson,
        routed_namespaces: BTreeSet<String>,
        model_count: usize,
    },
    Corrupted,
    NotRead,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogObservation {
    pub signature: String,
    pub content: ObservedCatalogContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    AlreadyValid,
    RecoveredFrom { source: String, model_count: usize },
    NoValidSource,
    LockUnavailable,
    WriteFailed(String),
}

fn file_signature(meta: &fs::Metadata) -> String {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    {
        format!(
            "{}:{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.len(),
            mtime_ns,
            meta.ctime(),
            meta.ctime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{}", meta.len(), mtime_ns)
    }
}

pub(crate) fn extract_routed_namespaces(
    catalog: &OrderedJson,
) -> Option<(BTreeSet<String>, usize)> {
    let models = catalog.as_object()?.get_array("models")?;
    let mut namespaces = BTreeSet::new();
    for item in models {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if trusted_account_bound_native_catalog_slug(obj).is_some() {
            continue;
        }
        if let Some(slug) = obj.get_str("slug")
            && let Some((ns, _)) = slug.split_once('/')
            && !ns.is_empty()
        {
            namespaces.insert(ns.to_owned());
        }
    }
    Some((namespaces, models.len()))
}

/// Bounded regular-file observation rejecting symlinks, FIFOs, devices, and files
/// exceeding `CATALOG_HEAL_MAX_BYTES`.
pub fn observe_catalog_heal_file(path: &Path, read_content: bool) -> Option<CatalogObservation> {
    let before = fs::symlink_metadata(path).ok()?;
    if before.file_type().is_symlink()
        || !before.file_type().is_file()
        || before.len() > CATALOG_HEAL_MAX_BYTES
    {
        return None;
    }
    let sig_before = file_signature(&before);
    if !read_content {
        return Some(CatalogObservation {
            signature: sig_before,
            content: ObservedCatalogContent::NotRead,
        });
    }

    let file = open_readonly_nofollow(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.file_type().is_file()
        || opened.len() > CATALOG_HEAL_MAX_BYTES
        || file_signature(&opened) != sig_before
    {
        return None;
    }

    let cap = opened.len() as usize;
    let mut buf = Vec::with_capacity(cap.saturating_add(1));
    let mut limited = file.take(CATALOG_HEAL_MAX_BYTES + 1);
    limited.read_to_end(&mut buf).ok()?;
    if buf.len() != cap {
        return None;
    }

    let after = fs::symlink_metadata(path).ok()?;
    if file_signature(&after) != sig_before {
        return None;
    }

    let content = match std::str::from_utf8(&buf)
        .ok()
        .and_then(|s| parse_ordered_json(s).ok())
    {
        Some(parsed) => match extract_routed_namespaces(&parsed) {
            Some((routed_namespaces, model_count)) => ObservedCatalogContent::Valid {
                catalog: parsed,
                routed_namespaces,
                model_count,
            },
            None => ObservedCatalogContent::Corrupted,
        },
        None => ObservedCatalogContent::Corrupted,
    };

    Some(CatalogObservation {
        signature: sig_before,
        content,
    })
}

fn read_valid_catalog_candidate(path: &Path) -> Option<(String, usize)> {
    let obs = observe_catalog_heal_file(path, true)?;
    let ObservedCatalogContent::Valid {
        catalog,
        model_count,
        ..
    } = obs.content
    else {
        return None;
    };
    if model_count == 0 {
        return None;
    }
    let formatted = catalog.to_pretty_json_with_newline().ok()?;
    Some((formatted, model_count))
}

fn verify_catalog_needs_recovery(catalog_path: &Path) -> Result<(), RecoveryOutcome> {
    match fs::symlink_metadata(catalog_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RecoveryOutcome::WriteFailed(format!(
            "cannot inspect catalog path: {err}"
        ))),
        Ok(_) => match observe_catalog_heal_file(catalog_path, true) {
            None => Err(RecoveryOutcome::WriteFailed(
                "refusing to overwrite unsafe, symlinked, or oversized catalog path".to_owned(),
            )),
            Some(obs) => match obs.content {
                ObservedCatalogContent::Valid { .. } => Err(RecoveryOutcome::AlreadyValid),
                ObservedCatalogContent::Corrupted => Ok(()),
                ObservedCatalogContent::NotRead => Err(RecoveryOutcome::WriteFailed(
                    "catalog content was not read".to_owned(),
                )),
            },
        },
    }
}

/// Detects corrupted/truncated `catalog_path` and atomically recovers it under the
/// cross-engine lock from hashed backup -> legacy backup -> `models_cache.json` -> fallback.
pub fn recover_corrupted_catalog(
    codex_home: &Path,
    config_dir: &Path,
    catalog_path: &Path,
    is_default_catalog: bool,
    fallback_catalog_json: Option<&str>,
    lock_config: &CatalogLockConfig,
) -> RecoveryOutcome {
    if let Err(early) = verify_catalog_needs_recovery(catalog_path) {
        return early;
    }

    let mut candidates: Vec<(String, PathBuf)> = vec![(
        "hashed-backup".to_owned(),
        catalog_backup_path_for(config_dir, catalog_path),
    )];
    if is_default_catalog {
        candidates.push((
            "legacy-backup".to_owned(),
            legacy_catalog_backup_path(config_dir),
        ));
    }
    candidates.push((
        "models-cache".to_owned(),
        codex_home.join("models_cache.json"),
    ));

    let mut recovered: Option<(String, String, usize)> = None;
    for (label, path) in candidates {
        if let Some((content, count)) = read_valid_catalog_candidate(&path) {
            recovered = Some((label, content, count));
            break;
        }
    }
    if recovered.is_none()
        && let Some(raw) = fallback_catalog_json
        && let Ok(parsed) = parse_ordered_json(raw)
        && let Some((_, count)) = extract_routed_namespaces(&parsed)
        && count > 0
        && let Ok(formatted) = parsed.to_pretty_json_with_newline()
    {
        recovered = Some(("fallback-snapshot".to_owned(), formatted, count));
    }

    let Some((source, content, model_count)) = recovered else {
        return RecoveryOutcome::NoValidSource;
    };

    let lock_opts = CatalogWriteOptions::new(CatalogWriteIntent::Restore, "self-heal")
        .with_lock_config(lock_config.clone());
    match with_catalog_write_serialization(codex_home, &lock_opts, |permit| {
        if let Err(early) = verify_catalog_needs_recovery(catalog_path) {
            return early;
        }
        let prepared = PreparedCatalogFileWrite {
            path: catalog_path.to_path_buf(),
            content,
        };
        match replace_active_codex_catalog(permit, codex_home, &prepared, true, None) {
            Ok(CatalogFileReplacement::Written | CatalogFileReplacement::Unchanged) => {
                RecoveryOutcome::RecoveredFrom {
                    source,
                    model_count,
                }
            }
            Ok(_) => RecoveryOutcome::WriteFailed("catalog replacement refused".to_owned()),
            Err(err) => RecoveryOutcome::WriteFailed(err.to_string()),
        }
    }) {
        CatalogSerializationOutcome::Completed(outcome) => outcome,
        CatalogSerializationOutcome::Unavailable(_) => RecoveryOutcome::LockUnavailable,
    }
}
