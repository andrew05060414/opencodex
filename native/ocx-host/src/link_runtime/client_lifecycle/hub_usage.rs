use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::hub_state::{HUB_STATE_SCHEMA_VERSION, HubStateError, bounded_string};

pub const MAX_HUB_USAGE_BYTES: usize = 1024 * 1024;
pub const MAX_HUB_USAGE_ROWS: usize = 2000;
pub const MAX_HUB_USAGE_DAYS: usize = 366;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubUsageRange {
    Today,
    #[serde(rename = "7d")]
    SevenDays,
    #[serde(rename = "30d")]
    ThirtyDays,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubUsageSurface {
    All,
    Codex,
    Claude,
    Grok,
}

#[derive(Debug, Clone)]
pub struct RawUsageInput {
    pub provider: String,
    pub model: String,
    pub date: String,
    pub disabled: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub requests: u64,
    pub account_email: Option<String>,
    pub raw_api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUsageSummary {
    pub requests: u64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub unpriced_requests: u64,
    pub unmetered_requests: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUsageProviderRow {
    pub provider: String,
    pub requests: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUsageModelRow {
    pub provider: String,
    pub model: String,
    pub requests: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUsageDayRow {
    pub date: String,
    pub requests: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUsageFilter {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub matched: bool,
    pub combo_overlap: bool,
}

/// Exact TS `HubUsageReport` projection (`src/remote/hub-usage.ts`), strictly <= 1 MiB,
/// zero account labels, zero raw entries, zero tokens, zero disabled providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUsageReport {
    pub schema_version: u32,
    pub source: String,
    pub scope: String,
    pub range: HubUsageRange,
    pub surface: HubUsageSurface,
    pub since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    pub generated_at: u64,
    pub summary: HubUsageSummary,
    pub providers: Vec<HubUsageProviderRow>,
    pub models: Vec<HubUsageModelRow>,
    pub days: Vec<HubUsageDayRow>,
    pub filter: HubUsageFilter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_incomplete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_incomplete_reason: Option<String>,
}

/// Projects raw Hub usage into a sanitized `HubUsageReport` strictly <= `MAX_HUB_USAGE_BYTES`
/// (1 MiB) matching `src/remote/hub-usage.ts`.
pub fn project_usage_relay(
    raw: &[RawUsageInput],
    range: HubUsageRange,
    surface: HubUsageSurface,
    generated_at: u64,
) -> Result<HubUsageReport, HubStateError> {
    let mut summary = HubUsageSummary {
        requests: 0,
        total_tokens: 0,
        input_tokens: 0,
        output_tokens: 0,
        cached_input_tokens: 0,
        unpriced_requests: 0,
        unmetered_requests: 0,
    };
    let mut by_provider = BTreeMap::<String, (u64, u64)>::new();
    let mut by_model = BTreeMap::<(String, String), (u64, u64)>::new();
    let mut by_day = BTreeMap::<String, (u64, u64)>::new();
    let mut incomplete = false;

    for row in raw {
        if row.disabled {
            continue;
        }
        let Some(provider) = bounded_string(&row.provider, 2048) else {
            incomplete = true;
            continue;
        };
        let Some(model) = bounded_string(&row.model, 2048) else {
            incomplete = true;
            continue;
        };
        let total = row.input_tokens.saturating_add(row.output_tokens);
        summary.requests = summary.requests.saturating_add(row.requests);
        summary.total_tokens = summary.total_tokens.saturating_add(total);
        summary.input_tokens = summary.input_tokens.saturating_add(row.input_tokens);
        summary.output_tokens = summary.output_tokens.saturating_add(row.output_tokens);
        summary.cached_input_tokens = summary
            .cached_input_tokens
            .saturating_add(row.cached_input_tokens);

        let pe = by_provider.entry(provider.clone()).or_insert((0, 0));
        pe.0 = pe.0.saturating_add(row.requests);
        pe.1 = pe.1.saturating_add(total);

        let me = by_model.entry((provider, model)).or_insert((0, 0));
        me.0 = me.0.saturating_add(row.requests);
        me.1 = me.1.saturating_add(total);

        if is_iso_date(&row.date) {
            let de = by_day.entry(row.date.clone()).or_insert((0, 0));
            de.0 = de.0.saturating_add(row.requests);
            de.1 = de.1.saturating_add(total);
        }
    }

    let mut providers: Vec<HubUsageProviderRow> = by_provider
        .into_iter()
        .map(|(provider, (requests, total_tokens))| HubUsageProviderRow {
            provider,
            requests,
            total_tokens,
        })
        .collect();
    if providers.len() > MAX_HUB_USAGE_ROWS {
        providers.truncate(MAX_HUB_USAGE_ROWS);
        incomplete = true;
    }
    let mut models: Vec<HubUsageModelRow> = by_model
        .into_iter()
        .map(
            |((provider, model), (requests, total_tokens))| HubUsageModelRow {
                provider,
                model,
                requests,
                total_tokens,
            },
        )
        .collect();
    if models.len() > MAX_HUB_USAGE_ROWS {
        models.truncate(MAX_HUB_USAGE_ROWS);
        incomplete = true;
    }
    let mut days: Vec<HubUsageDayRow> = by_day
        .into_iter()
        .map(|(date, (requests, total_tokens))| HubUsageDayRow {
            date,
            requests,
            total_tokens,
        })
        .collect();
    if days.len() > MAX_HUB_USAGE_DAYS {
        days.truncate(MAX_HUB_USAGE_DAYS);
        incomplete = true;
    }

    let mut report = HubUsageReport {
        schema_version: HUB_STATE_SCHEMA_VERSION,
        source: "hub".to_owned(),
        scope: "client".to_owned(),
        range,
        surface,
        since: None,
        until: None,
        generated_at,
        summary,
        providers,
        models,
        days,
        filter: HubUsageFilter {
            provider: None,
            model: None,
            matched: true,
            combo_overlap: false,
        },
        usage_incomplete: incomplete.then_some(true),
        usage_incomplete_reason: incomplete.then(|| "oversized_rows".to_owned()),
    };

    while serde_json::to_vec(&report)
        .map_err(|_| HubStateError::SchemaInvalid)?
        .len()
        > MAX_HUB_USAGE_BYTES
    {
        report.usage_incomplete = Some(true);
        report.usage_incomplete_reason = Some("oversized_rows".to_owned());
        if report.models.pop().is_none()
            && report.providers.pop().is_none()
            && report.days.pop().is_none()
        {
            return Err(HubStateError::BodyTooLarge);
        }
    }
    Ok(report)
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| i == 4 || i == 7 || c.is_ascii_digit())
}
