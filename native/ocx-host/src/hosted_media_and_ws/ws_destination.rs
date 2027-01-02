//! Canonical WebSocket destination pinning, account-scoped binding keys, and
//! injectable session transport traits (`P15-39`).

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::secret::{SecretString, redact_text, redact_url_userinfo};

pub const CODEX_RESPONSES_HTTP_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const CODEX_RESPONSES_WS_URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
pub const OPENAI_API_RESPONSES_HTTP_URL: &str = "https://api.openai.com/v1/responses";
pub const OPENAI_API_RESPONSES_WS_URL: &str = "wss://api.openai.com/v1/responses";

pub const MAX_ID_BYTES: usize = 256;
pub const MAX_IMMUTABLE_HEADERS: usize = 128;
pub const MAX_IMMUTABLE_HEADER_BYTES: usize = 32 * 1024;
pub const MAX_POOL_SESSIONS: usize = 32;
pub const MAX_SESSIONS_PER_SCOPE: usize = 2;
pub const MAX_EXCHANGES_PER_SESSION: usize = 32;
pub const MAX_WAITERS_PER_KEY: usize = 2;
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30);
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(300);
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Debug, Clone)]
pub struct WsAccountPoolConfig {
    pub max_sessions: usize,
    pub max_sessions_per_scope: usize,
    pub max_exchanges_per_session: usize,
    pub idle_ttl: Duration,
    pub max_age: Duration,
    pub wait_timeout: Duration,
}

impl Default for WsAccountPoolConfig {
    fn default() -> Self {
        Self {
            max_sessions: MAX_POOL_SESSIONS,
            max_sessions_per_scope: MAX_SESSIONS_PER_SCOPE,
            max_exchanges_per_session: MAX_EXCHANGES_PER_SESSION,
            idle_ttl: DEFAULT_IDLE_TTL,
            max_age: DEFAULT_MAX_AGE,
            wait_timeout: DEFAULT_WAIT_TIMEOUT,
        }
    }
}

const MUTABLE_FRAME_HEADERS: [&str; 2] = ["x-codex-turn-state", "x-codex-turn-metadata"];

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

static PROCESS_SALT: OnceLock<[u8; 32]> = OnceLock::new();

fn process_salt() -> &'static [u8; 32] {
    PROCESS_SALT.get_or_init(|| {
        let mut salt = [0u8; 32];
        if getrandom::fill(&mut salt).is_err() {
            let mut hasher = Sha256::new();
            hasher.update(std::process::id().to_le_bytes());
            salt.copy_from_slice(&hasher.finalize());
        }
        salt
    })
}

fn hash_with_salt(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(process_salt());
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn is_valid_id(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_ID_BYTES
        && !value.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsBindingError {
    UnsupportedDestination(String),
    ProxyPolicyRequiresHttpFallback(String),
    InvalidIdentity(String),
    StaleAuthEpoch {
        account_id: String,
        requested: u64,
        current: u64,
    },
    AccountLoggedOut {
        account_id: String,
    },
    DialFailed(WsDialError),
    Cancelled,
}

impl fmt::Display for WsBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = match self {
            Self::UnsupportedDestination(msg) => format!("unsupported ws destination: {msg}"),
            Self::ProxyPolicyRequiresHttpFallback(msg) => {
                format!("ws proxy policy requires HTTP fallback: {msg}")
            }
            Self::InvalidIdentity(msg) => format!("invalid ws binding identity: {msg}"),
            Self::StaleAuthEpoch {
                account_id,
                requested,
                current,
            } => format!(
                "stale auth epoch for account '{account_id}' (requested {requested}, current {current})"
            ),
            Self::AccountLoggedOut { account_id } => {
                format!("account '{account_id}' is logged out")
            }
            Self::DialFailed(err) => format!("ws dial failed: {err}"),
            Self::Cancelled => "ws acquire cancelled".to_owned(),
        };
        f.write_str(&redact_text(&raw))
    }
}

impl std::error::Error for WsBindingError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsDialError {
    UpgradeTimeout,
    UpgradeRefused { status: u16 },
    SocketError(String),
    Cancelled,
}

impl fmt::Display for WsDialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = match self {
            Self::UpgradeTimeout => "websocket upgrade timed out".to_owned(),
            Self::UpgradeRefused { status } => format!("websocket upgrade refused ({status})"),
            Self::SocketError(msg) => format!("websocket socket error: {msg}"),
            Self::Cancelled => "websocket dial cancelled".to_owned(),
        };
        f.write_str(&redact_text(&raw))
    }
}

impl std::error::Error for WsDialError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsSendError {
    ProvablyUnsent(String),
    UncertainWrite(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsRecvError {
    Closed { code: Option<u16>, reason: String },
    Timeout,
    Transport(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsInboundFrame {
    Text(String),
    Pong,
    Close { code: Option<u16>, reason: String },
}

pub trait WsSessionHandle: Send + Sync {
    fn session_id(&self) -> u64;
    fn advertised_message_limit(&self) -> Option<usize>;
    fn is_open(&self) -> bool;
    fn close_immediately(&self);
    fn send_frame<'a>(&'a self, frame: &'a str) -> BoxFuture<'a, Result<(), WsSendError>>;
    fn recv_frame<'a>(&'a self) -> BoxFuture<'a, Result<Option<WsInboundFrame>, WsRecvError>>;
}

#[derive(Clone)]
pub struct WsDialRequest {
    pub ws_url: String,
    pub destination_host: String,
    pub proxy_route: Option<String>,
    pub account_id: String,
    pub auth_epoch: u64,
    pub bearer: SecretString,
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for WsDialRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsDialRequest")
            .field("ws_url", &redact_url_userinfo(&self.ws_url))
            .field("destination_host", &self.destination_host)
            .field(
                "proxy_route",
                &self.proxy_route.as_deref().map(redact_url_userinfo),
            )
            .field("account_id", &self.account_id)
            .field("auth_epoch", &self.auth_epoch)
            .field("bearer", &self.bearer)
            .finish()
    }
}

pub trait WsSessionDialer: Send + Sync {
    fn dial<'a>(
        &'a self,
        request: &'a WsDialRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn WsSessionHandle>, WsDialError>>;
}

#[derive(Clone, PartialEq, Eq)]
pub struct WsDestination {
    pub http_url: String,
    pub ws_url: String,
    pub destination_host: String,
    pub proxy_route: Option<String>,
}

impl fmt::Debug for WsDestination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsDestination")
            .field("http_url", &redact_url_userinfo(&self.http_url))
            .field("ws_url", &redact_url_userinfo(&self.ws_url))
            .field("destination_host", &self.destination_host)
            .field(
                "proxy_route",
                &self.proxy_route.as_deref().map(redact_url_userinfo),
            )
            .finish()
    }
}

impl WsDestination {
    pub fn parse_and_pin(
        http_url: &str,
        explicit_proxy: Option<&str>,
        allow_openai_api_opt_in: bool,
        no_proxy_exempts: bool,
        socks5_configured: bool,
    ) -> Result<Self, WsBindingError> {
        if socks5_configured {
            return Err(WsBindingError::ProxyPolicyRequiresHttpFallback(
                "SOCKS5 proxy routes stay on HTTP SSE".to_owned(),
            ));
        }
        let trimmed = http_url.trim();
        let (ws_url, expected_host) = if trimmed == CODEX_RESPONSES_HTTP_URL {
            (CODEX_RESPONSES_WS_URL.to_owned(), "chatgpt.com")
        } else if allow_openai_api_opt_in && trimmed == OPENAI_API_RESPONSES_HTTP_URL {
            (OPENAI_API_RESPONSES_WS_URL.to_owned(), "api.openai.com")
        } else {
            return Err(WsBindingError::UnsupportedDestination(redact_url_userinfo(
                trimmed,
            )));
        };

        let proxy_route = match explicit_proxy.map(str::trim).filter(|p| !p.is_empty()) {
            Some(proxy) => {
                if no_proxy_exempts {
                    return Err(WsBindingError::ProxyPolicyRequiresHttpFallback(
                        "explicit proxy conflicts with NO_PROXY".to_owned(),
                    ));
                }
                if (!proxy.starts_with("http://") && !proxy.starts_with("https://"))
                    || proxy.bytes().any(|b| b <= 0x20 || b == 0x7f)
                    || proxy.contains('#')
                {
                    return Err(WsBindingError::ProxyPolicyRequiresHttpFallback(
                        "unsupported or invalid proxy URL".to_owned(),
                    ));
                }
                Some(proxy.to_owned())
            }
            None => None,
        };

        Ok(Self {
            http_url: trimmed.to_owned(),
            ws_url,
            destination_host: expected_host.to_owned(),
            proxy_route,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WsAccountBindingKey {
    pub account_id: String,
    pub auth_epoch: u64,
    pub destination_host: String,
    pub proxy_route: Option<String>,
    pub scope_digest: [u8; 32],
    pub full_digest: [u8; 32],
}

impl fmt::Debug for WsAccountBindingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsAccountBindingKey")
            .field("account_id", &self.account_id)
            .field("auth_epoch", &self.auth_epoch)
            .field("destination_host", &self.destination_host)
            .field(
                "proxy_route",
                &self.proxy_route.as_deref().map(redact_url_userinfo),
            )
            .field("scope_digest", &self.scope_digest)
            .field("full_digest", &self.full_digest)
            .finish()
    }
}

#[derive(Clone)]
pub struct WsBindingRequest {
    pub destination: WsDestination,
    pub account_id: String,
    pub auth_epoch: u64,
    pub bearer: SecretString,
    pub caller_scope: Option<String>,
    pub provider_name: Option<String>,
    pub thread_id: String,
    pub header_thread_id: Option<String>,
    pub turn_id: String,
    pub model: String,
    pub service_tier: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub reuse_eligible: bool,
}

impl WsBindingRequest {
    pub fn build_binding_key(&self) -> Result<WsAccountBindingKey, WsBindingError> {
        if !is_valid_id(&self.account_id)
            || !is_valid_id(&self.thread_id)
            || !is_valid_id(&self.turn_id)
            || !is_valid_id(&self.model)
            || self.bearer.trim_non_empty().is_none()
        {
            return Err(WsBindingError::InvalidIdentity(
                "missing or invalid account, thread, turn, model, or bearer".to_owned(),
            ));
        }
        if let Some(hdr_thread) = &self.header_thread_id
            && (!is_valid_id(hdr_thread) || hdr_thread != &self.thread_id)
        {
            return Err(WsBindingError::InvalidIdentity(
                "header thread-id mismatches client_metadata.thread_id".to_owned(),
            ));
        }
        if let Some(tier) = &self.service_tier
            && !is_valid_id(tier)
        {
            return Err(WsBindingError::InvalidIdentity(
                "invalid service_tier".to_owned(),
            ));
        }

        let mut immutable = Vec::new();
        let mut total_bytes = 0usize;
        for (name, val) in &self.headers {
            let lower = name.to_ascii_lowercase();
            if MUTABLE_FRAME_HEADERS.contains(&lower.as_str()) {
                continue;
            }
            if !is_valid_id(&lower) || !is_valid_id(val) {
                return Err(WsBindingError::InvalidIdentity(
                    "invalid immutable header".to_owned(),
                ));
            }
            total_bytes = total_bytes
                .saturating_add(lower.len())
                .saturating_add(val.len());
            if total_bytes > MAX_IMMUTABLE_HEADER_BYTES {
                return Err(WsBindingError::InvalidIdentity(
                    "immutable headers exceed 32 KiB cap".to_owned(),
                ));
            }
            immutable.push((lower, val.as_str()));
        }
        if immutable.len() > MAX_IMMUTABLE_HEADERS {
            return Err(WsBindingError::InvalidIdentity(
                "too many immutable headers".to_owned(),
            ));
        }
        immutable.sort_by(|a, b| a.0.cmp(&b.0));

        let epoch_bytes = self.auth_epoch.to_le_bytes();
        let scope_digest = hash_with_salt(&[
            self.destination.http_url.as_bytes(),
            self.account_id.as_bytes(),
            &epoch_bytes,
            self.thread_id.as_bytes(),
            self.caller_scope.as_deref().unwrap_or("").as_bytes(),
            self.provider_name.as_deref().unwrap_or("").as_bytes(),
        ]);

        let mut hasher = Sha256::new();
        hasher.update(process_salt());
        for part in [
            scope_digest.as_slice(),
            self.destination.destination_host.as_bytes(),
            self.destination.ws_url.as_bytes(),
            self.destination
                .proxy_route
                .as_deref()
                .unwrap_or("")
                .as_bytes(),
            self.bearer.expose_secret().as_bytes(),
            self.model.as_bytes(),
            self.service_tier.as_deref().unwrap_or("").as_bytes(),
        ] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        for (name, val) in &immutable {
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update((val.len() as u64).to_le_bytes());
            hasher.update(val.as_bytes());
        }

        Ok(WsAccountBindingKey {
            account_id: self.account_id.clone(),
            auth_epoch: self.auth_epoch,
            destination_host: self.destination.destination_host.clone(),
            proxy_route: self.destination.proxy_route.clone(),
            scope_digest,
            full_digest: hasher.finalize().into(),
        })
    }
}
