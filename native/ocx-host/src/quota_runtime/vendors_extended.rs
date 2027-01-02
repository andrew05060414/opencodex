//! Extended key-authenticated vendor quota fetchers (Venice, Synthetic, DeepInfra,
//! Neuralwatt, Abliteration, bf16, Command Code, OpenCode Go, A6API, Vercel AI Gateway, Volcengine).

use std::collections::BTreeMap;

use serde_json::Value;

use super::vendors::{
    VendorFetchOutcome, VendorQuotaRequest, auth_bearer_request, execute_pinned_json,
    parse_json_f64, parse_json_percent, parse_json_reset_at,
};
use super::vendors_key::{malformed, require_pinned_base, single_window};
use super::{
    QuotaClock, QuotaCreditsUsd, QuotaHttpMethod, QuotaHttpTransport, QuotaSnapshot,
    QuotaUnavailableReason, normalize_percent,
};

pub async fn fetch_extended_key_vendor<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
    vendor_id: &str,
) -> VendorFetchOutcome {
    let (default_base, allowed_bases, host, endpoint, source) = match vendor_id {
        "venice" => (
            "https://api.venice.ai/api/v1",
            &["https://api.venice.ai/api/v1"][..],
            "api.venice.ai",
            "https://api.venice.ai/api/v1/billing/balance",
            "venice:billing-balance",
        ),
        "synthetic" => (
            "https://api.synthetic.new/v2",
            &[
                "https://api.synthetic.new/v2",
                "https://api.synthetic.new/openai/v1",
            ][..],
            "api.synthetic.new",
            "https://api.synthetic.new/v2/quotas",
            "synthetic:quotas",
        ),
        "deepinfra" => (
            "https://api.deepinfra.com",
            &[
                "https://api.deepinfra.com",
                "https://api.deepinfra.com/v1/openai",
            ][..],
            "api.deepinfra.com",
            "https://api.deepinfra.com/payment/checklist?compute_owed=true",
            "deepinfra:billing-checklist",
        ),
        "neuralwatt" => (
            "https://api.neuralwatt.com/v1",
            &["https://api.neuralwatt.com/v1"][..],
            "api.neuralwatt.com",
            "https://api.neuralwatt.com/v1/quota",
            "neuralwatt:quota",
        ),
        "abliteration" => (
            "https://api.abliteration.ai",
            &[
                "https://api.abliteration.ai",
                "https://api.abliteration.ai/v1",
            ][..],
            "api.abliteration.ai",
            "https://api.abliteration.ai/v1/credits",
            "abliteration:credits",
        ),
        "bf16" => (
            "https://api.bf16.ai",
            &["https://api.bf16.ai", "https://api.bf16.ai/v1"][..],
            "api.bf16.ai",
            "https://api.bf16.ai/v1/me",
            "bf16:account-me",
        ),
        "command-code" => (
            "https://api.commandcode.ai",
            &[
                "https://api.commandcode.ai",
                "https://api.commandcode.ai/provider/v1",
            ][..],
            "api.commandcode.ai",
            "https://api.commandcode.ai/v1/billing/credits",
            "command-code:credits",
        ),
        "opencode-go" => (
            "https://opencode.ai/zen/go/v1",
            &["https://opencode.ai/zen/go/v1"][..],
            "opencode.ai",
            "https://opencode.ai/zen/go/v1/usage",
            "opencode-go:usage",
        ),
        "a6api" => (
            "https://api.a6api.com",
            &["https://api.a6api.com", "https://api.a6api.com/v1"][..],
            "api.a6api.com",
            "https://api.a6api.com/api/usage/token/",
            "a6api:billing",
        ),
        "vercel-ai-gateway" => (
            "https://ai-gateway.vercel.sh/v1",
            &["https://ai-gateway.vercel.sh/v1"][..],
            "ai-gateway.vercel.sh",
            "https://ai-gateway.vercel.sh/v1/credits",
            "vercel-ai-gateway:credits",
        ),
        "volcengine" => (
            "https://ark.cn-beijing.volces.com/api/plan",
            &[
                "https://ark.cn-beijing.volces.com/api/plan",
                "https://ark.cn-beijing.volces.com/api/coding",
            ][..],
            "open.volcengineapi.com",
            "https://open.volcengineapi.com/?Action=GetAFPUsage&Region=cn-beijing&Version=2024-01-01",
            "volcengine:afp",
        ),
        _ => {
            return VendorFetchOutcome::unavailable(
                QuotaUnavailableReason::UnsupportedVendor {
                    vendor: vendor_id.to_owned(),
                },
                false,
            );
        }
    };
    if let Err(out) = require_pinned_base(req, default_base, allowed_bases) {
        return out;
    }
    let method = if vendor_id == "volcengine" {
        QuotaHttpMethod::Post
    } else {
        QuotaHttpMethod::Get
    };
    let http = auth_bearer_request(
        method,
        endpoint,
        &req.credential.access_token,
        BTreeMap::new(),
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &[host]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    match parse_extended_key_body(vendor_id, &body, clock.now_ms()) {
        Some(quota) => VendorFetchOutcome::available(source, quota),
        None => malformed(),
    }
}

fn parse_extended_key_body(vendor_id: &str, body: &Value, now_ms: u64) -> Option<QuotaSnapshot> {
    let data = body.get("data").filter(|v| v.is_object()).unwrap_or(body);
    let mut quota = QuotaSnapshot::empty(now_ms);
    match vendor_id {
        "venice" => {
            let bal = parse_json_f64(data.get("balance"))
                .or_else(|| parse_json_f64(data.get("balance_usd")))?;
            quota
                .custom_windows
                .push(single_window(format!("Balance ({bal:.2})"), 0.0, None));
        }
        "synthetic" => {
            quota.five_hour_percent = parse_json_percent(data.get("rollingFiveHourLimit"));
            quota.weekly_percent = parse_json_percent(data.get("weeklyTokenLimit")).or_else(|| {
                parse_json_percent(
                    data.get("planWeeklyLimit")
                        .and_then(|v| v.get("percentRemaining")),
                )
                .map(|rem| 100.0 - rem)
            });
        }
        "deepinfra" => {
            let bal = parse_json_f64(data.get("stripe_balance"))?;
            let avail = if bal < 0.0 { -bal } else { 0.0 };
            if let Some(limit) = parse_json_f64(data.get("spending_limit")).filter(|v| *v > 0.0) {
                let spent = parse_json_f64(data.get("total_amount_due"))
                    .filter(|v| *v > 0.0)
                    .unwrap_or_else(|| (limit - avail).max(0.0));
                let pct = normalize_percent((spent / limit) * 100.0)?;
                quota.custom_windows.push(single_window(
                    format!("Billing cycle spend (${spent:.2} of ${limit:.2})"),
                    pct,
                    None,
                ));
            } else {
                quota.custom_windows.push(single_window(
                    format!("Prepaid balance (${avail:.2})"),
                    0.0,
                    None,
                ));
            }
        }
        "neuralwatt" => {
            let sub = data.get("subscription")?;
            let used = parse_json_f64(sub.get("kwh_used"))?;
            let inc = parse_json_f64(sub.get("kwh_included")).filter(|v| *v > 0.0)?;
            quota.five_hour_percent = normalize_percent((used / inc) * 100.0);
            quota.five_hour_reset_at = parse_json_reset_at(sub.get("current_period_end"));
        }
        "abliteration" => {
            let total = parse_json_f64(data.get("total_credits")).filter(|v| *v > 0.0)?;
            let used = parse_json_f64(data.get("total_usage")).filter(|v| *v >= 0.0)?;
            let pct = normalize_percent((used / total) * 100.0)?;
            quota.credits_usd = Some(QuotaCreditsUsd {
                used,
                limit: total,
                remaining: (total - used).max(0.0),
                percent: pct,
                expires_at: None,
                unlimited: None,
            });
        }
        "bf16" => {
            let avail = parse_json_f64(data.get("balance").and_then(|b| b.get("available_usd")))
                .filter(|v| *v >= 0.0)?;
            quota.custom_windows.push(single_window(
                format!("USD balance (${avail:.2})"),
                0.0,
                None,
            ));
        }
        "command-code" => {
            let limits = data.get("windowLimits")?;
            if let Some(fh) = limits.get("fiveHour")
                && let (Some(used), Some(cap)) = (
                    parse_json_f64(fh.get("used")),
                    parse_json_f64(fh.get("cap")).filter(|c| *c > 0.0),
                )
            {
                quota.five_hour_percent = normalize_percent((used / cap) * 100.0);
                quota.five_hour_reset_at = parse_json_reset_at(fh.get("resetAt"));
            }
            if let Some(wk) = limits.get("weekly")
                && let (Some(used), Some(cap)) = (
                    parse_json_f64(wk.get("used")),
                    parse_json_f64(wk.get("cap")).filter(|c| *c > 0.0),
                )
            {
                quota.weekly_percent = normalize_percent((used / cap) * 100.0);
                quota.weekly_reset_at = parse_json_reset_at(wk.get("resetAt"));
            }
        }
        "opencode-go" => {
            let usage = body.get("usage")?;
            quota.five_hour_percent =
                parse_json_percent(usage.get("rolling").and_then(|w| w.get("percent")));
            quota.five_hour_reset_at =
                parse_json_reset_at(usage.get("rolling").and_then(|w| w.get("resetsAt")));
            quota.weekly_percent =
                parse_json_percent(usage.get("weekly").and_then(|w| w.get("percent")));
            quota.weekly_reset_at =
                parse_json_reset_at(usage.get("weekly").and_then(|w| w.get("resetsAt")));
            quota.monthly_percent =
                parse_json_percent(usage.get("monthly").and_then(|w| w.get("percent")));
            quota.monthly_reset_at =
                parse_json_reset_at(usage.get("monthly").and_then(|w| w.get("resetsAt")));
        }
        "a6api" => {
            let granted = parse_json_f64(data.get("total_granted")).filter(|v| *v > 0.0)?;
            let used = parse_json_f64(data.get("total_used")).filter(|v| *v >= 0.0)?;
            let pct = normalize_percent((used / granted) * 100.0)?;
            quota
                .custom_windows
                .push(single_window("API credits", pct, None));
        }
        "vercel-ai-gateway" => {
            let pass = body.get("token_pass").and_then(Value::as_object);
            if let Some(win) = pass
                .and_then(|p| p.get("window"))
                .and_then(Value::as_object)
                && let (Some(used), Some(limit)) = (
                    parse_json_f64(win.get("used")),
                    parse_json_f64(win.get("limit")).filter(|l| *l > 0.0),
                )
            {
                quota.five_hour_percent = normalize_percent((used / limit) * 100.0);
                quota.five_hour_reset_at = parse_json_reset_at(win.get("resets_at"));
            }
            if let Some(bal) = parse_json_f64(body.get("balance")).filter(|b| *b > 0.0) {
                quota.custom_windows.push(single_window(
                    format!("Credit balance (${bal:.2})"),
                    0.0,
                    None,
                ));
            }
        }
        "volcengine" => {
            let res = body.get("Result").unwrap_or(body);
            if let Some(fh) = res.get("AFPFiveHour")
                && let (Some(used), Some(limit)) = (
                    parse_json_f64(fh.get("Used")),
                    parse_json_f64(fh.get("Quota")).filter(|q| *q > 0.0),
                )
            {
                quota.five_hour_percent = normalize_percent((used / limit) * 100.0);
                quota.five_hour_reset_at = parse_json_reset_at(fh.get("ResetTime"));
            }
        }
        _ => return None,
    }
    quota.has_rows().then_some(quota)
}

pub async fn fetch_kimi<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let base = match require_pinned_base(
        req,
        "https://api.kimi.com/coding/v1",
        &[
            "https://api.kimi.com/coding/v1",
            "https://api.kimi.ai/coding/v1",
        ],
    ) {
        Ok(b) => b,
        Err(out) => return out,
    };
    let host = if base.starts_with("https://api.kimi.ai") {
        "api.kimi.ai"
    } else {
        "api.kimi.com"
    };
    let url = format!("{base}/usages");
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
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    if let Some(usage) = data.get("usage").and_then(Value::as_object)
        && let Some(pct) = kimi_row_percent(usage)
    {
        quota.weekly_percent = Some(pct);
        quota.weekly_reset_at = parse_json_reset_at(
            usage
                .get("resetTime")
                .or_else(|| usage.get("resetAt"))
                .or_else(|| usage.get("reset_at")),
        );
    }
    if let Some(limits) = data.get("limits").and_then(Value::as_array) {
        for item in limits {
            let detail = item
                .get("detail")
                .and_then(Value::as_object)
                .or_else(|| item.as_object());
            let Some(detail) = detail else { continue };
            let Some(pct) = kimi_row_percent(detail) else {
                continue;
            };
            let win = item.get("window").and_then(Value::as_object);
            let dur = win.and_then(|w| parse_json_f64(w.get("duration")));
            let unit = win
                .and_then(|w| w.get("timeUnit").and_then(Value::as_str))
                .unwrap_or("")
                .to_ascii_uppercase();
            let reset =
                parse_json_reset_at(detail.get("resetTime").or_else(|| detail.get("resetAt")));
            if (unit.contains("MINUTE") && dur == Some(300.0))
                || (unit.contains("HOUR") && dur == Some(5.0))
            {
                quota.five_hour_percent = Some(pct);
                quota.five_hour_reset_at = reset;
            } else if (unit.contains("DAY") && dur == Some(7.0))
                || (unit.contains("HOUR") && dur == Some(168.0))
            {
                quota.weekly_percent = Some(pct);
                quota.weekly_reset_at = reset;
            }
        }
    }
    if !quota.has_rows() {
        return malformed();
    }
    VendorFetchOutcome::available("kimi:usages", quota)
}

fn kimi_row_percent(row: &serde_json::Map<String, Value>) -> Option<f64> {
    if let Some(limit) = parse_json_f64(row.get("limit")).filter(|l| *l > 0.0) {
        if let Some(used) = parse_json_f64(row.get("used")).filter(|u| *u >= 0.0) {
            return normalize_percent((used / limit) * 100.0);
        }
        if let Some(rem) = parse_json_f64(row.get("remaining")).filter(|r| *r <= limit) {
            if rem <= 0.0 {
                return Some(100.0);
            }
            return normalize_percent((((limit - rem) / limit) * 100.0).min(99.999));
        }
    }
    if let Some(ratio) = parse_json_f64(row.get("used_ratio").or_else(|| row.get("usedRatio")))
        .filter(|r| (0.0..=1.0).contains(r))
    {
        return normalize_percent(ratio * 100.0);
    }
    parse_json_percent(
        row.get("utilization")
            .or_else(|| row.get("percent"))
            .or_else(|| row.get("usedPercent"))
            .or_else(|| row.get("used_percent")),
    )
}
