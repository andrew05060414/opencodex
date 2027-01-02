//! Kiro retry/refusal policy classifier matching `src/adapters/kiro-retry.ts`,
//! `src/adapters/kiro-errors.ts`, `src/adapters/kiro-refusal.ts`, and
//! `src/adapters/kiro/stream.ts` (P15-43).

use std::collections::BTreeMap;
use std::fmt;

use crate::json_doc::{JsonDoc, JsonValue};

pub use crate::vendor_streams::kiro_error_classify::{
    KiroErrorClassification, classify_kiro_event_error, classify_kiro_http_error,
    classify_kiro_stream_error,
};

pub const KIRO_RESET_ATTEMPTS: usize = 3;
pub const KIRO_RESET_RETRY_BASE_MS: u64 = 150;
pub const KIRO_RESET_RETRY_MAX_MS: u64 = 1_000;
pub const KIRO_THROTTLE_ATTEMPTS: usize = 3;
pub const KIRO_ENDPOINT_HOSTS_PER_ROUND: usize = 2;
/// Hard cap on physical sends per Kiro fetch call: 3 throttle rounds x 2 hosts x 3 reset attempts.
pub const KIRO_FETCH_SEND_LIMIT: usize =
    KIRO_THROTTLE_ATTEMPTS * KIRO_ENDPOINT_HOSTS_PER_ROUND * KIRO_RESET_ATTEMPTS;
pub const KIRO_HOSTED_ITERATION_SEND_LIMIT: usize = 2 * KIRO_FETCH_SEND_LIMIT;
pub const KIRO_POOLED_SAME_ACCOUNT_RETRY_MAX_MS: u64 = 5_000;
pub const KIRO_DEFAULT_THROTTLE_DELAY_MS: u64 = 2_000;
pub const KIRO_REFUSAL_BODY_MAX_BYTES: usize = 65_536;

const ENDPOINT_ERROR_MARKERS: [&str; 6] = [
    "unknownoperation",
    "unknown operation",
    "invalidsignature",
    "invalid signature",
    "endpoint not found",
    "unsupported endpoint",
];
const SUSPENSION_WORDS: [&str; 4] = [
    "temporarily suspended",
    "temporarily is suspended",
    "locked your account",
    "locked it as a",
];
const VALIDATION_EXCEPTION: &str = "ValidationException";
const KIRO_INVALID_REQUEST_PREFIX: &str = "Kiro invalid request: ";

/// Account-scoped Kiro refusal classification. Unknown/oversized bodies never convict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KiroRefusalKind {
    Rate,
    MonthlyQuota,
    Suspended,
    Profile,
    Other,
}

/// Bounded retry budget enforcing the 18-attempt Kiro send ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroAttemptBudget {
    max_attempts: usize,
    used_attempts: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroAttemptBudgetExhausted {
    pub used: usize,
    pub limit: usize,
}

impl fmt::Display for KiroAttemptBudgetExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kiro retry attempt budget exhausted ({}/{})",
            self.used, self.limit
        )
    }
}

impl std::error::Error for KiroAttemptBudgetExhausted {}

impl Default for KiroAttemptBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl KiroAttemptBudget {
    pub fn new() -> Self {
        Self {
            max_attempts: KIRO_FETCH_SEND_LIMIT,
            used_attempts: 0,
        }
    }

    pub fn with_limit(max_attempts: usize) -> Self {
        Self {
            max_attempts: max_attempts.min(KIRO_FETCH_SEND_LIMIT),
            used_attempts: 0,
        }
    }

    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    pub fn used_attempts(&self) -> usize {
        self.used_attempts
    }

    pub fn remaining_attempts(&self) -> usize {
        self.max_attempts.saturating_sub(self.used_attempts)
    }

    /// Reserve the next 1-based physical attempt ordinal, failing closed at the 18-attempt cap.
    pub fn try_next_attempt(&mut self) -> Result<usize, KiroAttemptBudgetExhausted> {
        if self.used_attempts >= self.max_attempts {
            return Err(KiroAttemptBudgetExhausted {
                used: self.used_attempts,
                limit: self.max_attempts,
            });
        }
        self.used_attempts += 1;
        Ok(self.used_attempts)
    }
}

/// Pooled same-account retry decision matching `fetchKiroWithRetry`.
pub fn should_retry_pooled_same_account(
    throttle_round: usize,
    transient: bool,
    delay_ms: u64,
) -> bool {
    transient && throttle_round == 0 && delay_ms <= KIRO_POOLED_SAME_ACCOUNT_RETRY_MAX_MS
}

/// Whether an HTTP failure qualifies for Kiro runtime -> legacy endpoint fallback.
pub fn should_fallback_to_legacy_endpoint(status: u16, body_text: &str) -> bool {
    if matches!(status, 404 | 405 | 502 | 503 | 504) {
        return true;
    }
    if !matches!(status, 400 | 403) {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    ENDPOINT_ERROR_MARKERS.iter().any(|m| lower.contains(m))
}

/// Map `https://runtime.<region>.kiro.dev/` to `https://q.<region>.amazonaws.com/`.
pub fn kiro_legacy_endpoint_url(request_url: &str) -> Option<String> {
    let rest = request_url.strip_prefix("https://")?;
    if rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return None;
    }
    let (host, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if path != "/" || host.contains(':') {
        return None;
    }
    let host_lower = host.to_ascii_lowercase();
    let region = host_lower
        .strip_prefix("runtime.")?
        .strip_suffix(".kiro.dev")?;
    is_valid_aws_region(region).then(|| format!("https://q.{region}.amazonaws.com/"))
}

fn is_valid_aws_region(region: &str) -> bool {
    let parts: Vec<&str> = region.split('-').collect();
    if parts.len() < 3 {
        return false;
    }
    let first = parts[0];
    let last = parts[parts.len() - 1];
    first.len() == 2
        && first.bytes().all(|b| b.is_ascii_lowercase())
        && last.len() == 1
        && last.bytes().all(|b| b.is_ascii_digit())
        && parts[1..parts.len() - 1]
            .iter()
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_lowercase()))
}

/// Classify a Kiro HTTP error body for account rotation, monthly quota, or suspension.
pub fn classify_kiro_refusal(status: u16, body_text: &str) -> KiroRefusalKind {
    if body_text.len() > KIRO_REFUSAL_BODY_MAX_BYTES {
        return if status == 429 {
            KiroRefusalKind::Rate
        } else {
            KiroRefusalKind::Other
        };
    }
    let mut reason: Option<String> = None;
    let mut message: Option<String> = None;
    if let Ok(doc) = JsonDoc::parse_str(body_text)
        && let Some(obj) = doc.root().as_object()
    {
        reason = obj
            .get("reason")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        message = obj
            .get("message")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
    }
    if matches!(status, 400 | 429)
        && matches!(
            reason.as_deref(),
            Some("MONTHLY_REQUEST_COUNT" | "OVERAGE_REQUEST_LIMIT_EXCEEDED")
        )
    {
        return KiroRefusalKind::MonthlyQuota;
    }
    if status == 400
        && let Some(msg) = message.as_deref()
        && contains_ascii_ci(msg, "improperly formed request")
        && (reason.as_deref() == Some(VALIDATION_EXCEPTION) || msg.contains(VALIDATION_EXCEPTION))
    {
        return KiroRefusalKind::Profile;
    }
    if status == 403 {
        if reason.as_deref() == Some("TEMPORARILY_SUSPENDED") {
            return KiroRefusalKind::Suspended;
        }
        if let Some(msg) = message.as_deref() {
            let lower = msg.to_ascii_lowercase();
            if SUSPENSION_WORDS.iter().any(|word| lower.contains(word)) {
                return KiroRefusalKind::Suspended;
            }
        }
    }
    if status == 429 {
        KiroRefusalKind::Rate
    } else {
        KiroRefusalKind::Other
    }
}

/// Combo-layer profile refusal check matching `isKiroAccountProfileRefusal`.
pub fn is_kiro_account_profile_refusal(status: u16, body_text: &str) -> bool {
    if status != 400 || body_text.len() > KIRO_REFUSAL_BODY_MAX_BYTES {
        return false;
    }
    let text = strip_provider_error_prefix(body_text);
    if let Some(detail) = text.strip_prefix(KIRO_INVALID_REQUEST_PREFIX) {
        return detail.contains(VALIDATION_EXCEPTION)
            && contains_ascii_ci(detail, "improperly formed request");
    }
    let Ok(doc) = JsonDoc::parse_str(text) else {
        return false;
    };
    let Some(row) = doc.root().as_object() else {
        return false;
    };
    let body = row
        .get("error")
        .and_then(JsonValue::as_object)
        .unwrap_or(row);
    let reason = body.get("reason").and_then(JsonValue::as_str);
    let Some(msg) = body.get("message").and_then(JsonValue::as_str) else {
        return false;
    };
    contains_ascii_ci(msg, "improperly formed request")
        && (reason == Some(VALIDATION_EXCEPTION) || msg.contains(VALIDATION_EXCEPTION))
}

fn strip_provider_error_prefix(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("Provider error ") else {
        return text;
    };
    let b = rest.as_bytes();
    if b.len() >= 5
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3] == b':'
        && b[4] == b' '
    {
        &rest[5..]
    } else {
        text
    }
}

/// Whether a 429 HTTP response represents a transient rate limit rather than
/// monthly/overage quota exhaustion.
pub fn is_transient_kiro_throttle(
    status: u16,
    headers: &BTreeMap<String, String>,
    payload_text: &str,
) -> bool {
    if status != 429 {
        return false;
    }
    let failure = classify_kiro_http_error(status, headers, payload_text);
    failure.retryable
        && failure.code == "rate_limit_exceeded"
        && classify_kiro_refusal(status, payload_text) == KiroRefusalKind::Rate
}

/// Catch-path retryability matching `isRetryableKiroStreamCatchError` (0 retry after output).
pub fn is_retryable_kiro_stream_catch_error(error_message: &str, emitted_output: bool) -> bool {
    if emitted_output {
        return false;
    }
    let lower = error_message.to_ascii_lowercase();
    if lower.starts_with("invalid kiro")
        && lower
            .as_bytes()
            .get(12)
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    {
        return false;
    }
    const MARKERS: [&str; 14] = [
        "socket connection was closed",
        "connection closed unexpectedly",
        "connection was closed unexpectedly",
        "econnreset",
        "epipe",
        "und_err_",
        "fetch failed",
        "decoder failed",
        "premature close",
        "other side closed",
        "unexpected eof",
        "network connection lost",
        "terminated",
        "truncated message at end of stream",
    ];
    if MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    lower
        .split("eventstream:")
        .skip(1)
        .any(|seg| seg.trim_start().starts_with("truncated"))
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}
