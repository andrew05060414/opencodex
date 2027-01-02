//! Unified quota polling runtime, host pinning, header learning, auto-pause, and vendor fetchers.

pub mod auto_pause;
pub mod executor;
pub mod headers;
pub mod host_pin;
mod time;
pub mod vendors;
mod vendors_extended;
mod vendors_key;
mod vendors_oauth;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::secret::{SecretString, redact_text, redact_url_userinfo};

pub use auto_pause::{
    AccountAutoPausePolicy, AccountAutoPauseTracker, AccountPauseDetails, AccountPauseEvidence,
    AccountPauseReason, AccountPauseTransition, PermanentRefusalEvidence,
    classify_permanent_account_refusal, is_conclusive_account_ban,
};
pub use executor::{
    QuotaAccountTarget, QuotaExecutionReport, QuotaExecutorConfig, QuotaPollingExecutor,
    UpstreamObservation,
};
pub use headers::{
    QuotaResetEvent, QuotaResetKind, QuotaWindowObservation, detect_quota_reset,
    detect_quota_resets, parse_anthropic_ratelimit_headers, parse_codex_quota_headers,
    parse_generic_ratelimit_headers, quota_account_tag,
};
pub use host_pin::{
    HostPinError, PinnedHttpsUrl, is_forbidden_inference_path, parse_strict_https_url,
    validate_pinned_target_url,
};
pub use time::parse_iso8601_timestamp_ms;
pub use vendors::{QuotaVendor, VendorCredential, VendorFetchOutcome, VendorQuotaRequest};

/// Deterministic clock abstraction so every timeout, TTL, backoff, and reset check is testable.
pub trait QuotaClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Production wall clock backed by `SystemTime::now`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemQuotaClock;

impl QuotaClock for SystemQuotaClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

/// Controllable deterministic clock for offline fixture tests.
#[derive(Debug)]
pub struct FixedQuotaClock {
    now_ms: AtomicU64,
}

impl FixedQuotaClock {
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }

    pub fn set_ms(&self, value_ms: u64) {
        self.now_ms.store(value_ms, Ordering::SeqCst);
    }
}

impl QuotaClock for FixedQuotaClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum QuotaHttpMethod {
    Get,
    Post,
}

/// Outbound request handed to `QuotaHttpTransport`.
/// Secret headers are stored separately as `(name, SecretString)` so `Debug` never leaks tokens.
#[derive(Clone)]
pub struct QuotaHttpRequest {
    pub method: QuotaHttpMethod,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub secret_headers: Vec<(String, SecretString)>,
    pub body: Vec<u8>,
    pub timeout_ms: u64,
}

impl fmt::Debug for QuotaHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secret_names: Vec<&str> = self
            .secret_headers
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        f.debug_struct("QuotaHttpRequest")
            .field("method", &self.method)
            .field("url", &redact_url_userinfo(&self.url))
            .field("headers", &self.headers)
            .field("secret_header_names", &secret_names)
            .field("body_len", &self.body.len())
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct QuotaHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl QuotaHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == target)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum QuotaHttpError {
    Timeout,
    RedirectBlocked,
    DestinationBlocked(String),
    Transport(String),
}

impl fmt::Debug for QuotaHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("Timeout"),
            Self::RedirectBlocked => f.write_str("RedirectBlocked"),
            Self::DestinationBlocked(reason) => {
                write!(f, "DestinationBlocked({:?})", redact_text(reason))
            }
            Self::Transport(reason) => write!(f, "Transport({:?})", redact_text(reason)),
        }
    }
}

impl fmt::Display for QuotaHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("quota request timed out"),
            Self::RedirectBlocked => f.write_str("quota request refused HTTP redirect"),
            Self::DestinationBlocked(reason) => {
                write!(f, "quota destination blocked: {}", redact_text(reason))
            }
            Self::Transport(reason) => {
                write!(f, "quota transport error: {}", redact_text(reason))
            }
        }
    }
}

impl std::error::Error for QuotaHttpError {}

pub type QuotaHttpFuture<'a> =
    Pin<Box<dyn Future<Output = Result<QuotaHttpResponse, QuotaHttpError>> + Send + 'a>>;

/// Injectable transport for quota probes and paid redemption requests (0 network calls in tests).
pub trait QuotaHttpTransport: Send + Sync {
    fn send<'a>(&'a self, request: QuotaHttpRequest) -> QuotaHttpFuture<'a>;
}

/// Canonical quota window matching `ProviderQuotaWindow` in `src/providers/quota-types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_label: Option<String>,
    pub percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_allowance_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaCreditsUsd {
    pub used: f64,
    pub limit: f64,
    pub remaining: f64,
    pub percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unlimited: Option<bool>,
}

/// Normalized quota snapshot matching `ProviderQuota` in `src/providers/quota-types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour_reset_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_window_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_reset_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_reset_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_windows: Vec<QuotaWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_windows: Vec<QuotaWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_usd: Option<QuotaCreditsUsd>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exhausted: Option<bool>,
    #[serde(default)]
    pub observed_only: bool,
    pub updated_at: u64,
}

impl QuotaSnapshot {
    pub fn empty(updated_at: u64) -> Self {
        Self {
            five_hour_percent: None,
            five_hour_reset_at: None,
            short_window_seconds: None,
            weekly_percent: None,
            weekly_reset_at: None,
            monthly_percent: None,
            monthly_reset_at: None,
            custom_windows: Vec::new(),
            display_windows: Vec::new(),
            credits_usd: None,
            reset_credits: None,
            exhausted: None,
            observed_only: false,
            updated_at,
        }
    }

    pub fn has_rows(&self) -> bool {
        self.five_hour_percent.is_some()
            || self.weekly_percent.is_some()
            || self.monthly_percent.is_some()
            || !self.custom_windows.is_empty()
            || self.credits_usd.is_some()
    }
}

/// Closed failure taxonomy matching `QUOTA_FAILURE_CODES` in `src/providers/quota-types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaFailureCode {
    AccountUnavailable,
    AccessDenied,
    RateLimited,
    UpstreamError,
    RedirectBlocked,
    DestinationBlocked,
    DnsFailed,
    Timeout,
    TransportError,
    ResponseUnusable,
}

/// Closed unavailable reasons so unknown/unsupported vendors never fabricate 0% utilization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuotaUnavailableReason {
    UnsupportedVendor { vendor: String },
    NoBalanceSource,
    PassiveNotObserved,
    AccountPaused,
    NeedsReauth,
    HostPinRejected { reason: String },
    InferencePathForbidden,
    ProbeFailed { code: QuotaFailureCode },
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuotaPollOutcome {
    Disabled,
    Available {
        source: String,
        quota: Box<QuotaSnapshot>,
        coalesced: bool,
    },
    AuthoritativeEmpty {
        source: String,
        coalesced: bool,
    },
    Unavailable {
        reason: QuotaUnavailableReason,
        terminal: bool,
        coalesced: bool,
    },
}

/// Account-state event wire format compatible with `GET /api/accounts/events`
/// (`src/server/management/account-selection-stream.ts` + `src/lib/account-selection-events.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountEventKind {
    Oauth,
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStateEvent {
    pub provider: String,
    pub kind: AccountEventKind,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<AccountStateChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AccountStateChange {
    QuotaUpdated {
        account_tag: String,
    },
    QuotaReset {
        account_tag: String,
        window: String,
    },
    AutoPaused {
        account_tag: String,
        reason: AccountPauseReason,
    },
    Unpaused {
        account_tag: String,
    },
}

impl AccountStateEvent {
    /// Format as an SSE frame matching `accountSelectionStream` in TS.
    pub fn to_sse_frame(&self) -> String {
        let payload = serde_json::json!({
            "provider": self.provider,
            "kind": self.kind,
            "revision": self.revision,
        });
        format!("event: account-selection\ndata: {payload}\n\n")
    }
}

/// Thread-safe, bounded event bus emitting `/api/accounts/events`-compatible invalidations.
#[derive(Debug, Default)]
pub struct AccountStateEventBus {
    revision: AtomicU64,
    events: Mutex<Vec<AccountStateEvent>>,
}

impl AccountStateEventBus {
    const MAX_RETAINED_EVENTS: usize = 512;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    pub fn ready_sse_frame(&self) -> String {
        format!(
            "event: ready\ndata: {{\"revision\":{}}}\n\n",
            self.current_revision()
        )
    }

    pub fn publish(
        &self,
        provider: impl Into<String>,
        kind: AccountEventKind,
        change: Option<AccountStateChange>,
    ) -> AccountStateEvent {
        let revision = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        let event = AccountStateEvent {
            provider: provider.into(),
            kind,
            revision,
            change,
        };
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= Self::MAX_RETAINED_EVENTS {
            guard.remove(0);
        }
        guard.push(event.clone());
        event
    }

    pub fn snapshot(&self) -> Vec<AccountStateEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Normalize a percentage value to `[0.0, 100.0]`, rejecting NaN/Inf.
pub fn normalize_percent(value: f64) -> Option<f64> {
    value.is_finite().then(|| value.clamp(0.0, 100.0))
}

/// Normalize a Unix timestamp (seconds or milliseconds) to epoch milliseconds.
pub fn normalize_reset_at_ms(raw: f64) -> Option<u64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let ms = if raw > 10_000_000_000.0 {
        raw
    } else {
        raw * 1000.0
    };
    if !ms.is_finite() || ms <= 0.0 || ms > 8_640_000_000_000_000.0 {
        return None;
    }
    Some(ms.round() as u64)
}

/// Compute lowercase hex SHA-256 of `domain\0value`.
pub fn sha256_domain_hex(domain: &str, value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Compute a short, deterministic credential fingerprint without storing raw tokens.
pub fn credential_fingerprint(secret: &SecretString) -> String {
    sha256_domain_hex("ocx-quota-credential", secret.expose_secret())
}

pub fn http_status_to_failure(status: u16) -> QuotaFailureCode {
    if (300..400).contains(&status) {
        QuotaFailureCode::RedirectBlocked
    } else if status == 401 || status == 403 {
        QuotaFailureCode::AccessDenied
    } else if status == 429 {
        QuotaFailureCode::RateLimited
    } else {
        QuotaFailureCode::UpstreamError
    }
}

pub fn http_error_to_failure(err: &QuotaHttpError) -> QuotaFailureCode {
    match err {
        QuotaHttpError::Timeout => QuotaFailureCode::Timeout,
        QuotaHttpError::RedirectBlocked => QuotaFailureCode::RedirectBlocked,
        QuotaHttpError::DestinationBlocked(_) => QuotaFailureCode::DestinationBlocked,
        QuotaHttpError::Transport(_) => QuotaFailureCode::TransportError,
    }
}

impl<T: QuotaHttpTransport + ?Sized> QuotaHttpTransport for Arc<T> {
    fn send<'a>(&'a self, request: QuotaHttpRequest) -> QuotaHttpFuture<'a> {
        (**self).send(request)
    }
}

impl<C: QuotaClock + ?Sized> QuotaClock for Arc<C> {
    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }
}
