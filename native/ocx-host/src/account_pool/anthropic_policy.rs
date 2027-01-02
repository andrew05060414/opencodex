//! Anthropic OAuth model-family classification, 429 rate-limit policy, proven-spent
//! 18-account failover cap, and usage scoring.
//!
//! Mirrors `src/oauth/{anthropic-model-family,anthropic-rate-limit-policy,anthropic-routing-score}.ts`.

use std::collections::BTreeMap;

use super::cooldown::parse_retry_after_ms;
use super::policy::{POOL_KEY_ANTHROPIC, POOL_KEY_ANTHROPIC2};

pub const ANTHROPIC_POOL_MAX_FAILOVERS_PER_REQUEST: usize = 3;
pub const ANTHROPIC_PROVEN_SPENT_WINDOW_MAX_ACCOUNTS: usize = 18;
pub const ANTHROPIC_DEFAULT_COOLDOWN_MS: u64 = 60_000;
pub const ANTHROPIC_ACCOUNT_REFUSAL_COOLDOWN_MS: u64 = 10 * 60_000;
pub const ANTHROPIC_PASSIVE_FAMILY_MAX_AGE_MS: u64 = 30 * 60_000;
pub const ANTHROPIC_REFRESH_SKEW_MS: u64 = 60_000;
pub const ANTHROPIC_SHORT_RETRY_MS: u64 = 100;
pub const ANTHROPIC_UNKNOWN_USAGE_SCORE: f64 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnthropicInstance {
    Primary,
    Pool2,
}

impl AnthropicInstance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => POOL_KEY_ANTHROPIC,
            Self::Pool2 => POOL_KEY_ANTHROPIC2,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            POOL_KEY_ANTHROPIC => Some(Self::Primary),
            POOL_KEY_ANTHROPIC2 => Some(Self::Pool2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnthropicModelFamily {
    Fable,
    Opus,
    Sonnet,
}

/// Exact match with `anthropicModelFamily` in `src/oauth/anthropic-model-family.ts`.
pub fn anthropic_model_family(model: Option<&str>) -> Option<AnthropicModelFamily> {
    let raw = model?.trim().to_ascii_lowercase();
    let tail = raw.rsplit('/').next().unwrap_or(&raw);
    if tail == "claude-fable-5" || tail.starts_with("claude-fable-5-") {
        Some(AnthropicModelFamily::Fable)
    } else if tail.starts_with("claude-opus-") {
        Some(AnthropicModelFamily::Opus)
    } else if tail.starts_with("claude-sonnet-") {
        Some(AnthropicModelFamily::Sonnet)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicQuotaWindow {
    FiveHour,
    Weekly,
    MaxUtilization,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicRateLimitKind {
    SharedQuota,
    FamilyQuota,
    TransientRate,
    RequestScopedUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicCredentialSource {
    OAuth,
    LocalCli,
}

#[derive(Debug, Clone, Default)]
pub struct AnthropicRateLimitHeaders {
    headers: BTreeMap<String, String>,
}

impl AnthropicRateLimitHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(name.into().to_ascii_lowercase(), value.into());
        self
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

pub fn has_explicit_anthropic_window_rejection(headers: &AnthropicRateLimitHeaders) -> bool {
    headers
        .get("anthropic-ratelimit-unified-5h-status")
        .is_some_and(|v| v.trim() == "rejected")
        || headers
            .get("anthropic-ratelimit-unified-7d-status")
            .is_some_and(|v| v.trim() == "rejected")
}

/// Up-to-18-account cap activates ONLY when 5h or 7d unified window explicitly reports `rejected`.
pub fn anthropic_effective_failover_limit(
    roster_size: usize,
    base_limit: usize,
    headers: &AnthropicRateLimitHeaders,
) -> usize {
    if !has_explicit_anthropic_window_rejection(headers) {
        return base_limit;
    }
    let proven_accounts = roster_size.min(ANTHROPIC_PROVEN_SPENT_WINDOW_MAX_ACCOUNTS);
    base_limit.max(proven_accounts.saturating_sub(1))
}

pub fn classify_anthropic_429(
    headers: &AnthropicRateLimitHeaders,
    now_ms: u64,
) -> AnthropicRateLimitKind {
    if has_explicit_anthropic_window_rejection(headers) {
        return AnthropicRateLimitKind::SharedQuota;
    }
    if headers
        .get("anthropic-ratelimit-unified-7d_oi-status")
        .is_some_and(|v| v.trim() == "rejected")
    {
        return AnthropicRateLimitKind::FamilyQuota;
    }
    if headers
        .get("anthropic-ratelimit-unified-status")
        .is_some_and(|v| v.trim() == "rejected")
    {
        return AnthropicRateLimitKind::SharedQuota;
    }
    let has_retry_after = headers
        .get("retry-after")
        .and_then(|v| parse_retry_after_ms(v, now_ms, false))
        .is_some_and(|ms| ms > 0);
    if has_retry_after
        || headers
            .get("anthropic-ratelimit-unified-status")
            .is_some_and(|v| v.trim() == "allowed")
    {
        return AnthropicRateLimitKind::TransientRate;
    }
    AnthropicRateLimitKind::RequestScopedUnknown
}

pub(crate) fn parse_unified_reset_ms(
    headers: &AnthropicRateLimitHeaders,
    now_ms: u64,
) -> Option<u64> {
    let mut latest: Option<u64> = None;
    let mut saw_explicit = false;
    for window in ["5h", "7d"] {
        let status_key = format!("anthropic-ratelimit-unified-{window}-status");
        if headers.get(&status_key).map(str::trim) != Some("rejected") {
            continue;
        }
        saw_explicit = true;
        let reset_key = format!("anthropic-ratelimit-unified-{window}-reset");
        if let Some(secs) = headers
            .get(&reset_key)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
        {
            let reset_ms = secs.saturating_mul(1000);
            if reset_ms > now_ms {
                latest = Some(latest.map_or(reset_ms, |prev| prev.max(reset_ms)));
            }
        }
    }
    if latest.is_none()
        && !saw_explicit
        && headers
            .get("anthropic-ratelimit-unified-status")
            .map(str::trim)
            == Some("rejected")
        && let Some(secs) = headers
            .get("anthropic-ratelimit-unified-reset")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
    {
        let reset_ms = secs.saturating_mul(1000);
        if reset_ms > now_ms {
            latest = Some(reset_ms);
        }
    }
    latest.map(|ts| ts.saturating_sub(now_ms))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnthropicAccountQuota {
    pub five_hour_percent: Option<f64>,
    pub weekly_percent: Option<f64>,
    pub family_weekly_percent: BTreeMap<AnthropicModelFamily, f64>,
}

pub fn anthropic_quota_exhausted(
    quota: Option<&AnthropicAccountQuota>,
    model: Option<&str>,
) -> bool {
    let Some(q) = quota else {
        return false;
    };
    if q.five_hour_percent
        .filter(|p| p.is_finite())
        .is_some_and(|p| p >= 100.0)
        || q.weekly_percent
            .filter(|p| p.is_finite())
            .is_some_and(|p| p >= 100.0)
    {
        return true;
    }
    if let Some(family) = anthropic_model_family(model)
        && q.family_weekly_percent
            .get(&family)
            .copied()
            .filter(|p| p.is_finite())
            .is_some_and(|p| p >= 100.0)
    {
        return true;
    }
    false
}

pub(crate) fn quota_has_known_usage(
    quota: Option<&AnthropicAccountQuota>,
    model: Option<&str>,
    window: AnthropicQuotaWindow,
) -> bool {
    let Some(q) = quota else {
        return false;
    };
    let h5 = q.five_hour_percent.is_some_and(f64::is_finite);
    let wk = q.weekly_percent.is_some_and(f64::is_finite);
    let base = match window {
        AnthropicQuotaWindow::FiveHour => h5,
        AnthropicQuotaWindow::Weekly => wk,
        AnthropicQuotaWindow::MaxUtilization => h5 || wk,
    };
    if base {
        return true;
    }
    anthropic_model_family(model).is_some_and(|f| {
        q.family_weekly_percent
            .get(&f)
            .is_some_and(|p| p.is_finite())
    })
}

pub fn compute_anthropic_usage_score(
    quota: Option<&AnthropicAccountQuota>,
    model: Option<&str>,
    window: AnthropicQuotaWindow,
) -> f64 {
    let Some(q) = quota else {
        return ANTHROPIC_UNKNOWN_USAGE_SCORE;
    };
    let h5 = q
        .five_hour_percent
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0.0, 100.0));
    let wk = q
        .weekly_percent
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0.0, 100.0));
    let base_known = match window {
        AnthropicQuotaWindow::FiveHour => h5,
        AnthropicQuotaWindow::Weekly => wk,
        AnthropicQuotaWindow::MaxUtilization => match (h5, wk) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        },
    };
    let family_val = anthropic_model_family(model)
        .and_then(|f| q.family_weekly_percent.get(&f).copied())
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0.0, 100.0));
    match (base_known, family_val) {
        (Some(b), Some(f)) => b.max(f),
        (Some(b), None) => b,
        (None, Some(f)) => f,
        (None, None) => ANTHROPIC_UNKNOWN_USAGE_SCORE,
    }
}
