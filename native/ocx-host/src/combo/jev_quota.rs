//! JEV quota tiers, auto-speed quota pacing, and post-exhaustion subscription fallback
//! matching `src/combos/jev-quota-config.ts`, `jev-quota-pacing.ts`, and `jev-subscription-fallback.ts`.

use serde::{Deserialize, Serialize};

pub const JEV_PACING_CEILING_PERCENT: f64 = 95.0;
pub const JEV_PACING_MAX_READING_AGE_MS: u64 = 30 * 60_000;
pub const JEV_PACING_MIN_POINTS: usize = 3;
pub const EXHAUSTED_WINDOW_MAX_AGE_MS: u64 = 30 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JevQuotaTier {
    Unknown,
    Healthy,
    Moderate,
    Limited,
    NearlyExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JevQuotaTiers {
    pub moderate: Option<u8>,
    pub limited: u8,
    pub nearly_exhausted: u8,
}

impl Default for JevQuotaTiers {
    fn default() -> Self {
        Self {
            moderate: None,
            limited: 70,
            nearly_exhausted: 90,
        }
    }
}

pub fn jev_quota_tier(percent: f64, tiers: JevQuotaTiers) -> JevQuotaTier {
    if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
        return JevQuotaTier::Unknown;
    }
    if percent >= f64::from(tiers.nearly_exhausted) {
        return JevQuotaTier::NearlyExhausted;
    }
    if percent >= f64::from(tiers.limited) {
        return JevQuotaTier::Limited;
    }
    if let Some(m) = tiers.moderate
        && percent >= f64::from(m)
    {
        return JevQuotaTier::Moderate;
    }
    JevQuotaTier::Healthy
}

pub fn jev_quota_rank(tier: JevQuotaTier) -> u8 {
    match tier {
        JevQuotaTier::Unknown | JevQuotaTier::Healthy => 0,
        JevQuotaTier::Moderate => 1,
        JevQuotaTier::Limited => 2,
        JevQuotaTier::NearlyExhausted => 3,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum JevSpeedTier {
    Standard = 0,
    Fast = 1,
    Ultrafast = 2,
}

#[derive(Debug, Clone, Copy)]
pub struct JevPacingPoint {
    pub at_ms: u64,
    pub percent: f64,
    pub reset_at_ms: u64,
    pub tier: Option<JevSpeedTier>,
}

#[derive(Debug, Clone, Copy)]
pub struct JevPacingWindow {
    pub min_span_ms: u64,
    pub percent: f64,
    pub observed_at_ms: u64,
    pub reset_at_ms: u64,
}

/// Choose the fastest permitted speed tier sustainable under the 95% ceiling at reset.
pub fn choose_jev_paced_tier(
    windows: &[(JevPacingWindow, &[JevPacingPoint])],
    permitted: &[JevSpeedTier],
    now_ms: u64,
) -> JevSpeedTier {
    if windows.is_empty() || permitted.is_empty() {
        return JevSpeedTier::Standard;
    }
    let mut projections: Vec<(f64, f64)> = Vec::with_capacity(windows.len());
    for (win, history) in windows {
        let Some((fast_proj, ultra_proj)) = forecast_jev_pacing_window(*win, history, now_ms)
        else {
            return JevSpeedTier::Standard;
        };
        projections.push((fast_proj, ultra_proj));
    }
    if permitted.contains(&JevSpeedTier::Ultrafast)
        && projections
            .iter()
            .all(|(_, u)| *u <= JEV_PACING_CEILING_PERCENT)
    {
        return JevSpeedTier::Ultrafast;
    }
    if permitted.contains(&JevSpeedTier::Fast)
        && projections
            .iter()
            .all(|(f, _)| *f <= JEV_PACING_CEILING_PERCENT)
    {
        return JevSpeedTier::Fast;
    }
    JevSpeedTier::Standard
}

/// Forecast window usage at reset for `Fast` and `Ultrafast`, matching TS
/// `forecastJevPacingWindow`: validates timestamps/percents, walks backwards across
/// monotonic resets, and uses `max(whole_tail_rate, recent_burst_rate)`.
fn forecast_jev_pacing_window(
    win: JevPacingWindow,
    history: &[JevPacingPoint],
    now_ms: u64,
) -> Option<(f64, f64)> {
    if !win.percent.is_finite()
        || !(0.0..=100.0).contains(&win.percent)
        || win.observed_at_ms > now_ms
        || now_ms - win.observed_at_ms > JEV_PACING_MAX_READING_AGE_MS
        || win.reset_at_ms <= now_ms
    {
        return None;
    }
    // Validate history ordering, bounds, and future/conflicting readings.
    let mut filtered: Vec<JevPacingPoint> = Vec::with_capacity(history.len() + 1);
    for &p in history {
        if !p.percent.is_finite()
            || !(0.0..=100.0).contains(&p.percent)
            || p.at_ms > win.observed_at_ms
        {
            return None;
        }
        if p.reset_at_ms != win.reset_at_ms {
            continue;
        }
        if let Some(prev) = filtered.last() {
            if p.at_ms < prev.at_ms {
                return None;
            }
            if p.at_ms == prev.at_ms {
                if (p.percent - prev.percent).abs() > 1e-6 {
                    return None;
                }
                continue;
            }
        }
        filtered.push(p);
    }
    if let Some(last) = filtered.last() {
        if last.at_ms == win.observed_at_ms {
            if (last.percent - win.percent).abs() > 1e-6 {
                return None;
            }
        } else {
            filtered.push(JevPacingPoint {
                at_ms: win.observed_at_ms,
                percent: win.percent,
                reset_at_ms: win.reset_at_ms,
                tier: None,
            });
        }
    } else {
        filtered.push(JevPacingPoint {
            at_ms: win.observed_at_ms,
            percent: win.percent,
            reset_at_ms: win.reset_at_ms,
            tier: None,
        });
    }

    // Walk backwards from observed_at_ms and restart the tail if percent drops.
    let mut start_idx = filtered.len() - 1;
    while start_idx > 0 && filtered[start_idx - 1].percent <= filtered[start_idx].percent {
        start_idx -= 1;
    }
    let tail = &filtered[start_idx..];
    if tail.len() < JEV_PACING_MIN_POINTS {
        return None;
    }
    let total_span = tail.last()?.at_ms.saturating_sub(tail[0].at_ms);
    if total_span < win.min_span_ms || total_span == 0 {
        return None;
    }

    let forecast_ms = (win.reset_at_ms - win.observed_at_ms) as f64;
    let recent_span_target = win
        .min_span_ms
        .max((win.reset_at_ms - win.observed_at_ms) / 4);
    let cutoff = win.observed_at_ms.saturating_sub(recent_span_target);
    let recent_slice = tail
        .iter()
        .rposition(|p| p.at_ms <= cutoff)
        .map(|idx| &tail[idx..])
        .filter(|s| {
            s.len() >= 2 && s.last().unwrap().at_ms.saturating_sub(s[0].at_ms) >= win.min_span_ms
        });

    let fast_rate = effective_rate(tail, recent_slice, JevSpeedTier::Fast);
    let ultra_rate = effective_rate(tail, recent_slice, JevSpeedTier::Ultrafast);
    Some((
        win.percent + fast_rate * forecast_ms,
        win.percent + ultra_rate * forecast_ms,
    ))
}

fn effective_rate(
    tail: &[JevPacingPoint],
    recent: Option<&[JevPacingPoint]>,
    target: JevSpeedTier,
) -> f64 {
    let whole = tier_rate(tail, target);
    match recent {
        Some(slice) => whole.max(tier_rate(slice, target)),
        None => whole,
    }
}

fn tier_rate(points: &[JevPacingPoint], target: JevSpeedTier) -> f64 {
    let mut consumed = 0.0f64;
    for pair in points.windows(2) {
        let delta = (pair[1].percent - pair[0].percent).max(0.0);
        let factor = match (pair[1].tier, target) {
            (Some(t), _) if t >= target => 1.0,
            (_, JevSpeedTier::Standard) => 1.0,
            (_, JevSpeedTier::Fast) => 3.0,
            (_, JevSpeedTier::Ultrafast) => 8.0,
        };
        consumed += delta * factor;
    }
    let span = points.last().unwrap().at_ms.saturating_sub(points[0].at_ms);
    if span == 0 {
        f64::INFINITY
    } else {
        consumed / (span as f64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionPair {
    OpenAi,
    Anthropic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionChannel {
    Local,
    Included,
    Subscription(SubscriptionPair),
    PaidApi(SubscriptionPair),
}

#[derive(Debug, Clone)]
pub struct SubscriptionPeerState {
    pub model: String,
    pub channel: SubscriptionChannel,
    pub confirmed_exhausted: bool,
    pub observed_at_ms: u64,
    pub reset_at_ms: Option<u64>,
}

/// Post-exhaustion subscription fallback gate:
/// - Subscription peers are allowed while NOT confirmed exhausted.
/// - Paid API targets require `paid_consent == true` AND fresh confirmed exhaustion on every
///   matching same-model subscription peer.
pub fn jev_subscription_target_allowed(
    target: &SubscriptionPeerState,
    peers: &[SubscriptionPeerState],
    paid_consent: bool,
    now_ms: u64,
) -> bool {
    let is_fresh_exhausted = |p: &SubscriptionPeerState| -> bool {
        p.confirmed_exhausted
            && p.observed_at_ms <= now_ms
            && now_ms - p.observed_at_ms <= EXHAUSTED_WINDOW_MAX_AGE_MS
            && p.reset_at_ms.is_none_or(|r| r > now_ms)
    };
    match target.channel {
        SubscriptionChannel::Local | SubscriptionChannel::Included => true,
        SubscriptionChannel::Subscription(_) => !is_fresh_exhausted(target),
        SubscriptionChannel::PaidApi(pair) => {
            if !paid_consent {
                return false;
            }
            let matching: Vec<&SubscriptionPeerState> = peers
                .iter()
                .filter(|p| {
                    p.model == target.model && p.channel == SubscriptionChannel::Subscription(pair)
                })
                .collect();
            !matching.is_empty() && matching.iter().all(|p| is_fresh_exhausted(p))
        }
    }
}
