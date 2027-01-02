//! Upstream rate-limit/quota header learning and pure quota-reset detection.
//! Mirrors `src/codex/quota-parse.ts`, `src/providers/quota/account-cache.ts`,
//! `src/providers/quota/anthropic-family-headers.ts`, and `src/quota/reset-detector.ts`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    QuotaSnapshot, QuotaWindow, normalize_percent, normalize_reset_at_ms, sha256_domain_hex,
};

const MONTHLY_WINDOW_MIN_MINUTES: f64 = 28.0 * 24.0 * 60.0;
const WEEKLY_WINDOW_MIN_MINUTES: f64 = 24.0 * 60.0;
pub const MIN_SURPRISE_DROP_PERCENT: f64 = 5.0;

fn get_header<'a>(headers: &'a BTreeMap<String, String>, target: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(target))
        .map(|(_, v)| v.as_str())
}

fn parse_finite_number(raw: Option<&str>) -> Option<f64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = trimmed.parse::<f64>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn parse_usage_percent(raw: Option<&str>) -> Option<f64> {
    parse_finite_number(raw).and_then(normalize_percent)
}

fn parse_reset_at_header(raw: Option<&str>) -> Option<u64> {
    parse_finite_number(raw).and_then(normalize_reset_at_ms)
}

/// Rejects out-of-range or non-finite numeric policy evidence before clamping masks it.
pub fn is_invalid_policy_usage_percent(raw: Option<&str>) -> bool {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "nan" | "+nan" | "-nan" | "inf" | "+inf" | "-inf" | "infinity" | "+infinity" | "-infinity"
    ) {
        return true;
    }
    match text.parse::<f64>() {
        Ok(value) => !value.is_finite() || !(0.0..=100.0).contains(&value),
        Err(_) => false,
    }
}

pub fn is_retired_codex_spark_model(model_id: Option<&str>) -> bool {
    model_id
        .and_then(|m| m.trim().rsplit('/').next())
        .is_some_and(|leaf| leaf.eq_ignore_ascii_case("gpt-5.3-codex-spark"))
}

/// Parse `x-codex-*` upstream response headers into a normalized `QuotaSnapshot`.
/// Mirrors `parseUpstreamQuotaHeaders` in `src/codex/quota-parse.ts`.
pub fn parse_codex_quota_headers(
    headers: &BTreeMap<String, String>,
    now_ms: u64,
    model_id: Option<&str>,
) -> Option<QuotaSnapshot> {
    if is_retired_codex_spark_model(model_id) {
        return None;
    }
    let primary_raw = get_header(headers, "x-codex-primary-used-percent");
    let secondary_raw = get_header(headers, "x-codex-secondary-used-percent");
    let tertiary_raw = get_header(headers, "x-codex-tertiary-used-percent");
    let primary_reset_raw = get_header(headers, "x-codex-primary-reset-at");
    let secondary_reset_raw = get_header(headers, "x-codex-secondary-reset-at");
    let tertiary_reset_raw = get_header(headers, "x-codex-tertiary-reset-at");
    let primary_minutes =
        parse_finite_number(get_header(headers, "x-codex-primary-window-minutes"));

    let primary_pct = parse_usage_percent(primary_raw);
    let secondary_pct = parse_usage_percent(secondary_raw);
    let tertiary_pct = parse_usage_percent(tertiary_raw);
    let primary_reset = parse_reset_at_header(primary_reset_raw);
    let secondary_reset = parse_reset_at_header(secondary_reset_raw);
    let tertiary_reset = parse_reset_at_header(tertiary_reset_raw);

    let primary_is_monthly =
        primary_raw.is_some() && primary_minutes.is_some_and(|m| m >= MONTHLY_WINDOW_MIN_MINUTES);
    let primary_is_short =
        primary_minutes.is_some_and(|m| m > 0.0 && m < WEEKLY_WINDOW_MIN_MINUTES);

    let mut quota = QuotaSnapshot::empty(now_ms);
    quota.observed_only = true;

    if primary_is_monthly {
        if let Some(pct) = primary_pct {
            quota.monthly_percent = Some(pct);
            quota.monthly_reset_at = primary_reset;
        }
        if let Some(pct) = secondary_pct {
            quota.weekly_percent = Some(pct);
            quota.weekly_reset_at = secondary_reset;
        }
    } else if primary_is_short {
        quota.five_hour_percent = primary_pct;
        quota.five_hour_reset_at = primary_reset;
        if let Some(minutes) = primary_minutes {
            quota.short_window_seconds = Some((minutes * 60.0).round() as u64);
        }
        if let Some(pct) = secondary_pct {
            quota.weekly_percent = Some(pct);
            quota.weekly_reset_at = secondary_reset;
        }
    } else {
        let weekly_pct = primary_pct.or(secondary_pct);
        let weekly_reset = if primary_pct.is_some() {
            primary_reset
        } else {
            secondary_reset
        };
        if let Some(pct) = weekly_pct {
            quota.weekly_percent = Some(pct);
            quota.weekly_reset_at = weekly_reset;
        }
    }

    if let Some(pct) = tertiary_pct
        && quota.monthly_percent.is_none()
    {
        quota.monthly_percent = Some(pct);
        quota.monthly_reset_at = tertiary_reset;
    }

    let has_short_shape = quota.five_hour_percent.is_some()
        || quota.five_hour_reset_at.is_some()
        || quota.short_window_seconds.is_some();
    (quota.has_rows() || has_short_shape).then_some(quota)
}

fn normalize_anthropic_fraction(raw: Option<&str>) -> Option<f64> {
    let numeric = parse_finite_number(raw)?;
    if !(0.0..=1.0).contains(&numeric) {
        return None;
    }
    Some((numeric * 10_000.0).round() / 100.0)
}

fn parse_anthropic_reset_seconds(raw: Option<&str>) -> Option<u64> {
    let seconds = parse_finite_number(raw)?;
    if seconds <= 0.0 {
        return None;
    }
    normalize_reset_at_ms(seconds * 1000.0)
}

fn parse_anthropic_family_headers(
    headers: &BTreeMap<String, String>,
    status: Option<u16>,
) -> Vec<QuotaWindow> {
    let value = get_header(headers, "anthropic-ratelimit-unified-7d_oi-utilization").map(str::trim);
    let rejected = status == Some(429)
        && get_header(headers, "anthropic-ratelimit-unified-7d_oi-status")
            .map(str::trim)
            .is_some_and(|s| s == "rejected");

    let numeric = value.and_then(|v| {
        if v.chars().all(|c| c.is_ascii_digit() || c == '.') && !v.is_empty() {
            v.parse::<f64>().ok()
        } else {
            None
        }
    });
    let percent = match numeric {
        Some(n) if n.is_finite() && (0.0..=1.01).contains(&n) => {
            Some(((n * 10_000.0).round() / 100.0).min(100.0))
        }
        _ if rejected => Some(100.0),
        _ => None,
    };
    let Some(percent) = percent else {
        return Vec::new();
    };
    let reset_at = parse_anthropic_reset_seconds(get_header(
        headers,
        "anthropic-ratelimit-unified-7d_oi-reset",
    ));
    vec![QuotaWindow {
        label: "Fable".to_owned(),
        display_label: None,
        percent,
        reset_at,
        scope: Some("model".to_owned()),
        model_id: None,
        weekly_allowance_percent: None,
        rejected: rejected.then_some(true),
    }]
}

/// Parse `anthropic-ratelimit-unified-*` headers.
/// Mirrors `parseAnthropicRateLimitHeaders` in `src/providers/quota/account-cache.ts`.
pub fn parse_anthropic_ratelimit_headers(
    headers: &BTreeMap<String, String>,
    now_ms: u64,
    status: Option<u16>,
) -> Option<QuotaSnapshot> {
    let five_hour = normalize_anthropic_fraction(get_header(
        headers,
        "anthropic-ratelimit-unified-5h-utilization",
    ));
    let weekly = normalize_anthropic_fraction(get_header(
        headers,
        "anthropic-ratelimit-unified-7d-utilization",
    ));
    let family = parse_anthropic_family_headers(headers, status);
    if five_hour.is_none() && weekly.is_none() && family.is_empty() {
        return None;
    }
    let mut quota = QuotaSnapshot::empty(now_ms);
    quota.observed_only = true;
    if let Some(pct) = five_hour {
        quota.five_hour_percent = Some(pct);
        quota.five_hour_reset_at = parse_anthropic_reset_seconds(get_header(
            headers,
            "anthropic-ratelimit-unified-5h-reset",
        ));
    }
    if let Some(pct) = weekly {
        quota.weekly_percent = Some(pct);
        quota.weekly_reset_at = parse_anthropic_reset_seconds(get_header(
            headers,
            "anthropic-ratelimit-unified-7d-reset",
        ));
    }
    quota.custom_windows = family;
    Some(quota)
}

/// Parse standard `x-ratelimit-*` headers for CLI / header-only providers.
pub fn parse_generic_ratelimit_headers(
    headers: &BTreeMap<String, String>,
    now_ms: u64,
) -> Option<QuotaSnapshot> {
    let limit = parse_finite_number(
        get_header(headers, "x-ratelimit-limit-requests")
            .or_else(|| get_header(headers, "x-ratelimit-limit-tokens")),
    )?;
    let remaining = parse_finite_number(
        get_header(headers, "x-ratelimit-remaining-requests")
            .or_else(|| get_header(headers, "x-ratelimit-remaining-tokens")),
    )?;
    if limit <= 0.0 || remaining < 0.0 {
        return None;
    }
    let used = (limit - remaining).max(0.0);
    let percent = normalize_percent((used / limit) * 100.0)?;
    let reset_at = parse_reset_at_header(
        get_header(headers, "x-ratelimit-reset-requests")
            .or_else(|| get_header(headers, "x-ratelimit-reset-tokens")),
    )
    .or_else(|| {
        parse_finite_number(get_header(headers, "retry-after"))
            .filter(|s| *s > 0.0)
            .map(|s| now_ms.saturating_add((s * 1000.0).round() as u64))
    });
    let mut quota = QuotaSnapshot::empty(now_ms);
    quota.observed_only = true;
    quota.custom_windows.push(QuotaWindow {
        label: "Rate limit".to_owned(),
        display_label: None,
        percent,
        reset_at,
        scope: None,
        model_id: None,
        weekly_allowance_percent: None,
        rejected: None,
    });
    Some(quota)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindowObservation {
    pub window: String,
    pub percent: Option<f64>,
    pub reset_at: Option<u64>,
    pub window_seconds: Option<u64>,
    pub observed_at: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaResetKind {
    Scheduled,
    Surprise,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaResetEvent {
    pub kind: QuotaResetKind,
    pub scope: String,
    pub account_tag: String,
    pub window: String,
    pub percent_before: Option<f64>,
    pub percent_after: Option<f64>,
    pub previous_reset_at: Option<u64>,
    pub reset_at: Option<u64>,
    pub detected_at: u64,
    pub key: String,
}

/// Non-identifying salted account discriminator so account IDs/emails never leak in events.
pub fn quota_account_tag(account_key: &str, salt: &str) -> String {
    let hex = sha256_domain_hex(salt, account_key);
    hex[..8].to_owned()
}

pub fn snapshot_to_window_observations(
    quota: &QuotaSnapshot,
    observed_at: u64,
) -> Vec<QuotaWindowObservation> {
    let mut out = Vec::new();
    if quota.five_hour_percent.is_some() || quota.five_hour_reset_at.is_some() {
        out.push(QuotaWindowObservation {
            window: "5h".to_owned(),
            percent: quota.five_hour_percent,
            reset_at: quota.five_hour_reset_at,
            window_seconds: quota.short_window_seconds.or(Some(5 * 3600)),
            observed_at: Some(observed_at),
        });
    }
    if quota.weekly_percent.is_some() || quota.weekly_reset_at.is_some() {
        out.push(QuotaWindowObservation {
            window: "weekly".to_owned(),
            percent: quota.weekly_percent,
            reset_at: quota.weekly_reset_at,
            window_seconds: Some(7 * 24 * 3600),
            observed_at: Some(observed_at),
        });
    }
    if quota.monthly_percent.is_some() || quota.monthly_reset_at.is_some() {
        out.push(QuotaWindowObservation {
            window: "monthly".to_owned(),
            percent: quota.monthly_percent,
            reset_at: quota.monthly_reset_at,
            window_seconds: Some(30 * 24 * 3600),
            observed_at: Some(observed_at),
        });
    }
    for custom in &quota.custom_windows {
        out.push(QuotaWindowObservation {
            window: format!("custom:{}", custom.label),
            percent: Some(custom.percent),
            reset_at: custom.reset_at,
            window_seconds: None,
            observed_at: Some(observed_at),
        });
    }
    out
}

fn finite_percent(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
}

fn finite_reset_at(value: Option<u64>) -> Option<u64> {
    value.filter(|v| *v > 0)
}

fn is_rolling_window_creep(
    previous_reset_at: Option<u64>,
    reset_at: Option<u64>,
    previous_observed_at: Option<u64>,
    now_ms: u64,
) -> bool {
    let (Some(observed_at), Some(prev_reset), Some(next_reset)) = (
        finite_reset_at(previous_observed_at),
        previous_reset_at,
        reset_at,
    ) else {
        return false;
    };
    if now_ms <= observed_at || next_reset <= prev_reset {
        return false;
    }
    let elapsed_ms = now_ms - observed_at;
    let deadline_shift_ms = next_reset - prev_reset;
    deadline_shift_ms <= elapsed_ms.saturating_mul(2)
}

/// Pure quota-reset detector matching `detectQuotaReset` in `src/quota/reset-detector.ts`.
pub fn detect_quota_reset(
    scope: &str,
    account_tag: &str,
    previous: Option<&QuotaWindowObservation>,
    next: &QuotaWindowObservation,
    now_ms: u64,
) -> Option<QuotaResetEvent> {
    let prev = previous?;
    if prev.window != next.window {
        return None;
    }
    let percent_before = finite_percent(prev.percent);
    let percent_after = finite_percent(next.percent)?;
    let previous_reset_at = finite_reset_at(prev.reset_at);
    let reset_at = finite_reset_at(next.reset_at);

    let build = |kind: QuotaResetKind| {
        let discriminator = reset_at
            .or(previous_reset_at)
            .map_or_else(|| "none".to_owned(), |ts| ts.to_string());
        QuotaResetEvent {
            kind,
            scope: scope.to_owned(),
            account_tag: account_tag.to_owned(),
            window: next.window.clone(),
            percent_before,
            percent_after: Some(percent_after),
            previous_reset_at,
            reset_at,
            detected_at: now_ms,
            key: format!("{scope}|{account_tag}|{}|{discriminator}", next.window),
        }
    };

    if let Some(prev_reset) = previous_reset_at
        && now_ms >= prev_reset
    {
        if percent_before.is_some_and(|before| percent_after > before) {
            return None;
        }
        let usage_fell = percent_before.is_some_and(|before| percent_after < before);
        let deadline_advanced = reset_at.is_some_and(|next_reset| next_reset > prev_reset);
        if !usage_fell && !deadline_advanced {
            return None;
        }
        return Some(build(QuotaResetKind::Scheduled));
    }

    if let (Some(prev_reset), Some(before)) = (previous_reset_at, percent_before)
        && before - percent_after >= MIN_SURPRISE_DROP_PERCENT
        && !is_rolling_window_creep(Some(prev_reset), reset_at, prev.observed_at, now_ms)
    {
        return Some(build(QuotaResetKind::Surprise));
    }

    None
}

pub fn detect_quota_resets(
    scope: &str,
    account_tag: &str,
    previous: &[QuotaWindowObservation],
    next: &[QuotaWindowObservation],
    now_ms: u64,
) -> Vec<QuotaResetEvent> {
    let before_map: BTreeMap<&str, &QuotaWindowObservation> = previous
        .iter()
        .map(|obs| (obs.window.as_str(), obs))
        .collect();
    next.iter()
        .filter_map(|obs| {
            detect_quota_reset(
                scope,
                account_tag,
                before_map.get(obs.window.as_str()).copied(),
                obs,
                now_ms,
            )
        })
        .collect()
}
