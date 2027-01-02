//! Mockable GCP Application Default Credentials (ADC) metadata & token exchange.
//!
//! Authority: `src/lib/gcp-adc.ts`. Pure protocol with zero real network calls.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::secret::{REDACTED, SecretString};

use super::google_vertex::{GoogleVertexError, retryable_google_status};
use super::origin_guard::{hex_lower, is_sensitive_header_name};

pub const GCP_CREDENTIAL_MARKER_PREFIX: &str = "gcp-sa:";
pub const OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
pub const METADATA_FLAVOR_HEADER_NAME: &str = "Metadata-Flavor";
pub const METADATA_FLAVOR_HEADER_VALUE: &str = "Google";
pub const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
pub const ADC_TOKEN_MAX_ATTEMPTS: u32 = 3;
pub const ADC_DEFAULT_REFRESH_SKEW_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VertexConfiguredCredentialKind {
    Marker,
    Ambient,
    Reference,
    ApiKey,
}

pub fn gcp_credential_marker_account(
    value: Option<&str>,
) -> Result<Option<String>, GoogleVertexError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let Some(account) = raw.strip_prefix(GCP_CREDENTIAL_MARKER_PREFIX) else {
        return Ok(None);
    };
    if account.trim().is_empty() {
        return Err(GoogleVertexError::MalformedCredentialMarker);
    }
    Ok(Some(account.to_owned()))
}

pub fn vertex_configured_credential_kind(key: Option<&str>) -> VertexConfiguredCredentialKind {
    let Some(raw) = key else {
        return VertexConfiguredCredentialKind::Ambient;
    };
    if raw.starts_with(GCP_CREDENTIAL_MARKER_PREFIX) {
        return VertexConfiguredCredentialKind::Marker;
    }
    if raw.trim().is_empty() || raw == "N/A" || raw.starts_with('<') {
        return VertexConfiguredCredentialKind::Ambient;
    }
    if raw.starts_with("keychain:") || is_env_var_reference(raw) {
        return VertexConfiguredCredentialKind::Reference;
    }
    VertexConfiguredCredentialKind::ApiKey
}

fn is_env_var_reference(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix('$') else {
        return false;
    };
    let inner = rest
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(rest);
    !inner.is_empty()
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdcFileCredentials {
    ServiceAccount {
        client_email: String,
        private_key: SecretString,
        private_key_id: Option<String>,
    },
    AuthorizedUser {
        client_id: String,
        client_secret: SecretString,
        refresh_token: SecretString,
    },
}

pub fn parse_gcp_credential_json(raw: &str) -> Option<AdcFileCredentials> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let obj = parsed.as_object()?;
    match obj.get("type")?.as_str()? {
        "service_account" => {
            let client_email = obj.get("client_email")?.as_str()?.trim();
            let private_key = obj.get("private_key")?.as_str()?.trim();
            if client_email.is_empty() || private_key.is_empty() {
                return None;
            }
            let private_key_id = obj
                .get("private_key_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            Some(AdcFileCredentials::ServiceAccount {
                client_email: client_email.to_owned(),
                private_key: SecretString::new(private_key),
                private_key_id,
            })
        }
        "authorized_user" => {
            let client_id = obj.get("client_id")?.as_str()?.trim();
            let client_secret = obj.get("client_secret")?.as_str()?.trim();
            let refresh_token = obj.get("refresh_token")?.as_str()?.trim();
            if client_id.is_empty() || client_secret.is_empty() || refresh_token.is_empty() {
                return None;
            }
            Some(AdcFileCredentials::AuthorizedUser {
                client_id: client_id.to_owned(),
                client_secret: SecretString::new(client_secret),
                refresh_token: SecretString::new(refresh_token),
            })
        }
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AdcHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub form_body: Option<String>,
}

impl fmt::Debug for AdcHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if is_sensitive_header_name(k) {
                    (k.as_str(), REDACTED)
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("AdcHttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("form_body", &self.form_body.as_ref().map(|_| REDACTED))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdcTokenPayload {
    pub access_token: String,
    pub expires_in: u64,
    #[serde(default)]
    pub token_type: Option<String>,
}

impl fmt::Debug for AdcTokenPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdcTokenPayload")
            .field("access_token", &REDACTED)
            .field("expires_in", &self.expires_in)
            .field("token_type", &self.token_type)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdcTransportResponse {
    Ok(AdcTokenPayload),
    HttpStatus(u16),
    TransportError,
}

/// Mockable ADC metadata / token-endpoint transport (0 real network calls).
pub trait AdcMetadataTransport {
    fn execute(&mut self, request: &AdcHttpRequest) -> AdcTransportResponse;
}

#[derive(Debug, Clone)]
struct CachedAdcToken {
    token: SecretString,
    expires_at_ms: u64,
    generation: u64,
}

#[derive(Debug, Clone)]
pub struct AdcTokenAuthority {
    pub token: SecretString,
    pub source_tag: String,
    pub generation: u64,
}

#[derive(Debug)]
pub struct AdcTokenManager {
    cache: HashMap<String, CachedAdcToken>,
    refresh_skew_ms: u64,
}

impl Default for AdcTokenManager {
    fn default() -> Self {
        Self::new(ADC_DEFAULT_REFRESH_SKEW_MS)
    }
}

impl AdcTokenManager {
    pub fn new(refresh_skew_ms: u64) -> Self {
        Self {
            cache: HashMap::new(),
            refresh_skew_ms: if refresh_skew_ms == 0 {
                ADC_DEFAULT_REFRESH_SKEW_MS
            } else {
                refresh_skew_ms
            },
        }
    }

    pub fn source_tag(kind: &str, identity: &str, content_fingerprint: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(kind.as_bytes());
        hasher.update([0]);
        hasher.update(identity.as_bytes());
        hasher.update([0]);
        hasher.update(content_fingerprint.as_bytes());
        format!("{kind}:{}", hex_lower(&hasher.finalize()))
    }

    pub fn exchange_metadata_token<T: AdcMetadataTransport>(
        &mut self,
        transport: &mut T,
        now_ms: u64,
        generation: u64,
        force_exchange: bool,
    ) -> Result<AdcTokenAuthority, GoogleVertexError> {
        let source = "metadata".to_owned();
        if !force_exchange
            && let Some(cached) = self.cache.get(&source)
            && cached.generation == generation
            && cached.expires_at_ms.saturating_sub(self.refresh_skew_ms) > now_ms
        {
            return Ok(AdcTokenAuthority {
                token: cached.token.clone(),
                source_tag: source,
                generation,
            });
        }

        let req = AdcHttpRequest {
            method: "GET".to_owned(),
            url: METADATA_TOKEN_URL.to_owned(),
            headers: vec![(
                METADATA_FLAVOR_HEADER_NAME.to_owned(),
                METADATA_FLAVOR_HEADER_VALUE.to_owned(),
            )],
            form_body: None,
        };

        let payload = self.execute_with_retry(transport, &req)?;
        let token = SecretString::new(payload.access_token);
        let expires_at_ms = now_ms.saturating_add(payload.expires_in.saturating_mul(1000));
        self.cache.insert(
            source.clone(),
            CachedAdcToken {
                token: token.clone(),
                expires_at_ms,
                generation,
            },
        );
        Ok(AdcTokenAuthority {
            token,
            source_tag: source,
            generation,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn exchange_authorized_user_token<T: AdcMetadataTransport>(
        &mut self,
        transport: &mut T,
        source_tag: &str,
        client_id: &str,
        client_secret: &SecretString,
        refresh_token: &SecretString,
        now_ms: u64,
        generation: u64,
        force_exchange: bool,
    ) -> Result<AdcTokenAuthority, GoogleVertexError> {
        if !force_exchange
            && let Some(cached) = self.cache.get(source_tag)
            && cached.generation == generation
            && cached.expires_at_ms.saturating_sub(self.refresh_skew_ms) > now_ms
        {
            return Ok(AdcTokenAuthority {
                token: cached.token.clone(),
                source_tag: source_tag.to_owned(),
                generation,
            });
        }

        let form = format!(
            "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
            percent_encode(client_id),
            percent_encode(client_secret.expose_secret()),
            percent_encode(refresh_token.expose_secret()),
        );
        let req = AdcHttpRequest {
            method: "POST".to_owned(),
            url: OAUTH_TOKEN_URL.to_owned(),
            headers: vec![(
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            )],
            form_body: Some(form),
        };

        let payload = self.execute_with_retry(transport, &req)?;
        let token = SecretString::new(payload.access_token);
        let expires_at_ms = now_ms.saturating_add(payload.expires_in.saturating_mul(1000));
        self.cache.insert(
            source_tag.to_owned(),
            CachedAdcToken {
                token: token.clone(),
                expires_at_ms,
                generation,
            },
        );
        Ok(AdcTokenAuthority {
            token,
            source_tag: source_tag.to_owned(),
            generation,
        })
    }

    pub fn sweep_expired(&mut self, now_ms: u64) -> usize {
        let skew = self.refresh_skew_ms;
        let before = self.cache.len();
        self.cache
            .retain(|_, cached| cached.expires_at_ms.saturating_sub(skew) > now_ms);
        before - self.cache.len()
    }

    fn execute_with_retry<T: AdcMetadataTransport>(
        &self,
        transport: &mut T,
        req: &AdcHttpRequest,
    ) -> Result<AdcTokenPayload, GoogleVertexError> {
        let mut last_err = GoogleVertexError::AdcUnavailable(
            "Vertex AI requires Application Default Credentials".to_owned(),
        );
        for attempt in 0..ADC_TOKEN_MAX_ATTEMPTS {
            match transport.execute(req) {
                AdcTransportResponse::Ok(payload) => {
                    if payload.access_token.is_empty() {
                        return Err(GoogleVertexError::AdcResponseMissingToken);
                    }
                    return Ok(payload);
                }
                AdcTransportResponse::HttpStatus(status) => {
                    let err = GoogleVertexError::AdcExchangeFailed { status };
                    if !retryable_google_status(status) || attempt + 1 == ADC_TOKEN_MAX_ATTEMPTS {
                        return Err(err);
                    }
                    last_err = err;
                }
                AdcTransportResponse::TransportError => {
                    last_err = GoogleVertexError::AdcUnavailable(
                        "Google OAuth token exchange transport error".to_owned(),
                    );
                    if attempt + 1 == ADC_TOKEN_MAX_ATTEMPTS {
                        return Err(last_err);
                    }
                }
            }
        }
        Err(last_err)
    }
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
