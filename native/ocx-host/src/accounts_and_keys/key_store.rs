use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::accounts_and_keys::atomic_io::{random_uuid_v4, sha256_hex};
pub use crate::accounts_and_keys::key_migration::{
    restore_provider_key_from_keychain, store_provider_key_in_keychain,
};
use crate::accounts_and_keys::keychain::KeychainBackend;
use crate::secret::SecretString;

pub const KEYCHAIN_REFERENCE_PREFIX: &str = "keychain:";
pub const GCP_CREDENTIAL_MARKER_PREFIX: &str = "gcp-sa:";
pub const JEV_PROVIDER_ID: &str = "jev";
pub const JEV_CANONICAL_API_URL: &str = "https://api.typesafe.ai/v1/systemone";
pub const JEV_DEFAULT_MODEL: &str = "jev-latest";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKeyStoreKind {
    Keychain,
    GcpSa,
    Env,
    Inline,
    Mixed,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyPauseDetails {
    pub reason: String,
    pub paused_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyPoolEntry {
    pub id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_details: Option<ApiKeyPauseDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ManagedProviderRow {
    #[serde(default)]
    pub adapter: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub live_models: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_key_pool: Vec<ApiKeyPoolEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_selection_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default)]
    pub auto_pause_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pause_fence: Option<String>,
}

fn default_auth_mode() -> String {
    "key".to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ManagedProvidersConfig {
    #[serde(default)]
    pub default_provider: String,
    #[serde(default)]
    pub providers: BTreeMap<String, ManagedProviderRow>,
    #[serde(default)]
    pub combos: BTreeMap<String, ManagedComboRow>,
    #[serde(default)]
    pub custom_models: BTreeMap<String, ManagedCustomModelRow>,
    #[serde(default)]
    pub shadow_follow_targets: Vec<String>,
    #[serde(default)]
    pub context_caps: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ManagedComboRow {
    #[serde(default)]
    pub targets: Vec<ManagedComboTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ManagedComboTarget {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ManagedCustomModelRow {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MaskedApiKeyView {
    pub id: String,
    pub masked_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub disabled: bool,
    pub active: bool,
    pub store_kind: ProviderKeyStoreKind,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PauseApiKeyResult {
    pub ok: bool,
    pub id: String,
    pub paused: bool,
    pub active_changed: bool,
    pub active_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AutoPauseGuard {
    pub fence: String,
    pub expected_reference: String,
    pub expected_pause_revision: Option<String>,
    pub expected_resolved_secret: SecretString,
    pub details: ApiKeyPauseDetails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeychainOpError {
    NotFound(String),
    BadRequest(String),
    Unavailable(String),
}

impl KeychainOpError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound(_) => 404,
            Self::BadRequest(_) => 400,
            Self::Unavailable(_) => 503,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(m) | Self::BadRequest(m) | Self::Unavailable(m) => m,
        }
    }
}

pub fn is_keychain_reference(value: &str) -> bool {
    keychain_account(value).is_some()
}

pub fn is_gcp_credential_marker(value: &str) -> bool {
    gcp_marker_account(value).is_some()
}

pub fn is_env_reference(value: &str) -> bool {
    env_reference_name(value).is_some()
}

pub fn env_reference_name(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Some(rest);
        }
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('$')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Some(rest);
    }
    None
}

pub fn is_inline_api_key(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('$')
        && !trimmed.starts_with(KEYCHAIN_REFERENCE_PREFIX)
        && !trimmed.starts_with(GCP_CREDENTIAL_MARKER_PREFIX)
}

pub fn keychain_account(reference: &str) -> Option<&str> {
    reference
        .trim()
        .strip_prefix(KEYCHAIN_REFERENCE_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn gcp_marker_account(marker: &str) -> Option<&str> {
    marker
        .trim()
        .strip_prefix(GCP_CREDENTIAL_MARKER_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn keychain_reference_belongs_to_provider(reference: &str, provider: &str) -> bool {
    let Some(account) = keychain_account(reference) else {
        return false;
    };
    account == provider
        || account
            .strip_prefix(provider)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
}

pub fn is_gcp_credential_material(raw: &str) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    matches!(
        obj.get("type").and_then(|v| v.as_str()),
        Some("service_account" | "authorized_user" | "external_account")
    )
}

pub fn single_key_store_kind(value: &str) -> ProviderKeyStoreKind {
    if is_keychain_reference(value) {
        ProviderKeyStoreKind::Keychain
    } else if is_gcp_credential_marker(value) {
        ProviderKeyStoreKind::GcpSa
    } else if is_env_reference(value) {
        ProviderKeyStoreKind::Env
    } else if !value.trim().is_empty() {
        ProviderKeyStoreKind::Inline
    } else {
        ProviderKeyStoreKind::None
    }
}

pub fn provider_key_store_kind(provider: &ManagedProviderRow) -> ProviderKeyStoreKind {
    let mut seen: Option<ProviderKeyStoreKind> = None;
    let iter = provider
        .api_key
        .iter()
        .chain(provider.api_key_pool.iter().map(|e| &e.key));
    for raw in iter {
        let kind = single_key_store_kind(raw);
        if kind == ProviderKeyStoreKind::None {
            continue;
        }
        match &seen {
            None => seen = Some(kind),
            Some(prev) if *prev == kind => {}
            Some(_) => return ProviderKeyStoreKind::Mixed,
        }
    }
    seen.unwrap_or(ProviderKeyStoreKind::None)
}

/// Resolve only inline literals or `$ENV`/`${ENV}` references without touching the OS keychain.
pub fn resolve_inline_or_env_api_key(
    raw: &str,
    env_snapshot: &HashMap<String, String>,
) -> Option<SecretString> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_keychain_reference(trimmed) || is_gcp_credential_marker(trimmed) {
        return None;
    }
    if let Some(var_name) = env_reference_name(trimmed) {
        return env_snapshot
            .get(var_name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(SecretString::new);
    }
    Some(SecretString::new(trimmed))
}

pub fn resolve_api_key_reference(
    raw: &str,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
) -> Option<SecretString> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(account) = keychain_account(trimmed) {
        return keychain
            .get_password(account)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .map(SecretString::new);
    }
    if let Some(account) = gcp_marker_account(trimmed) {
        return keychain
            .get_password(account)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .map(SecretString::new);
    }
    if let Some(var_name) = env_reference_name(trimmed) {
        return env_snapshot
            .get(var_name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(SecretString::new);
    }
    Some(SecretString::new(trimmed))
}

/// Resolve a JEV decision service API key obeying strict hosted vs self-hosted isolation.
pub fn resolve_jev_api_key(
    config: &ManagedProvidersConfig,
    decision_provider: &str,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
) -> Result<Option<SecretString>, String> {
    let configured = config.providers.get(decision_provider);
    if configured.is_some_and(|p| p.disabled) {
        return Ok(None);
    }
    if decision_provider == JEV_PROVIDER_ID {
        let canonical = configured.is_some_and(|p| {
            p.adapter == "jev-decision"
                && p.auth_mode == "key"
                && (p.base_url.trim().is_empty()
                    || p.base_url.trim().trim_end_matches('/') == JEV_CANONICAL_API_URL)
        });
        if canonical && let Some(raw) = configured.and_then(|p| p.api_key.as_deref()) {
            let trimmed = raw.trim();
            if !is_gcp_credential_marker(trimmed)
                && (!is_keychain_reference(trimmed)
                    || keychain_reference_belongs_to_provider(trimmed, JEV_PROVIDER_ID))
                && let Some(secret) = resolve_api_key_reference(trimmed, env_snapshot, keychain)
            {
                return Ok(Some(secret));
            }
        }
        for fallback in ["TYPESAFE_API_KEY", "JEV_API_KEY"] {
            if let Some(val) = env_snapshot
                .get(fallback)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                return Ok(Some(SecretString::new(val)));
            }
        }
        return Ok(None);
    }

    let Some(row) = configured else {
        return Ok(None);
    };
    if row.adapter != "jev-decision" || row.auth_mode != "key" {
        return Err(format!(
            "decisionProvider \"{decision_provider}\" is not a configured decision service"
        ));
    }
    let Some(raw) = row.api_key.as_deref() else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if is_gcp_credential_marker(trimmed) {
        return Err(
            "self-hosted jev-decision provider cannot reference gcp-sa credentials".to_owned(),
        );
    }
    if let Some(env_name) = env_reference_name(trimmed)
        && matches!(env_name, "TYPESAFE_API_KEY" | "JEV_API_KEY")
    {
        return Err(
            "self-hosted jev-decision provider cannot reference TypeSafe env keys".to_owned(),
        );
    }
    if is_keychain_reference(trimmed)
        && !keychain_reference_belongs_to_provider(trimmed, decision_provider)
    {
        return Err(format!(
            "self-hosted jev-decision provider \"{decision_provider}\" cannot reference foreign keychain account"
        ));
    }
    Ok(resolve_api_key_reference(trimmed, env_snapshot, keychain))
}

pub fn is_provider_api_key_paused(provider: &ManagedProviderRow, active_ref: Option<&str>) -> bool {
    if matches!(provider.auth_mode.as_str(), "oauth" | "forward" | "local") {
        return false;
    }
    if provider.api_key_pool.is_empty() {
        return false;
    }
    if provider.api_key_pool.iter().all(|e| e.disabled) {
        return true;
    }
    let target = active_ref.or(provider.api_key.as_deref());
    let Some(target) = target else {
        return false;
    };
    let matches_disabled = provider
        .api_key_pool
        .iter()
        .any(|e| e.key == target && e.disabled);
    let has_enabled_dup = provider
        .api_key_pool
        .iter()
        .any(|e| e.key == target && !e.disabled);
    matches_disabled && !has_enabled_dup
}

pub fn set_provider_api_key_paused(
    provider: &mut ManagedProviderRow,
    id: &str,
    paused: bool,
    automatic: Option<&AutoPauseGuard>,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
) -> PauseApiKeyResult {
    if provider.api_key_pool.is_empty()
        && let Some(active) = provider.api_key.clone()
    {
        let seeded_id = sha256_hex(active.as_bytes())[..8].to_owned();
        provider.api_key_pool.push(ApiKeyPoolEntry {
            id: seeded_id,
            key: active,
            label: None,
            disabled: false,
            pause_revision: None,
            pause_details: None,
        });
    }
    let Some(idx) = provider.api_key_pool.iter().position(|e| e.id == id) else {
        return PauseApiKeyResult {
            ok: false,
            id: id.to_owned(),
            paused,
            active_changed: false,
            active_id: active_pool_entry_id(provider),
            reason: Some("key_not_found".to_owned()),
        };
    };

    if let Some(guard) = automatic {
        let entry = &provider.api_key_pool[idx];
        let resolved = resolve_api_key_reference(&entry.key, env_snapshot, keychain);
        let fence_ok = provider.auto_pause_enabled
            && provider.auto_pause_fence.as_deref() == Some(guard.fence.as_str())
            && !entry.disabled
            && entry.key == guard.expected_reference
            && entry.pause_revision == guard.expected_pause_revision
            && resolved.as_ref() == Some(&guard.expected_resolved_secret);
        if !fence_ok {
            return PauseApiKeyResult {
                ok: false,
                id: id.to_owned(),
                paused: entry.disabled,
                active_changed: false,
                active_id: active_pool_entry_id(provider),
                reason: Some("auto_pause_fence_mismatch".to_owned()),
            };
        }
        provider.api_key_pool[idx].pause_details = Some(guard.details.clone());
    } else {
        provider.api_key_pool[idx].pause_details = None;
    }

    provider.api_key_pool[idx].disabled = paused;
    provider.api_key_pool[idx].pause_revision = Some(random_uuid_v4());
    let prev_active = provider.api_key.clone();
    let entry_key = provider.api_key_pool[idx].key.clone();

    if paused {
        let is_active = provider.api_key.as_deref() == Some(entry_key.as_str());
        let has_enabled_dup = provider
            .api_key_pool
            .iter()
            .any(|e| e.key == entry_key && !e.disabled);
        if is_active && !has_enabled_dup {
            let n = provider.api_key_pool.len();
            let next_key = (1..n)
                .map(|offset| &provider.api_key_pool[(idx + offset) % n])
                .find(|e| !e.disabled)
                .map(|e| e.key.clone());
            provider.api_key = next_key;
        }
    } else {
        let active_missing_or_disabled = match provider.api_key.as_deref() {
            None => true,
            Some(cur) => !provider
                .api_key_pool
                .iter()
                .any(|e| e.key == cur && !e.disabled),
        };
        if active_missing_or_disabled {
            provider.api_key = Some(entry_key);
        }
    }

    provider.api_key_selection_revision = Some(random_uuid_v4());
    PauseApiKeyResult {
        ok: true,
        id: id.to_owned(),
        paused,
        active_changed: provider.api_key != prev_active,
        active_id: active_pool_entry_id(provider),
        reason: None,
    }
}

pub fn active_pool_entry_id(provider: &ManagedProviderRow) -> Option<String> {
    let active = provider.api_key.as_deref()?;
    provider
        .api_key_pool
        .iter()
        .find(|e| e.key == active && !e.disabled)
        .or_else(|| provider.api_key_pool.iter().find(|e| e.key == active))
        .map(|e| e.id.clone())
}

pub fn mask_api_key_for_display(raw: &str) -> String {
    if is_keychain_reference(raw) || is_gcp_credential_marker(raw) || is_env_reference(raw) {
        return raw.to_owned();
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

pub fn list_provider_api_keys(
    provider: &ManagedProviderRow,
) -> (Option<String>, Vec<MaskedApiKeyView>) {
    let active_id = active_pool_entry_id(provider);
    let rows = provider
        .api_key_pool
        .iter()
        .map(|entry| MaskedApiKeyView {
            id: entry.id.clone(),
            masked_key: mask_api_key_for_display(&entry.key),
            label: entry.label.clone(),
            disabled: entry.disabled,
            active: active_id.as_deref() == Some(entry.id.as_str()),
            store_kind: single_key_store_kind(&entry.key),
        })
        .collect();
    (active_id, rows)
}
