//! Retained Codex catalog sync and `models_cache.json` invalidation
//! (`src/codex/catalog/retained-sync.ts`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::catalog::entry_derive::{
    derive_routed_catalog_entry, find_supported_native_template, is_ocx_authored_routed_entry,
    is_ocx_counted_routed_entry,
};
use crate::catalog::lock::{
    CatalogLockConfig, CatalogSerializationOutcome, CatalogWriteIntent, CatalogWriteOptions,
    CatalogWritePermit, LockUnavailableReason, with_catalog_write_serialization,
};
pub use crate::catalog::multi_agent::{
    CODEX_CUSTOM_MODEL_CATALOG_KIND, CODEX_NATIVE_ALIAS_CATALOG_KIND, MultiAgentModeOptions,
    apply_multi_agent_mode, ensure_strict_catalog_fields, is_supported_native_openai_slug,
    normalize_routed_catalog_entry, trusted_account_bound_native_catalog_slug,
};
use crate::catalog::ordered_json::{OrderedJson, OrderedObject, parse_ordered_json};
use crate::catalog::writer::{
    CatalogFileReplacement, PreparedCatalogFileWrite, catalog_backup_path_for,
    format_codex_models_cache, legacy_catalog_backup_path, publish_hashed_codex_catalog_backup,
    publish_legacy_codex_catalog_backup, replace_active_codex_catalog, replace_codex_models_cache,
};
use crate::catalog::{CatalogModel, MultiAgentMode};

pub const CODEX_ACCOUNT_OBSERVED_FIELD: &str = "opencodex_account_observed_native";
pub const CODEX_ACCOUNT_SELECTORS_FIELD: &str = "opencodex_account_observed_selectors";

#[derive(Debug, Clone)]
pub struct CodexCatalogSyncOptions {
    pub codex_home: PathBuf,
    pub config_dir: PathBuf,
    pub catalog_path: PathBuf,
    pub is_default_catalog: bool,
    pub desired_enabled: bool,
    pub allow_when_desired_disabled: bool,
    pub config_file_backed: bool,
    pub disabled_models: HashSet<String>,
    /// Providers whose live probe degraded in this sync; their persisted rows on disk
    /// are preserved instead of being wiped.
    pub degraded_providers: HashSet<String>,
    /// Providers managed by this sync (`None` = all routed providers except degraded ones).
    pub managed_providers: Option<HashSet<String>>,
    /// Configured main-account public selectors for `models_cache.json` observed entries.
    pub main_selectors: Vec<String>,
    pub multi_agent_mode: MultiAgentMode,
    pub multi_agent_v2_enabled: bool,
    pub multi_agent_options: MultiAgentModeOptions,
    pub lock_config: CatalogLockConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncSkippedReason {
    DesiredDisabled,
    EmptyProbePreservedExisting,
    UnbackedRoutedRemoval,
    LockBusy,
    UnsafeLockPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedCatalogSyncResult {
    pub added: usize,
    pub path: PathBuf,
    pub catalog_written: bool,
    pub cache_written: bool,
    pub skipped_reason: Option<SyncSkippedReason>,
}

/// Synchronizes gathered routed models into `catalog.json` and `models_cache.json`
/// under the cross-engine write lock, applying multi-agent version markers strictly LAST.
pub fn sync_catalog_models(
    routed_models: &[CatalogModel],
    all_providers_degraded: bool,
    options: &CodexCatalogSyncOptions,
) -> RetainedCatalogSyncResult {
    if !options.desired_enabled && !options.allow_when_desired_disabled {
        return skipped_result(&options.catalog_path, SyncSkippedReason::DesiredDisabled);
    }

    let lock_opts = CatalogWriteOptions::new(CatalogWriteIntent::Refresh, "retained-sync")
        .with_lock_config(options.lock_config.clone());
    match with_catalog_write_serialization(&options.codex_home, &lock_opts, |permit| {
        sync_under_permit(permit, routed_models, all_providers_degraded, options)
    }) {
        CatalogSerializationOutcome::Completed(res) => res,
        CatalogSerializationOutcome::Unavailable(LockUnavailableReason::Busy) => {
            skipped_result(&options.catalog_path, SyncSkippedReason::LockBusy)
        }
        CatalogSerializationOutcome::Unavailable(_) => {
            skipped_result(&options.catalog_path, SyncSkippedReason::UnsafeLockPath)
        }
    }
}

fn is_routed_entry_for_backup(entry: &OrderedObject) -> bool {
    is_ocx_counted_routed_entry(entry)
}

fn should_preserve_existing_entry(
    entry: &OrderedObject,
    fresh_slugs: &HashSet<String>,
    options: &CodexCatalogSyncOptions,
) -> bool {
    if trusted_account_bound_native_catalog_slug(entry).is_some() {
        return true;
    }
    let slug = entry.get_str("slug").unwrap_or("");
    if !slug.is_empty() && fresh_slugs.contains(slug) {
        return false;
    }
    let Some((provider, _)) = slug.split_once('/') else {
        return entry.get_str("opencodex_catalog_kind") != Some(CODEX_NATIVE_ALIAS_CATALOG_KIND);
    };
    if entry.get_str("opencodex_catalog_kind") == Some(CODEX_CUSTOM_MODEL_CATALOG_KIND) {
        return false;
    }
    if options.degraded_providers.contains(provider) {
        return true;
    }
    if let Some(managed) = &options.managed_providers
        && managed.contains(provider)
    {
        return false;
    }
    !is_ocx_authored_routed_entry(entry)
}

fn is_observed_account_bound_native_cache_entry(obj: &OrderedObject) -> bool {
    let Some(slug) = obj.get_str("slug") else {
        return false;
    };
    if slug.is_empty() || slug.contains('/') || is_supported_native_openai_slug(slug) {
        return false;
    }
    if matches!(
        obj.get_str("opencodex_catalog_kind"),
        Some(
            CODEX_NATIVE_ALIAS_CATALOG_KIND | CODEX_CUSTOM_MODEL_CATALOG_KIND | "provider-model-v1"
        )
    ) {
        return false;
    }
    if obj.get_bool(CODEX_ACCOUNT_OBSERVED_FIELD) == Some(true) {
        return true;
    }
    let is_reserve = slug == "gpt-reserve";
    let supported_ok = obj.get_bool("supported_in_api") == Some(true)
        || (is_reserve && obj.get_bool("supported_in_api") == Some(false));
    let visibility_ok = obj.get_str("visibility") == Some("list")
        || (is_reserve && obj.get_str("visibility") == Some("hide"));
    supported_ok && visibility_ok
}

fn skipped_result(path: &Path, reason: SyncSkippedReason) -> RetainedCatalogSyncResult {
    RetainedCatalogSyncResult {
        added: 0,
        path: path.to_path_buf(),
        catalog_written: false,
        cache_written: false,
        skipped_reason: Some(reason),
    }
}

fn sync_under_permit(
    permit: &CatalogWritePermit,
    routed_models: &[CatalogModel],
    all_providers_degraded: bool,
    options: &CodexCatalogSyncOptions,
) -> RetainedCatalogSyncResult {
    let on_disk_raw = fs::read_to_string(&options.catalog_path).ok();
    let mut root = on_disk_raw
        .as_deref()
        .and_then(|s| parse_ordered_json(s).ok())
        .and_then(|v| match v {
            OrderedJson::Object(obj) => Some(obj),
            _ => None,
        })
        .unwrap_or_default();

    let existing_models: Vec<OrderedObject> = root
        .get_array("models")
        .map(|arr| arr.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default();

    // Never overwrite a valid existing catalog with an empty list on probe failure.
    if routed_models.is_empty() && all_providers_degraded && !existing_models.is_empty() {
        return skipped_result(
            &options.catalog_path,
            SyncSkippedReason::EmptyProbePreservedExisting,
        );
    }

    // Publish pristine backup once if on-disk catalog has no routed or combo-alias entries yet.
    if let Some(raw) = &on_disk_raw
        && !existing_models.iter().any(is_routed_entry_for_backup)
        && !existing_models.is_empty()
    {
        let hashed = PreparedCatalogFileWrite {
            path: catalog_backup_path_for(&options.config_dir, &options.catalog_path),
            content: raw.clone(),
        };
        let _ = publish_hashed_codex_catalog_backup(permit, &options.codex_home, &hashed);
        if options.is_default_catalog {
            let legacy = PreparedCatalogFileWrite {
                path: legacy_catalog_backup_path(&options.config_dir),
                content: raw.clone(),
            };
            let _ = publish_legacy_codex_catalog_backup(permit, &options.codex_home, &legacy);
        }
    }

    let template = find_supported_native_template(&root, &existing_models).cloned();
    let fresh_slugs: HashSet<String> = routed_models
        .iter()
        .map(CatalogModel::catalog_slug)
        .filter(|slug| !options.disabled_models.contains(slug))
        .collect();

    let mut merged: Vec<OrderedObject> = existing_models
        .into_iter()
        .filter(|e| should_preserve_existing_entry(e, &fresh_slugs, options))
        .collect();

    let mut added = 0usize;
    for model in routed_models {
        let slug = model.catalog_slug();
        if options.disabled_models.contains(&slug) {
            continue;
        }
        let entry = derive_routed_catalog_entry(template.as_ref(), model);
        merged.push(entry);
        added += 1;
    }

    let mut seen_slugs = HashSet::new();
    merged.retain(|entry| {
        let slug = entry.get_str("slug").unwrap_or("").to_owned();
        slug.is_empty() || seen_slugs.insert(slug)
    });
    for entry in &mut merged {
        if let Some(slug) = entry.get_str("slug").map(ToOwned::to_owned)
            && options.disabled_models.contains(&slug)
        {
            entry.insert("visibility", OrderedJson::string("hide"));
        }
    }

    // Strictly LAST: apply multi-agent version markers after all filtering & cleanup.
    apply_multi_agent_mode(
        &mut merged,
        options.multi_agent_mode,
        options.multi_agent_v2_enabled,
        &options.multi_agent_options,
    );

    root.insert(
        "models",
        OrderedJson::Array(merged.into_iter().map(OrderedJson::Object).collect()),
    );
    let Ok(content) = OrderedJson::Object(root).to_pretty_json_with_newline() else {
        return skipped_result(&options.catalog_path, SyncSkippedReason::UnsafeLockPath);
    };

    let prepared = PreparedCatalogFileWrite {
        path: options.catalog_path.clone(),
        content,
    };
    let catalog_written = match replace_active_codex_catalog(
        permit,
        &options.codex_home,
        &prepared,
        options.config_file_backed,
        None,
    ) {
        Ok(CatalogFileReplacement::Written) => true,
        Ok(CatalogFileReplacement::Unchanged) => false,
        Ok(CatalogFileReplacement::RefusedEmptyOverwrite) => {
            return skipped_result(
                &options.catalog_path,
                SyncSkippedReason::EmptyProbePreservedExisting,
            );
        }
        Ok(CatalogFileReplacement::RefusedUnbackedRoutedClear) => {
            return skipped_result(
                &options.catalog_path,
                SyncSkippedReason::UnbackedRoutedRemoval,
            );
        }
        Err(_) => return skipped_result(&options.catalog_path, SyncSkippedReason::UnsafeLockPath),
    };

    let cache_outcome = invalidate_codex_models_cache_with_permit(
        permit,
        &options.codex_home,
        &options.catalog_path,
        &options.main_selectors,
    );
    RetainedCatalogSyncResult {
        added,
        path: options.catalog_path.clone(),
        catalog_written,
        cache_written: cache_outcome == CodexCacheInvalidationOutcome::Written,
        skipped_reason: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexCacheInvalidationOutcome {
    Written,
    Unchanged,
    MissingCatalog,
    Failed,
}

/// Writes `<codexHome>/models_cache.json` with exact TS key order and hidden
/// account-observed model preservation (`invalidateCodexModelsCacheWithPermitOutcome`).
pub fn invalidate_codex_models_cache_with_permit(
    permit: &CatalogWritePermit,
    owning_codex_home: &Path,
    catalog_path: &Path,
    main_selectors: &[String],
) -> CodexCacheInvalidationOutcome {
    let Ok(raw_catalog) = fs::read_to_string(catalog_path) else {
        return CodexCacheInvalidationOutcome::MissingCatalog;
    };
    let Ok(parsed_catalog) = parse_ordered_json(&raw_catalog) else {
        return CodexCacheInvalidationOutcome::Failed;
    };
    let Some(mut models) = parsed_catalog
        .as_object()
        .and_then(|obj| obj.get_array("models"))
        .map(|arr| arr.to_vec())
    else {
        return CodexCacheInvalidationOutcome::Failed;
    };

    let existing_slugs: HashSet<String> = models
        .iter()
        .filter_map(|m| m.as_object()?.get_str("slug").map(ToOwned::to_owned))
        .collect();

    let cache_path = owning_codex_home.join("models_cache.json");
    if let Ok(raw_cache) = fs::read_to_string(&cache_path)
        && let Ok(parsed_cache) = parse_ordered_json(&raw_cache)
        && let Some(cached_models) = parsed_cache
            .as_object()
            .and_then(|obj| obj.get_array("models"))
    {
        let mut seen_observed = HashSet::new();
        for item in cached_models {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if !is_observed_account_bound_native_cache_entry(obj) {
                continue;
            }
            let slug = obj.get_str("slug").unwrap_or("");
            if existing_slugs.contains(slug) || !seen_observed.insert(slug.to_owned()) {
                continue;
            }
            let mut preserved = obj.clone();
            preserved.insert("visibility", OrderedJson::string("hide"));
            preserved.insert(CODEX_ACCOUNT_OBSERVED_FIELD, OrderedJson::Bool(true));
            preserved.insert(
                CODEX_ACCOUNT_SELECTORS_FIELD,
                OrderedJson::Array(main_selectors.iter().map(OrderedJson::string).collect()),
            );
            models.push(OrderedJson::Object(preserved));
        }
    }

    let Ok(content) = format_codex_models_cache(models) else {
        return CodexCacheInvalidationOutcome::Failed;
    };
    let prepared = PreparedCatalogFileWrite {
        path: cache_path,
        content,
    };
    match replace_codex_models_cache(permit, owning_codex_home, &prepared) {
        Ok(CatalogFileReplacement::Written) => CodexCacheInvalidationOutcome::Written,
        Ok(CatalogFileReplacement::Unchanged) => CodexCacheInvalidationOutcome::Unchanged,
        _ => CodexCacheInvalidationOutcome::Failed,
    }
}

/// Acquires the catalog write lock (`intent: Cache`) and updates `models_cache.json`.
pub fn invalidate_codex_models_cache(
    owning_codex_home: &Path,
    catalog_path: &Path,
    main_selectors: &[String],
    lock_config: &CatalogLockConfig,
) -> CodexCacheInvalidationOutcome {
    let lock_opts = CatalogWriteOptions::new(CatalogWriteIntent::Cache, "cache-invalidate")
        .with_lock_config(lock_config.clone());
    match with_catalog_write_serialization(owning_codex_home, &lock_opts, |permit| {
        invalidate_codex_models_cache_with_permit(
            permit,
            owning_codex_home,
            catalog_path,
            main_selectors,
        )
    }) {
        CatalogSerializationOutcome::Completed(outcome) => outcome,
        CatalogSerializationOutcome::Unavailable(_) => CodexCacheInvalidationOutcome::Failed,
    }
}
