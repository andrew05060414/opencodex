use std::collections::{HashMap, HashSet};

use crate::accounts_and_keys::key_store::{
    KEYCHAIN_REFERENCE_PREFIX, KeychainOpError, ManagedProvidersConfig, is_gcp_credential_marker,
    is_gcp_credential_material, is_keychain_reference, keychain_account,
    keychain_reference_belongs_to_provider, resolve_inline_or_env_api_key,
};
use crate::accounts_and_keys::keychain::KeychainBackend;

/// Move a provider's active key and plaintext pool entries into the OS keychain, verifying
/// every write by immediate read-back BEFORE mutating config references. Rolls back all
/// keychain writes on any write, read-back mismatch, or config persist failure.
pub fn store_provider_key_in_keychain<F>(
    config: &mut ManagedProvidersConfig,
    name: &str,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
    persist_config: F,
) -> Result<usize, KeychainOpError>
where
    F: FnOnce(&ManagedProvidersConfig) -> Result<(), String>,
{
    let provider = config
        .providers
        .get(name)
        .ok_or_else(|| KeychainOpError::NotFound("unknown provider".to_owned()))?;
    if matches!(provider.auth_mode.as_str(), "oauth" | "forward") {
        return Err(KeychainOpError::BadRequest(
            "provider does not use API-key auth".to_owned(),
        ));
    }
    let probe = keychain.probe();
    if !probe.available {
        let reason = probe.reason.unwrap_or_else(|| "unavailable".to_owned());
        return Err(KeychainOpError::Unavailable(format!(
            "OS keychain unavailable: {reason}"
        )));
    }

    struct WriteLog {
        account: String,
        secret: String,
        previous: Option<String>,
        done: bool,
        verified: bool,
    }

    let mut writes: Vec<WriteLog> = Vec::new();
    let mut planned_pool: Vec<(usize, String)> = Vec::new();
    let mut planned_active: Option<String> = None;

    let undo = |writes: &[WriteLog]| {
        let mut settled = HashSet::new();
        for w in writes.iter().rev() {
            if !settled.insert(w.account.as_str()) {
                continue;
            }
            if !w.done {
                continue;
            }
            let current = keychain.get_password(&w.account).ok().flatten();
            if w.verified && current.as_deref() != Some(w.secret.as_str()) {
                continue;
            }
            match &w.previous {
                None => {
                    let _ = keychain.delete_password(&w.account);
                }
                Some(prev) => {
                    let _ = keychain.set_password(&w.account, prev);
                }
            }
        }
    };

    let mut store_verified = |account: String, secret: String| -> Result<(), String> {
        let previous = keychain.get_password(&account).ok().flatten();
        writes.push(WriteLog {
            account: account.clone(),
            secret: secret.clone(),
            previous,
            done: false,
            verified: false,
        });
        keychain.set_password(&account, &secret)?;
        if let Some(last) = writes.last_mut() {
            last.done = true;
        }
        let read_back = keychain.get_password(&account)?;
        if read_back.as_deref() != Some(secret.as_str()) {
            return Err(format!("keychain read-back mismatch for {account}"));
        }
        if let Some(last) = writes.last_mut() {
            last.verified = true;
        }
        Ok(())
    };

    let pool_snapshot = provider.api_key_pool.clone();
    let active_snapshot = provider.api_key.clone();

    for (idx, entry) in pool_snapshot.iter().enumerate() {
        if is_gcp_credential_marker(&entry.key) || is_keychain_reference(&entry.key) {
            continue;
        }
        let Some(secret) = resolve_inline_or_env_api_key(&entry.key, env_snapshot) else {
            continue;
        };
        if is_gcp_credential_material(secret.expose_secret()) {
            undo(&writes);
            return Err(KeychainOpError::BadRequest(
                "GCP credential material cannot be migrated through API-key keychain".to_owned(),
            ));
        }
        let account = format!("{name}/{}", entry.id);
        if let Err(err) = store_verified(account.clone(), secret.expose_secret().to_owned()) {
            undo(&writes);
            return Err(KeychainOpError::Unavailable(format!(
                "OS keychain write failed: {err}"
            )));
        }
        planned_pool.push((idx, format!("{KEYCHAIN_REFERENCE_PREFIX}{account}")));
    }

    if let Some(active) = active_snapshot.as_deref()
        && !is_gcp_credential_marker(active)
        && !is_keychain_reference(active)
    {
        let matching_pool = pool_snapshot.iter().find(|e| e.key == active);
        if let Some(secret) = resolve_inline_or_env_api_key(active, env_snapshot) {
            if is_gcp_credential_material(secret.expose_secret()) {
                undo(&writes);
                return Err(KeychainOpError::BadRequest(
                    "GCP credential material cannot be migrated through API-key keychain"
                        .to_owned(),
                ));
            }
            if let Some(entry) = matching_pool {
                planned_active = Some(format!("{KEYCHAIN_REFERENCE_PREFIX}{name}/{}", entry.id));
            } else {
                let account = name.to_owned();
                if let Err(err) = store_verified(account.clone(), secret.expose_secret().to_owned())
                {
                    undo(&writes);
                    return Err(KeychainOpError::Unavailable(format!(
                        "OS keychain write failed: {err}"
                    )));
                }
                planned_active = Some(format!("{KEYCHAIN_REFERENCE_PREFIX}{account}"));
            }
        }
    }

    let prev_row = config.providers[name].clone();
    if let Some(row) = config.providers.get_mut(name) {
        for (idx, new_ref) in planned_pool {
            if let Some(entry) = row.api_key_pool.get_mut(idx) {
                entry.key = new_ref;
            }
        }
        if let Some(new_active) = planned_active {
            row.api_key = Some(new_active);
        }
    }

    if let Err(err) = persist_config(config) {
        config.providers.insert(name.to_owned(), prev_row);
        undo(&writes);
        return Err(KeychainOpError::Unavailable(format!(
            "config persist failed: {err}"
        )));
    }

    Ok(writes.len())
}

/// Reverse of `store_provider_key_in_keychain`: verify ownership, read every keychain
/// secret back, reject GCP credential JSON, persist plaintext config, then delete items.
pub fn restore_provider_key_from_keychain<F>(
    config: &mut ManagedProvidersConfig,
    name: &str,
    keychain: &dyn KeychainBackend,
    persist_config: F,
) -> Result<usize, KeychainOpError>
where
    F: FnOnce(&ManagedProvidersConfig) -> Result<(), String>,
{
    let provider = config
        .providers
        .get(name)
        .ok_or_else(|| KeychainOpError::NotFound("unknown provider".to_owned()))?;
    let refs: Vec<String> = provider
        .api_key
        .iter()
        .chain(provider.api_key_pool.iter().map(|e| &e.key))
        .filter(|k| is_keychain_reference(k))
        .cloned()
        .collect();

    let foreign_count = refs
        .iter()
        .filter(|r| !keychain_reference_belongs_to_provider(r, name))
        .count();
    if foreign_count > 0 {
        return Err(KeychainOpError::BadRequest(format!(
            "provider \"{name}\" references a keychain account it does not own ({foreign_count} reference(s)); config left unchanged"
        )));
    }

    let mut resolved: HashMap<String, String> = HashMap::new();
    for r in &refs {
        let Some(account) = keychain_account(r) else {
            continue;
        };
        if resolved.contains_key(account) {
            continue;
        }
        let val = keychain.get_password(account).ok().flatten();
        let Some(secret) = val.filter(|s| !s.is_empty()) else {
            return Err(KeychainOpError::Unavailable(format!(
                "OS keychain has no readable secret for {r}; config left unchanged"
            )));
        };
        if is_gcp_credential_material(&secret) {
            return Err(KeychainOpError::BadRequest(
                "GCP credentials must remain in the OS store; use a gcp-sa reference. Config left unchanged"
                    .to_owned(),
            ));
        }
        resolved.insert(account.to_owned(), secret);
    }

    let prev_row = provider.clone();
    if let Some(row) = config.providers.get_mut(name) {
        for entry in &mut row.api_key_pool {
            if let Some(acc) = keychain_account(&entry.key)
                && let Some(secret) = resolved.get(acc)
            {
                entry.key = secret.clone();
            }
        }
        if let Some(active) = row.api_key.as_deref()
            && let Some(acc) = keychain_account(active)
            && let Some(secret) = resolved.get(acc)
        {
            row.api_key = Some(secret.clone());
        }
    }

    if let Err(err) = persist_config(config) {
        config.providers.insert(name.to_owned(), prev_row);
        return Err(KeychainOpError::Unavailable(format!(
            "config persist failed: {err}"
        )));
    }

    for account in resolved.keys() {
        let _ = keychain.delete_password(account);
    }
    Ok(resolved.len())
}
