use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::child_ops::format_iso8601_utc_ms;
use super::super::fs_io::{read_private_utf8_bounded, write_private_file_atomic};
use super::super::validation::parse_iso8601_timestamp_ms;

pub const HUB_STATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_HUB_STATE_PROVIDERS: usize = 200;
pub const MAX_HUB_STATE_SUBAGENT_MODELS: usize = 32;
pub const MAX_HUB_STATE_OAUTH_PROVIDERS: usize = 200;
pub const MAX_HUB_STATE_STRING_CHARS: usize = 200;
pub const MAX_HUB_STATE_BYTES: usize = 64 * 1024;
pub const MAX_CACHE_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HubStateAuthMode {
    Key,
    Forward,
    Oauth,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStateProvider {
    pub name: String,
    pub adapter: String,
    pub auth_mode: Option<HubStateAuthMode>,
    pub has_credential: bool,
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStateOAuthEntry {
    pub provider: String,
    pub logged_in: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStateClaudeCode {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStateDto {
    pub schema_version: u32,
    pub runtime_role: String,
    pub hub_version: String,
    pub origin: Option<String>,
    pub providers: Vec<HubStateProvider>,
    pub oauth: Vec<HubStateOAuthEntry>,
    pub subagent_models: Vec<String>,
    pub truncated: bool,
    pub claude_code: HubStateClaudeCode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStateOwner {
    pub server_url: String,
    pub api_key_id: String,
    pub connected_at: String,
}

impl HubStateOwner {
    pub fn same_owner(&self, other: &Self) -> bool {
        self.server_url == other.server_url
            && self.api_key_id == other.api_key_id
            && self.connected_at == other.connected_at
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubStateSource {
    Hub,
    Cache,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubStateError {
    NotAHub,
    Unsupported,
    Unauthorized,
    SchemaInvalid,
    ContentTypeInvalid,
    BodyTooLarge,
    Unreachable,
    RedirectRefused,
    HttpStatus(u16),
}

impl HubStateError {
    pub fn operator_reason(self) -> String {
        match self {
            Self::NotAHub => "the remote host does not publish hub state".to_owned(),
            Self::Unsupported => {
                "this hub is too old to report its state; upgrade the hub".to_owned()
            }
            Self::Unauthorized => "the hub rejected this client's data key".to_owned(),
            Self::SchemaInvalid => "the hub returned an unreadable hub-state document".to_owned(),
            Self::ContentTypeInvalid => "the hub's state response was not JSON".to_owned(),
            Self::BodyTooLarge => "the hub's state response exceeded the allowed size".to_owned(),
            Self::Unreachable => "the hub is unreachable".to_owned(),
            Self::RedirectRefused => "the hub redirected the state request".to_owned(),
            Self::HttpStatus(code) => {
                format!("the hub answered HTTP {code} to the state request")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubStateResolution {
    pub state_source: HubStateSource,
    pub state: Option<HubStateDto>,
    pub reason: Option<String>,
    pub fetched_at: Option<String>,
    pub age_seconds: Option<u64>,
}

/// Raw Hub provider input containing secrets and disabled flags that MUST NOT leak to clients.
#[derive(Debug, Clone)]
pub struct RawHubProviderInput {
    pub name: String,
    pub adapter: String,
    pub auth_mode: Option<HubStateAuthMode>,
    pub raw_api_key: Option<String>,
    pub disabled: bool,
}

/// Raw Hub OAuth input containing account emails/IDs that MUST be dropped on projection.
#[derive(Debug, Clone)]
pub struct RawHubOAuthInput {
    pub provider: String,
    pub logged_in: bool,
    pub account_email: Option<String>,
    pub account_id: Option<String>,
}

/// Projects Hub configuration into a client-safe `HubStateDto` strictly <= 64 KiB with zero
/// disabled providers, zero tokens, and zero account emails/IDs.
pub fn project_hub_state(
    hub_version: &str,
    origin: Option<&str>,
    raw_providers: &[RawHubProviderInput],
    raw_oauth: &[RawHubOAuthInput],
    raw_subagent_models: &[String],
    claude_code_enabled: bool,
) -> Result<HubStateDto, HubStateError> {
    let hub_version = bounded_string(hub_version, 64).ok_or(HubStateError::SchemaInvalid)?;
    let origin = match origin {
        None => None,
        Some(o) => Some(bounded_string(o, 512).ok_or(HubStateError::SchemaInvalid)?),
    };

    let mut truncated = false;
    let mut providers = Vec::new();
    for raw in raw_providers {
        if raw.disabled {
            continue;
        }
        let Some(name) = bounded_string(&raw.name, MAX_HUB_STATE_STRING_CHARS) else {
            truncated = true;
            continue;
        };
        let Some(adapter) = bounded_string(&raw.adapter, MAX_HUB_STATE_STRING_CHARS) else {
            truncated = true;
            continue;
        };
        if providers.len() >= MAX_HUB_STATE_PROVIDERS {
            truncated = true;
            break;
        }
        providers.push(HubStateProvider {
            name,
            adapter,
            auth_mode: raw.auth_mode,
            has_credential: raw
                .raw_api_key
                .as_deref()
                .is_some_and(|k| !k.trim().is_empty()),
            disabled: false,
        });
    }

    let mut oauth = Vec::new();
    for raw in raw_oauth {
        let Some(provider) = bounded_string(&raw.provider, MAX_HUB_STATE_STRING_CHARS) else {
            truncated = true;
            continue;
        };
        if oauth.len() >= MAX_HUB_STATE_OAUTH_PROVIDERS {
            truncated = true;
            break;
        }
        oauth.push(HubStateOAuthEntry {
            provider,
            logged_in: raw.logged_in,
        });
    }

    let mut subagent_models = Vec::new();
    for model in raw_subagent_models {
        let Some(m) = bounded_string(model, MAX_HUB_STATE_STRING_CHARS) else {
            truncated = true;
            continue;
        };
        if subagent_models.len() >= MAX_HUB_STATE_SUBAGENT_MODELS {
            truncated = true;
            break;
        }
        subagent_models.push(m);
    }

    let mut dto = HubStateDto {
        schema_version: HUB_STATE_SCHEMA_VERSION,
        runtime_role: "hub".to_owned(),
        hub_version,
        origin,
        providers,
        oauth,
        subagent_models,
        truncated,
        claude_code: HubStateClaudeCode {
            enabled: claude_code_enabled,
        },
    };

    while serde_json::to_vec(&dto)
        .map_err(|_| HubStateError::SchemaInvalid)?
        .len()
        > MAX_HUB_STATE_BYTES
    {
        dto.truncated = true;
        if dto.providers.pop().is_none()
            && dto.oauth.pop().is_none()
            && dto.subagent_models.pop().is_none()
        {
            return Err(HubStateError::BodyTooLarge);
        }
    }
    Ok(dto)
}

/// Strictly validates a wire-received `HubStateDto` body against the 64 KiB ceiling and caps.
pub fn parse_hub_state_body(bytes: &[u8]) -> Result<HubStateDto, HubStateError> {
    if bytes.len() > MAX_HUB_STATE_BYTES {
        return Err(HubStateError::BodyTooLarge);
    }
    let Value::Object(raw) =
        serde_json::from_slice::<Value>(bytes).map_err(|_| HubStateError::SchemaInvalid)?
    else {
        return Err(HubStateError::SchemaInvalid);
    };
    if raw.get("schemaVersion").and_then(Value::as_u64) != Some(u64::from(HUB_STATE_SCHEMA_VERSION))
        || raw.get("runtimeRole").and_then(Value::as_str) != Some("hub")
    {
        return Err(HubStateError::SchemaInvalid);
    }
    let hub_version = raw
        .get("hubVersion")
        .and_then(Value::as_str)
        .and_then(|s| bounded_string(s, 64))
        .ok_or(HubStateError::SchemaInvalid)?;
    let origin = match raw.get("origin") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(bounded_string(s, 512).ok_or(HubStateError::SchemaInvalid)?),
        _ => return Err(HubStateError::SchemaInvalid),
    };
    let truncated = match raw.get("truncated") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err(HubStateError::SchemaInvalid),
    };
    let claude_enabled = raw
        .get("claudeCode")
        .and_then(Value::as_object)
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        .ok_or(HubStateError::SchemaInvalid)?;

    let raw_providers = raw
        .get("providers")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= MAX_HUB_STATE_PROVIDERS)
        .ok_or(HubStateError::SchemaInvalid)?;
    let mut providers = Vec::with_capacity(raw_providers.len());
    for row in raw_providers {
        let obj = row.as_object().ok_or(HubStateError::SchemaInvalid)?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .and_then(|s| bounded_string(s, MAX_HUB_STATE_STRING_CHARS))
            .ok_or(HubStateError::SchemaInvalid)?;
        let adapter = obj
            .get("adapter")
            .and_then(Value::as_str)
            .and_then(|s| bounded_string(s, MAX_HUB_STATE_STRING_CHARS))
            .ok_or(HubStateError::SchemaInvalid)?;
        let has_credential = obj
            .get("hasCredential")
            .and_then(Value::as_bool)
            .ok_or(HubStateError::SchemaInvalid)?;
        let disabled = obj
            .get("disabled")
            .and_then(Value::as_bool)
            .ok_or(HubStateError::SchemaInvalid)?;
        let auth_mode = match obj.get("authMode") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(match s.as_str() {
                "key" => HubStateAuthMode::Key,
                "forward" => HubStateAuthMode::Forward,
                "oauth" => HubStateAuthMode::Oauth,
                "local" => HubStateAuthMode::Local,
                _ => return Err(HubStateError::SchemaInvalid),
            }),
            _ => return Err(HubStateError::SchemaInvalid),
        };
        providers.push(HubStateProvider {
            name,
            adapter,
            auth_mode,
            has_credential,
            disabled,
        });
    }

    let raw_oauth = raw
        .get("oauth")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= MAX_HUB_STATE_OAUTH_PROVIDERS)
        .ok_or(HubStateError::SchemaInvalid)?;
    let mut oauth = Vec::with_capacity(raw_oauth.len());
    for row in raw_oauth {
        let obj = row.as_object().ok_or(HubStateError::SchemaInvalid)?;
        let provider = obj
            .get("provider")
            .and_then(Value::as_str)
            .and_then(|s| bounded_string(s, MAX_HUB_STATE_STRING_CHARS))
            .ok_or(HubStateError::SchemaInvalid)?;
        let logged_in = obj
            .get("loggedIn")
            .and_then(Value::as_bool)
            .ok_or(HubStateError::SchemaInvalid)?;
        oauth.push(HubStateOAuthEntry {
            provider,
            logged_in,
        });
    }

    let raw_models = raw
        .get("subagentModels")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= MAX_HUB_STATE_SUBAGENT_MODELS)
        .ok_or(HubStateError::SchemaInvalid)?;
    let mut subagent_models = Vec::with_capacity(raw_models.len());
    for row in raw_models {
        let model = row
            .as_str()
            .and_then(|s| bounded_string(s, MAX_HUB_STATE_STRING_CHARS))
            .ok_or(HubStateError::SchemaInvalid)?;
        subagent_models.push(model);
    }

    Ok(HubStateDto {
        schema_version: HUB_STATE_SCHEMA_VERSION,
        runtime_role: "hub".to_owned(),
        hub_version,
        origin,
        providers,
        oauth,
        subagent_models,
        truncated,
        claude_code: HubStateClaudeCode {
            enabled: claude_enabled,
        },
    })
}

pub(crate) fn bounded_string(value: &str, max_chars: usize) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > max_chars
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheDocument {
    version: u32,
    owner: HubStateOwner,
    fetched_at: String,
    state: HubStateDto,
}

pub fn hub_state_cache_path(config_dir: &Path) -> PathBuf {
    config_dir.join("hub-state.json")
}

pub fn read_cached_hub_state(
    config_dir: &Path,
    owner: &HubStateOwner,
) -> Option<(HubStateDto, String)> {
    let path = hub_state_cache_path(config_dir);
    let (text, _) = read_private_utf8_bounded(&path, MAX_CACHE_BYTES).ok()??;
    let doc: CacheDocument = serde_json::from_str(&text).ok()?;
    if doc.version != 1
        || !doc.owner.same_owner(owner)
        || parse_iso8601_timestamp_ms(&doc.fetched_at).is_none()
    {
        return None;
    }
    let state_bytes = serde_json::to_vec(&doc.state).ok()?;
    let validated = parse_hub_state_body(&state_bytes).ok()?;
    Some((validated, doc.fetched_at))
}

pub fn write_cached_hub_state(
    config_dir: &Path,
    owner: &HubStateOwner,
    state: &HubStateDto,
    fetched_at: &str,
) -> bool {
    let doc = CacheDocument {
        version: 1,
        owner: owner.clone(),
        fetched_at: fetched_at.to_owned(),
        state: state.clone(),
    };
    let Ok(mut json) = serde_json::to_string_pretty(&doc) else {
        return false;
    };
    json.push('\n');
    write_private_file_atomic(&hub_state_cache_path(config_dir), json.as_bytes()).is_ok()
}

pub fn remove_hub_state_cache(config_dir: &Path) {
    let _ = fs::remove_file(hub_state_cache_path(config_dir));
}

/// Resolves Hub state from live fetch or owner-stamped cache; NEVER falls back to local config.
pub fn resolve_hub_state<F>(
    config_dir: &Path,
    owner: &HubStateOwner,
    now_ms: i64,
    allow_network: bool,
    persist: bool,
    fetch: F,
) -> HubStateResolution
where
    F: FnOnce() -> Result<HubStateDto, HubStateError>,
{
    let from_cache = |reason: String| -> HubStateResolution {
        match read_cached_hub_state(config_dir, owner) {
            Some((state, fetched_at)) => {
                let age_seconds = parse_iso8601_timestamp_ms(&fetched_at)
                    .map(|ts| u64::try_from(now_ms.saturating_sub(ts).max(0) / 1_000).unwrap_or(0));
                HubStateResolution {
                    state_source: HubStateSource::Cache,
                    state: Some(state),
                    reason: Some(reason),
                    fetched_at: Some(fetched_at),
                    age_seconds,
                }
            }
            None => HubStateResolution {
                state_source: HubStateSource::Unavailable,
                state: None,
                reason: Some(reason),
                fetched_at: None,
                age_seconds: None,
            },
        }
    };

    if !allow_network {
        return from_cache("a live hub read was not attempted".to_owned());
    }

    match fetch() {
        Ok(state) => {
            let fetched_at = format_iso8601_utc_ms(now_ms);
            if persist {
                write_cached_hub_state(config_dir, owner, &state, &fetched_at);
            }
            HubStateResolution {
                state_source: HubStateSource::Hub,
                state: Some(state),
                reason: None,
                fetched_at: Some(fetched_at),
                age_seconds: Some(0),
            }
        }
        Err(HubStateError::NotAHub) => HubStateResolution {
            state_source: HubStateSource::Unavailable,
            state: None,
            reason: Some(HubStateError::NotAHub.operator_reason()),
            fetched_at: None,
            age_seconds: None,
        },
        Err(err) => from_cache(err.operator_reason()),
    }
}
