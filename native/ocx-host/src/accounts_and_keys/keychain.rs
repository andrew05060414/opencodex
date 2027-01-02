use std::collections::HashMap;
use std::sync::Mutex;

use hyper::{Method, Response, StatusCode};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{is_valid_provider_name, parse_json_object, query_param};
use crate::accounts_and_keys::key_store::{
    ManagedProvidersConfig, provider_key_store_kind, restore_provider_key_from_keychain,
    store_provider_key_in_keychain,
};
use crate::management::{RespBody, json_response};

pub const PROVIDER_KEYCHAIN_SERVICE: &str = "opencodex-provider-api-keys";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeychainProbeResult {
    pub available: bool,
    pub reason: Option<String>,
}

pub trait KeychainBackend: Send + Sync {
    fn probe(&self) -> KeychainProbeResult;
    fn get_password(&self, account: &str) -> Result<Option<String>, String>;
    fn set_password(&self, account: &str, secret: &str) -> Result<(), String>;
    fn delete_password(&self, account: &str) -> Result<(), String>;
}

#[derive(Default)]
pub struct InMemoryKeychain {
    entries: Mutex<HashMap<String, String>>,
    available: Mutex<Option<String>>,
    corrupt_readback: Mutex<Option<String>>,
}

impl InMemoryKeychain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_unavailable(&self, reason: Option<String>) {
        *self.available.lock().unwrap_or_else(|e| e.into_inner()) = reason;
    }

    /// Test seam: simulate a broken keychain that returns a corrupted value on read-back.
    pub fn set_corrupt_readback(&self, account: Option<String>) {
        *self
            .corrupt_readback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = account;
    }

    pub fn contains(&self, account: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(account)
    }

    pub fn count(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl KeychainBackend for InMemoryKeychain {
    fn probe(&self) -> KeychainProbeResult {
        match self
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            None => KeychainProbeResult {
                available: true,
                reason: None,
            },
            Some(reason) => KeychainProbeResult {
                available: false,
                reason: Some(reason),
            },
        }
    }

    fn get_password(&self, account: &str) -> Result<Option<String>, String> {
        if let Some(reason) = self
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(reason);
        }
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let val = guard.get(account).cloned();
        if val.is_some()
            && self
                .corrupt_readback
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(account)
        {
            return Ok(Some("__corrupted_readback__".to_owned()));
        }
        Ok(val)
    }

    fn set_password(&self, account: &str, secret: &str) -> Result<(), String> {
        if let Some(reason) = self
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(reason);
        }
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_owned(), secret.to_owned());
        Ok(())
    }

    fn delete_password(&self, account: &str) -> Result<(), String> {
        if let Some(reason) = self
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(reason);
        }
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        Ok(())
    }
}

pub struct UnavailableKeychain {
    reason: String,
}

impl UnavailableKeychain {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl KeychainBackend for UnavailableKeychain {
    fn probe(&self) -> KeychainProbeResult {
        KeychainProbeResult {
            available: false,
            reason: Some(self.reason.clone()),
        }
    }

    fn get_password(&self, _account: &str) -> Result<Option<String>, String> {
        Err(self.reason.clone())
    }

    fn set_password(&self, _account: &str, _secret: &str) -> Result<(), String> {
        Err(self.reason.clone())
    }

    fn delete_password(&self, _account: &str) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

/// 2-route `/api/providers/keychain` HTTP handler matching `src/server/management/provider-key-routes.ts`.
#[allow(clippy::too_many_arguments)]
pub fn handle_provider_keychain_route<F>(
    method: &Method,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    config: &mut ManagedProvidersConfig,
    env_snapshot: &HashMap<String, String>,
    keychain: &dyn KeychainBackend,
    persist_config: F,
) -> Option<Response<RespBody>>
where
    F: FnOnce(&ManagedProvidersConfig) -> Result<(), String>,
{
    if path != "/api/providers/keychain" {
        return None;
    }

    if *method == Method::GET {
        let name = query_param(query, "name")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !is_valid_provider_name(&name) || !config.providers.contains_key(&name) {
            return Some(json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": "unknown provider" }),
            ));
        }
        let probe = keychain.probe();
        let store = provider_key_store_kind(&config.providers[&name]);
        let mut payload = json!({
            "name": name,
            "store": store,
            "keychainAvailable": probe.available,
        });
        if !probe.available
            && let Some(reason) = probe.reason
        {
            payload["keychainUnavailableReason"] = json!(reason);
        }
        return Some(json_response(StatusCode::OK, &payload));
    }

    if *method == Method::POST {
        let Ok(obj) = parse_json_object(body) else {
            return Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "invalid JSON body" }),
            ));
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if !is_valid_provider_name(&name) || !config.providers.contains_key(&name) {
            return Some(json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": "unknown provider" }),
            ));
        }
        let action = obj.get("action").and_then(|v| v.as_str()).unwrap_or("");
        match action {
            "store" => match store_provider_key_in_keychain(
                config,
                &name,
                env_snapshot,
                keychain,
                persist_config,
            ) {
                Ok(moved) => {
                    let store = provider_key_store_kind(&config.providers[&name]);
                    Some(json_response(
                        StatusCode::OK,
                        &json!({ "ok": true, "moved": moved, "name": name, "store": store }),
                    ))
                }
                Err(err) => Some(json_response(
                    StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::BAD_REQUEST),
                    &json!({ "error": err.message() }),
                )),
            },
            "restore" => {
                match restore_provider_key_from_keychain(config, &name, keychain, persist_config) {
                    Ok(restored) => {
                        let store = provider_key_store_kind(&config.providers[&name]);
                        Some(json_response(
                            StatusCode::OK,
                            &json!({
                                "ok": true,
                                "restored": restored,
                                "name": name,
                                "store": store,
                            }),
                        ))
                    }
                    Err(err) => Some(json_response(
                        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::BAD_REQUEST),
                        &json!({ "error": err.message() }),
                    )),
                }
            }
            _ => Some(json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "action must be store or restore" }),
            )),
        }
    } else {
        None
    }
}
