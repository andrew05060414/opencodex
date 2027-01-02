use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use hyper::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{
    is_valid_provider_name, query_param, read_file_no_symlink, write_file_atomic_private,
};
use crate::accounts_and_keys::key_failover::ApiKeyFailoverStore;
use crate::accounts_and_keys::key_store::{
    ManagedProviderRow, ManagedProvidersConfig, gcp_marker_account, is_gcp_credential_marker,
    is_keychain_reference, keychain_account, keychain_reference_belongs_to_provider,
};
use crate::accounts_and_keys::keychain::KeychainBackend;
use crate::management::{RespBody, json_response};

pub const PROVIDER_DELETE_JOURNAL_FILE: &str = "provider-delete-journal.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderDeleteStage {
    Intent,
    ConfigCommitted,
    OauthReleased,
    CredentialsCleaned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDeleteJournal {
    pub version: u32,
    pub provider: String,
    pub oauth_slot: String,
    pub fallback_default: Option<String>,
    pub credential_accounts: Vec<String>,
    pub stage: ProviderDeleteStage,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDeleteOutcome {
    pub fallback_default: Option<String>,
    pub dropped_custom_models: usize,
    pub dependent_shadow_intercept: Option<String>,
    pub oauth_released: bool,
    pub cleaned_accounts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderDeleteError {
    NotFound,
    LastProvider,
    DependentCombos(Vec<String>),
    Storage(String),
}

pub trait OAuthSlotReleaser {
    fn oauth_slot_for(&self, provider: &str) -> String {
        match provider {
            "kimi-responses" => "kimi".to_owned(),
            other => other.to_owned(),
        }
    }
    fn release_oauth_slot(&mut self, slot: &str) -> Result<bool, String>;
}

#[derive(Default)]
pub struct InMemoryOAuthSlotReleaser {
    pub active_slots: HashSet<String>,
    pub released_log: Vec<String>,
}

impl OAuthSlotReleaser for InMemoryOAuthSlotReleaser {
    fn release_oauth_slot(&mut self, slot: &str) -> Result<bool, String> {
        let existed = self.active_slots.remove(slot);
        if existed {
            self.released_log.push(slot.to_owned());
        }
        Ok(existed)
    }
}

pub fn provider_uses_oauth_login(row: &ManagedProviderRow) -> bool {
    row.auth_mode == "oauth"
}

fn collect_provider_credential_accounts(
    provider_name: &str,
    row: &ManagedProviderRow,
) -> Vec<String> {
    let mut set = HashSet::new();
    for raw in row
        .api_key
        .iter()
        .chain(row.api_key_pool.iter().map(|e| &e.key))
    {
        if is_keychain_reference(raw)
            && keychain_reference_belongs_to_provider(raw, provider_name)
            && let Some(acc) = keychain_account(raw)
        {
            set.insert(acc.to_owned());
        } else if is_gcp_credential_marker(raw)
            && let Some(acc) = gcp_marker_account(raw)
        {
            set.insert(acc.to_owned());
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

fn retained_credential_accounts(config: &ManagedProvidersConfig) -> HashSet<String> {
    let mut out = HashSet::new();
    for (prov, row) in &config.providers {
        for acc in collect_provider_credential_accounts(prov, row) {
            out.insert(acc);
        }
    }
    out
}

fn dependent_combos_for_provider(config: &ManagedProvidersConfig, name: &str) -> Vec<String> {
    let mut out: Vec<String> = config
        .combos
        .iter()
        .filter(|(_, combo)| {
            combo.decision_provider.as_deref() == Some(name)
                || combo.targets.iter().any(|t| t.provider == name)
        })
        .map(|(id, _)| id.clone())
        .collect();
    out.sort();
    out
}

pub fn journal_path(home_dir: &Path) -> PathBuf {
    home_dir.join(PROVIDER_DELETE_JOURNAL_FILE)
}

pub fn read_pending_delete_journal(
    home_dir: &Path,
) -> Result<Option<ProviderDeleteJournal>, String> {
    let path = journal_path(home_dir);
    let Some(bytes) = read_file_no_symlink(&path)? else {
        return Ok(None);
    };
    let doc: ProviderDeleteJournal =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid delete journal: {e}"))?;
    Ok(Some(doc))
}

fn save_journal(home_dir: &Path, journal: &ProviderDeleteJournal) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(journal).map_err(|e| format!("serialize delete journal: {e}"))?;
    write_file_atomic_private(&journal_path(home_dir), &bytes)
}

fn clear_journal(home_dir: &Path) -> Result<(), String> {
    let path = journal_path(home_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("remove delete journal failed: {err}")),
    }
}

/// Crash-safe multi-store `DELETE /api/providers`:
/// 1. Persists `ProviderDeleteJournal` (`Intent`) before mutating any store.
/// 2. Removes provider from config, promotes `fallback_default`, drops custom models/context caps.
/// 3. Releases OAuth credential slot only when no remaining OAuth row uses that slot.
/// 4. Cleans only unreferenced GCP/keychain credential entries and clears cooldowns.
/// 5. Removes journal on completion.
///
/// `crash_hook` is an optional test seam invoked after each stage transition to simulate crashes.
#[allow(clippy::too_many_arguments)]
pub fn delete_provider_crash_safe<FPersist, FCrash>(
    home_dir: &Path,
    config: &mut ManagedProvidersConfig,
    name: &str,
    keychain: &dyn KeychainBackend,
    oauth: &mut dyn OAuthSlotReleaser,
    cooldowns: &mut ApiKeyFailoverStore,
    now_ms: i64,
    mut persist_config: FPersist,
    mut crash_hook: FCrash,
) -> Result<ProviderDeleteOutcome, ProviderDeleteError>
where
    FPersist: FnMut(&ManagedProvidersConfig) -> Result<(), String>,
    FCrash: FnMut(ProviderDeleteStage) -> Result<(), String>,
{
    if !is_valid_provider_name(name) || !config.providers.contains_key(name) {
        return Err(ProviderDeleteError::NotFound);
    }
    let fallback_default = if config.default_provider == name {
        let replacement = config
            .providers
            .iter()
            .find(|(k, v)| k.as_str() != name && !v.disabled)
            .map(|(k, _)| k.clone());
        if replacement.is_none() {
            return Err(ProviderDeleteError::LastProvider);
        }
        replacement
    } else {
        None
    };

    let deps = dependent_combos_for_provider(config, name);
    if !deps.is_empty() {
        return Err(ProviderDeleteError::DependentCombos(deps));
    }

    let shadow_dep = config
        .shadow_follow_targets
        .iter()
        .find(|t| t.starts_with(&format!("{name}/")) || t.as_str() == name)
        .cloned();
    let accounts = collect_provider_credential_accounts(name, &config.providers[name]);
    let oauth_slot = oauth.oauth_slot_for(name);

    let mut journal = ProviderDeleteJournal {
        version: 1,
        provider: name.to_owned(),
        oauth_slot,
        fallback_default: fallback_default.clone(),
        credential_accounts: accounts,
        stage: ProviderDeleteStage::Intent,
        started_at_ms: now_ms,
    };
    save_journal(home_dir, &journal).map_err(ProviderDeleteError::Storage)?;
    crash_hook(ProviderDeleteStage::Intent).map_err(ProviderDeleteError::Storage)?;

    execute_journal_from_stage(
        home_dir,
        config,
        &mut journal,
        shadow_dep,
        keychain,
        oauth,
        cooldowns,
        now_ms,
        &mut persist_config,
        &mut crash_hook,
    )
    .map_err(ProviderDeleteError::Storage)
}

/// Resumes an interrupted multi-store provider deletion journal on restart so a provider is
/// never left half-deleted across config, OAuth, and GCP/keychain stores.
pub fn resume_pending_provider_delete<FPersist>(
    home_dir: &Path,
    config: &mut ManagedProvidersConfig,
    keychain: &dyn KeychainBackend,
    oauth: &mut dyn OAuthSlotReleaser,
    cooldowns: &mut ApiKeyFailoverStore,
    now_ms: i64,
    mut persist_config: FPersist,
) -> Result<Option<ProviderDeleteOutcome>, String>
where
    FPersist: FnMut(&ManagedProvidersConfig) -> Result<(), String>,
{
    let Some(mut journal) = read_pending_delete_journal(home_dir)? else {
        return Ok(None);
    };
    let outcome = execute_journal_from_stage(
        home_dir,
        config,
        &mut journal,
        None,
        keychain,
        oauth,
        cooldowns,
        now_ms,
        &mut persist_config,
        &mut |_| Ok(()),
    )?;
    Ok(Some(outcome))
}

#[allow(clippy::too_many_arguments)]
fn execute_journal_from_stage<FPersist, FCrash>(
    home_dir: &Path,
    config: &mut ManagedProvidersConfig,
    journal: &mut ProviderDeleteJournal,
    shadow_dep: Option<String>,
    keychain: &dyn KeychainBackend,
    oauth: &mut dyn OAuthSlotReleaser,
    cooldowns: &mut ApiKeyFailoverStore,
    now_ms: i64,
    persist_config: &mut FPersist,
    crash_hook: &mut FCrash,
) -> Result<ProviderDeleteOutcome, String>
where
    FPersist: FnMut(&ManagedProvidersConfig) -> Result<(), String>,
    FCrash: FnMut(ProviderDeleteStage) -> Result<(), String>,
{
    let name = journal.provider.clone();
    let mut dropped_custom_models = 0usize;

    if journal.stage == ProviderDeleteStage::Intent {
        // Mutate a clone first so a persist_config failure never corrupts the live in-memory config.
        let mut next_config = config.clone();
        if let Some(fb) = journal.fallback_default.as_ref()
            && next_config.default_provider == name
        {
            next_config.default_provider = fb.clone();
        }
        next_config.providers.remove(&name);
        let before_custom = next_config.custom_models.len();
        next_config
            .custom_models
            .retain(|_, row| row.provider != name);
        dropped_custom_models = before_custom.saturating_sub(next_config.custom_models.len());
        next_config.context_caps.remove(&name);
        next_config
            .shadow_follow_targets
            .retain(|t| !t.starts_with(&format!("{name}/")) && t != &name);
        persist_config(&next_config)?;
        *config = next_config;
        journal.stage = ProviderDeleteStage::ConfigCommitted;
        save_journal(home_dir, journal)?;
        crash_hook(ProviderDeleteStage::ConfigCommitted)?;
    }

    let mut oauth_released = false;
    if matches!(
        journal.stage,
        ProviderDeleteStage::Intent | ProviderDeleteStage::ConfigCommitted
    ) {
        let slot_retained = config.providers.iter().any(|(row_name, row)| {
            oauth.oauth_slot_for(row_name) == journal.oauth_slot && provider_uses_oauth_login(row)
        });
        if !slot_retained {
            oauth_released = oauth.release_oauth_slot(&journal.oauth_slot)?;
        }
        journal.stage = ProviderDeleteStage::OauthReleased;
        save_journal(home_dir, journal)?;
        crash_hook(ProviderDeleteStage::OauthReleased)?;
    }

    let mut cleaned_accounts = Vec::new();
    if matches!(
        journal.stage,
        ProviderDeleteStage::Intent
            | ProviderDeleteStage::ConfigCommitted
            | ProviderDeleteStage::OauthReleased
    ) {
        let retained = retained_credential_accounts(config);
        for acc in &journal.credential_accounts {
            if !retained.contains(acc) {
                keychain.delete_password(acc)?;
                cleaned_accounts.push(acc.clone());
            }
        }
        cooldowns.clear_provider(&name);
        cooldowns.flush_to_disk(now_ms)?;
        journal.stage = ProviderDeleteStage::CredentialsCleaned;
        save_journal(home_dir, journal)?;
        crash_hook(ProviderDeleteStage::CredentialsCleaned)?;
    }

    clear_journal(home_dir)?;
    Ok(ProviderDeleteOutcome {
        fallback_default: journal.fallback_default.clone(),
        dropped_custom_models,
        dependent_shadow_intercept: shadow_dep,
        oauth_released,
        cleaned_accounts,
    })
}

/// HTTP handler for `DELETE /api/providers?name=<provider>`.
#[allow(clippy::too_many_arguments)]
pub fn handle_delete_provider_route<FPersist>(
    method: &Method,
    path: &str,
    query: Option<&str>,
    home_dir: &Path,
    config: &mut ManagedProvidersConfig,
    keychain: &dyn KeychainBackend,
    oauth: &mut dyn OAuthSlotReleaser,
    cooldowns: &mut ApiKeyFailoverStore,
    now_ms: i64,
    persist_config: FPersist,
) -> Option<Response<RespBody>>
where
    FPersist: FnMut(&ManagedProvidersConfig) -> Result<(), String>,
{
    if *method != Method::DELETE || path != "/api/providers" {
        return None;
    }
    let name = query_param(query, "name")
        .unwrap_or_default()
        .trim()
        .to_owned();
    match delete_provider_crash_safe(
        home_dir,
        config,
        &name,
        keychain,
        oauth,
        cooldowns,
        now_ms,
        persist_config,
        |_| Ok(()),
    ) {
        Ok(outcome) => {
            let mut body = json!({
                "success": true,
                "catalogRefresh": { "status": "ok" },
            });
            if let Some(fb) = outcome.fallback_default {
                body["defaultProvider"] = json!(fb);
            }
            if outcome.dropped_custom_models > 0 {
                body["droppedCustomModels"] = json!(outcome.dropped_custom_models);
            }
            if let Some(shadow) = outcome.dependent_shadow_intercept {
                body["dependentShadowIntercept"] = json!(shadow);
            }
            Some(json_response(StatusCode::OK, &body))
        }
        Err(ProviderDeleteError::NotFound) => Some(json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown provider" }),
        )),
        Err(ProviderDeleteError::LastProvider) => Some(json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": "cannot delete the default provider when no enabled replacement remains",
                "code": "last_provider",
            }),
        )),
        Err(ProviderDeleteError::DependentCombos(combos)) => Some(json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": format!("cannot delete provider \"{name}\" while combos depend on it"),
                "code": "provider_has_dependent_combos",
                "combos": combos,
            }),
        )),
        Err(ProviderDeleteError::Storage(msg)) => Some(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": crate::secret::redact_text(&msg) }),
        )),
    }
}
