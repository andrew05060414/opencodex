//! Core key-authenticated vendor quota fetchers: OpenRouter, DeepSeek, Mistral,
//! Cline, Ollama Cloud, Z.AI, MiniMax, Moonshot, and Kimi (P15-54).

use std::collections::BTreeMap;

use serde_json::Value;

use super::vendors::{
    VendorFetchOutcome, VendorQuotaRequest, auth_bearer_request, execute_pinned_json,
    parse_json_f64, parse_json_percent, parse_json_reset_at,
};
use super::{
    QuotaClock, QuotaCreditsUsd, QuotaFailureCode, QuotaHttpMethod, QuotaHttpTransport,
    QuotaSnapshot, QuotaUnavailableReason, QuotaWindow, normalize_percent, parse_strict_https_url,
};

fn canonical_base_matches(base_url: Option<&str>, allowed: &[&str]) -> Option<String> {
    let raw = base_url?;
    let parsed = parse_strict_https_url(raw, false).ok()?;
    let canonical = parsed.canonical_base();
    allowed
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(&canonical))
        .map(|_| canonical)
}

pub(crate) fn require_pinned_base(
    req: &VendorQuotaRequest,
    default_base: &str,
    allowed: &[&str],
) -> Result<String, VendorFetchOutcome> {
    let effective = req.base_url.as_deref().unwrap_or(default_base);
    canonical_base_matches(Some(effective), allowed).ok_or_else(|| {
        VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::HostPinRejected {
                reason: "configured base_url is not a canonical vendor origin".to_owned(),
            },
            false,
        )
    })
}

pub(crate) fn malformed() -> VendorFetchOutcome {
    VendorFetchOutcome::unavailable(
        QuotaUnavailableReason::ProbeFailed {
            code: QuotaFailureCode::ResponseUnusable,
        },
        false,
    )
}

pub(crate) fn single_window(
    label: impl Into<String>,
    percent: f64,
    reset_at: Option<u64>,
) -> QuotaWindow {
    QuotaWindow {
        label: label.into(),
        display_label: None,
        percent,
        reset_at,
        scope: None,
        model_id: None,
        weekly_allowance_percent: None,
        rejected: None,
    }
}

pub async fn fetch_openrouter<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = require_pinned_base(
        req,
        "https://openrouter.ai/api/v1",
        &["https://openrouter.ai/api/v1"],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://openrouter.ai/api/v1/key",
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["openrouter.ai"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let data = body.get("data").filter(|v| v.is_object()).unwrap_or(&body);
    let Some(limit_val) = data.get("limit") else {
        return malformed();
    };
    let Some(limit) = parse_json_f64(Some(limit_val)).filter(|v| *v > 0.0) else {
        return VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::ResponseUnusable,
            },
            true,
        );
    };
    let used = match parse_json_f64(data.get("limit_remaining")) {
        Some(rem) => (limit - rem).max(0.0),
        None => match parse_json_f64(data.get("usage")).filter(|v| *v >= 0.0) {
            Some(u) => u,
            None => return malformed(),
        },
    };
    let Some(percent) = normalize_percent((used / limit) * 100.0) else {
        return malformed();
    };
    let remaining = (limit - used).max(0.0);
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    quota.custom_windows.push(single_window(
        format!("API credits (${remaining:.2} of ${limit:.2} remaining)"),
        percent,
        None,
    ));
    VendorFetchOutcome::available("openrouter:key-info", quota)
}

pub async fn fetch_deepseek<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = require_pinned_base(
        req,
        "https://api.deepseek.com",
        &["https://api.deepseek.com", "https://api.deepseek.com/v1"],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://api.deepseek.com/user/balance",
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["api.deepseek.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let Some(infos) = body.get("balance_infos").and_then(Value::as_array) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    for row in infos {
        let Some(bal) = parse_json_f64(row.get("total_balance"))
            .or_else(|| parse_json_f64(row.get("granted_balance")))
            .or_else(|| parse_json_f64(row.get("topped_up_balance")))
            .filter(|v| *v >= 0.0)
        else {
            continue;
        };
        let currency = row
            .get("currency")
            .and_then(Value::as_str)
            .unwrap_or("USD")
            .trim()
            .to_ascii_uppercase();
        let sign = match currency.as_str() {
            "CNY" => "¥".to_owned(),
            "" | "USD" => "$".to_owned(),
            other => format!("{other} "),
        };
        quota.custom_windows.push(single_window(
            format!("API balance ({sign}{bal:.2})"),
            0.0,
            None,
        ));
    }
    if quota.custom_windows.is_empty() {
        return malformed();
    }
    VendorFetchOutcome::available("deepseek:balance", quota)
}

pub async fn fetch_mistral<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = require_pinned_base(
        req,
        "https://api.mistral.ai",
        &["https://api.mistral.ai", "https://api.mistral.ai/v1"],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://api.mistral.ai/v1/billing/budget",
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["api.mistral.ai"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    for (key, label) in [("api_budget", "API budget"), ("vibe_budget", "Vibe budget")] {
        let Some(row) = body.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(initial) = parse_json_f64(row.get("initial_budget")).filter(|v| *v > 0.0) else {
            continue;
        };
        let Some(pct) =
            parse_json_f64(row.get("usage_percentage")).filter(|v| (0.0..=100.0).contains(v))
        else {
            continue;
        };
        let reset_at = parse_json_reset_at(row.get("reset_at"));
        let used = initial * (pct / 100.0);
        let Some(currency) = row
            .get("currency")
            .and_then(Value::as_str)
            .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_alphabetic()))
            .map(str::to_ascii_uppercase)
        else {
            continue;
        };
        let mut win = single_window(label, pct, reset_at);
        win.display_label = Some(format!(
            "{label} ({currency} {used:.2} of {currency} {initial:.2} used)"
        ));
        quota.custom_windows.push(win);
    }
    if quota.custom_windows.is_empty() {
        return malformed();
    }
    VendorFetchOutcome::available("mistral:budget", quota)
}

pub async fn fetch_cline<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = require_pinned_base(
        req,
        "https://api.cline.bot",
        &["https://api.cline.bot", "https://api.cline.bot/api/v1"],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://api.cline.bot/api/v1/users/me/plan/usage-limits",
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["api.cline.bot"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let data = body.get("data").filter(|v| v.is_object()).unwrap_or(&body);
    let Some(limits) = data.get("limits").and_then(Value::as_array) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    for row in limits {
        let Some(pct) = parse_json_percent(row.get("percentUsed")) else {
            continue;
        };
        let reset = parse_json_reset_at(row.get("resetsAt"));
        match row.get("type").and_then(Value::as_str) {
            Some("five_hour") => {
                quota.five_hour_percent = Some(pct);
                quota.five_hour_reset_at = reset;
            }
            Some("weekly") => {
                quota.weekly_percent = Some(pct);
                quota.weekly_reset_at = reset;
            }
            Some("monthly") => {
                quota.monthly_percent = Some(pct);
                quota.monthly_reset_at = reset;
            }
            _ => {}
        }
    }
    if !quota.has_rows() {
        return malformed();
    }
    VendorFetchOutcome::available("cline:plan-usage-limits", quota)
}

pub async fn fetch_ollama_cloud<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = require_pinned_base(
        req,
        "https://ollama.com",
        &[
            "https://ollama.com",
            "https://ollama.com/api",
            "https://ollama.com/v1",
        ],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://ollama.com/api/balance",
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["ollama.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    if let Some(inc) = body.get("included").and_then(Value::as_object) {
        for (key, target) in [("session", 0u8), ("weekly", 1), ("monthly", 2)] {
            let Some(row) = inc.get(key).and_then(Value::as_object) else {
                continue;
            };
            let pct = parse_json_f64(row.get("remaining_percent"))
                .and_then(|rem| normalize_percent(((100.0 - rem) * 100.0).round() / 100.0))
                .or_else(|| {
                    parse_json_f64(row.get("usage"))
                        .filter(|u| *u >= 0.0)
                        .and_then(|u| normalize_percent((u * 10_000.0).round() / 100.0))
                });
            let Some(pct) = pct else { continue };
            let reset = parse_json_reset_at(row.get("resets_at"));
            match target {
                0 => {
                    quota.five_hour_percent = Some(pct);
                    quota.five_hour_reset_at = reset;
                }
                1 => {
                    quota.weekly_percent = Some(pct);
                    quota.weekly_reset_at = reset;
                }
                _ => {
                    quota.monthly_percent = Some(pct);
                    quota.monthly_reset_at = reset;
                }
            }
        }
        if let (Some(allowance), Some(balance)) = (
            parse_json_f64(inc.get("allowance_usd")).filter(|v| *v > 0.0),
            parse_json_f64(inc.get("balance_usd")),
        ) {
            let used = (allowance - balance).max(0.0);
            if let Some(pct) = normalize_percent(((used / allowance) * 10_000.0).round() / 100.0) {
                quota.credits_usd = Some(QuotaCreditsUsd {
                    used,
                    limit: allowance,
                    remaining: balance,
                    percent: pct,
                    expires_at: inc
                        .get("period")
                        .and_then(|p| parse_json_reset_at(p.get("until"))),
                    unlimited: None,
                });
            }
        }
    }
    if !quota.has_rows() {
        return malformed();
    }
    VendorFetchOutcome::available("ollama-cloud:balance", quota)
}

pub async fn fetch_zai<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let base = match require_pinned_base(
        req,
        "https://api.z.ai",
        &[
            "https://api.z.ai",
            "https://api.z.ai/api/coding/paas/v4",
            "https://api.z.ai/api/anthropic",
            "https://api.z.ai/api/v1",
            "https://open.bigmodel.cn",
            "https://open.bigmodel.cn/api/coding/paas/v4",
            "https://open.bigmodel.cn/api/v1",
        ],
    ) {
        Ok(b) => b,
        Err(out) => return out,
    };
    let is_cn = base.starts_with("https://open.bigmodel.cn");
    let host = if is_cn {
        "open.bigmodel.cn"
    } else {
        "api.z.ai"
    };
    let url = format!("https://{host}/api/monitor/usage/quota/limit");
    let mut http = auth_bearer_request(
        QuotaHttpMethod::Get,
        &url,
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    if is_cn {
        http.secret_headers.clear();
        http.secret_headers.push((
            "Authorization".to_owned(),
            req.credential.access_token.clone(),
        ));
    }
    let body = match execute_pinned_json(transport, http, &[host]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    if body.get("success").and_then(Value::as_bool) == Some(false) {
        return malformed();
    }
    let data = body.get("data").filter(|v| v.is_object()).unwrap_or(&body);
    let Some(limits) = data.get("limits").and_then(Value::as_array) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    for row in limits {
        let kind = row.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("TOKENS_LIMIT" | "CREDIT_LIMIT")) {
            continue;
        }
        let pct = parse_json_percent(row.get("percentage")).or_else(|| {
            let used = parse_json_f64(row.get("currentValue"))?;
            let total = parse_json_f64(row.get("usage")).filter(|t| *t > 0.0)?;
            normalize_percent((used / total) * 100.0)
        });
        let Some(pct) = pct else { continue };
        let reset = parse_json_reset_at(row.get("nextResetTime"));
        let unit = parse_json_f64(row.get("unit")).map(|v| v as i64);
        let num = parse_json_f64(row.get("number")).map(|v| v as i64);
        if unit == Some(3) && num == Some(5) {
            quota.five_hour_percent = Some(pct);
            quota.five_hour_reset_at = reset;
        } else if unit == Some(6) && num == Some(1) {
            quota.weekly_percent = Some(pct);
            quota.weekly_reset_at = reset;
        }
    }
    if !quota.has_rows() {
        return VendorFetchOutcome::AuthoritativeEmpty {
            source: "zai:quota-limit".to_owned(),
            headers: BTreeMap::new(),
        };
    }
    VendorFetchOutcome::available("zai:quota-limit", quota)
}

pub async fn fetch_minimax<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let base = match require_pinned_base(
        req,
        "https://api.minimax.io/v1",
        &["https://api.minimax.io/v1", "https://api.minimaxi.com/v1"],
    ) {
        Ok(b) => b,
        Err(out) => return out,
    };
    let host = if base.starts_with("https://api.minimaxi.com") {
        "api.minimaxi.com"
    } else {
        "api.minimax.io"
    };
    let url = format!("https://{host}/v1/api/openplatform/coding_plan/remains");
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        &url,
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &[host]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    if body
        .get("base_resp")
        .and_then(|r| r.get("status_code"))
        .and_then(Value::as_i64)
        != Some(0)
    {
        return malformed();
    }
    let general = body
        .get("model_remains")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .find(|r| r.get("model_name").and_then(Value::as_str) == Some("general"))
        });
    let Some(general) = general else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    if let Some(rem) = parse_json_f64(general.get("current_interval_remaining_percent"))
        && let Some(pct) = normalize_percent(100.0 - rem)
    {
        quota.custom_windows.push(single_window(
            "Coding Plan 5-hour",
            pct,
            parse_json_reset_at(general.get("end_time")),
        ));
    }
    if general.get("current_weekly_status").and_then(Value::as_i64) == Some(1)
        && let Some(rem) = parse_json_f64(general.get("current_weekly_remaining_percent"))
        && let Some(pct) = normalize_percent(100.0 - rem)
    {
        quota.custom_windows.push(single_window(
            "Coding Plan weekly",
            pct,
            parse_json_reset_at(general.get("weekly_end_time")),
        ));
    }
    if quota.custom_windows.is_empty() {
        return malformed();
    }
    VendorFetchOutcome::available("minimax:token-plan-remains", quota)
}

pub async fn fetch_moonshot<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let base = match require_pinned_base(
        req,
        "https://api.moonshot.ai/v1",
        &["https://api.moonshot.ai/v1", "https://api.moonshot.cn/v1"],
    ) {
        Ok(b) => b,
        Err(out) => return out,
    };
    let is_cn = base.starts_with("https://api.moonshot.cn");
    let host = if is_cn {
        "api.moonshot.cn"
    } else {
        "api.moonshot.ai"
    };
    let url = format!("https://{host}/v1/users/me/balance");
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        &url,
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &[host]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let data = body.get("data").filter(|v| v.is_object()).unwrap_or(&body);
    let Some(avail) = parse_json_f64(data.get("available_balance")).filter(|v| *v >= 0.0) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    let (sym, unit) = if is_cn { ("¥", "CNY") } else { ("$", "USD") };
    quota.custom_windows.push(single_window(
        format!("Balance ({sym}{avail:.2} {unit} available)"),
        0.0,
        None,
    ));
    VendorFetchOutcome::available("moonshot:balance", quota)
}
