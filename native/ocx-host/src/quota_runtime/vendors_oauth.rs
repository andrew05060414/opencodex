//! OAuth & subscription vendor quota fetchers: Kiro, Muse (subscription & key),
//! Legacy Grok/xAI, Antigravity, Cursor, Devin, WorkBuddy, and DSH (P15-54).

use std::collections::BTreeMap;

use serde_json::Value;

use super::headers::{
    parse_anthropic_ratelimit_headers, parse_codex_quota_headers, parse_generic_ratelimit_headers,
};
use super::vendors::{
    VendorFetchOutcome, VendorQuotaRequest, auth_bearer_request, execute_pinned_json,
    parse_json_f64, parse_json_percent, parse_json_reset_at, validate_oauth_base_url,
};
use super::{
    QuotaClock, QuotaFailureCode, QuotaHttpMethod, QuotaHttpRequest, QuotaHttpTransport,
    QuotaSnapshot, QuotaUnavailableReason, QuotaWindow, normalize_percent,
};

fn malformed() -> VendorFetchOutcome {
    VendorFetchOutcome::unavailable(
        QuotaUnavailableReason::ProbeFailed {
            code: QuotaFailureCode::ResponseUnusable,
        },
        false,
    )
}

pub async fn fetch_kiro<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let Some(profile_arn) = req.credential.kiro_profile_arn.as_deref() else {
        return VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::AccountUnavailable,
            },
            false,
        );
    };
    let region = req.credential.kiro_region.as_deref().unwrap_or("us-east-1");
    if region.is_empty()
        || region.len() > 32
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::HostPinRejected {
                reason: "invalid kiro region".to_owned(),
            },
            false,
        );
    }
    let host = format!("management.{region}.kiro.dev");
    let canonical_origin = format!("https://{host}");
    let q_origin = format!("https://q.{region}.amazonaws.com");
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[canonical_origin.as_str(), q_origin.as_str()],
    ) {
        return out;
    }
    let url = format!("https://{host}/?origin=AI_EDITOR&isEmailRequired=true");
    let mut headers = BTreeMap::new();
    headers.insert(
        "content-type".to_owned(),
        "application/x-amz-json-1.0".to_owned(),
    );
    headers.insert(
        "x-amz-target".to_owned(),
        "AmazonCodeWhispererService.GetUsageLimits".to_owned(),
    );
    headers.insert("x-amzn-codewhisperer-optout".to_owned(), "true".to_owned());
    let payload = serde_json::json!({
        "origin": "AI_EDITOR",
        "isEmailRequired": true,
        "profileArn": profile_arn,
    });
    let http = auth_bearer_request(
        QuotaHttpMethod::Post,
        &url,
        &req.credential.access_token,
        headers,
        payload.to_string().into_bytes(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &[host.as_str()]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let Some(list) = body.get("usageBreakdownList").and_then(Value::as_array) else {
        return malformed();
    };
    let breakdown = ["AGENTIC_REQUEST", "CREDIT"].iter().find_map(|wanted| {
        list.iter().find(|row| {
            row.get("resourceType")
                .and_then(Value::as_str)
                .is_some_and(|rt| rt.trim().eq_ignore_ascii_case(wanted))
        })
    });
    let Some(row) = breakdown else {
        return malformed();
    };
    let used = parse_json_f64(row.get("currentUsageWithPrecision"))
        .or_else(|| parse_json_f64(row.get("currentUsage")));
    let limit = parse_json_f64(row.get("usageLimitWithPrecision"))
        .or_else(|| parse_json_f64(row.get("usageLimit")));
    let (Some(used), Some(limit)) = (used.filter(|v| *v >= 0.0), limit.filter(|v| *v > 0.0)) else {
        return malformed();
    };
    let Some(pct) = normalize_percent((used / limit) * 100.0) else {
        return malformed();
    };
    let overage_disabled = body
        .get("overageConfiguration")
        .and_then(|v| v.get("overageStatus"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("DISABLED"));
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    quota.monthly_percent = Some(pct);
    quota.monthly_reset_at = parse_json_reset_at(body.get("nextDateReset"));
    quota.exhausted = Some(used >= limit && overage_disabled);
    VendorFetchOutcome::available("kiro:usage-limits", quota)
}

fn parse_muse_windows(usage: &Value, now_ms: u64) -> Option<QuotaSnapshot> {
    let mut quota = QuotaSnapshot::empty(now_ms);
    if let Some(win) = usage.get("window").and_then(Value::as_object)
        && let Some(pct) =
            parse_json_percent(win.get("used_percent").or_else(|| win.get("usedPercent")))
    {
        let reset = parse_json_reset_at(win.get("resets_at").or_else(|| win.get("resetsAtMs")));
        let mins = parse_json_f64(
            win.get("window_duration_mins")
                .or_else(|| win.get("windowDurationMins")),
        );
        if mins == Some(300.0) {
            quota.five_hour_percent = Some(pct);
            quota.five_hour_reset_at = reset;
        } else {
            let label =
                mins.map_or_else(|| "subscription".to_owned(), |m| format!("{}m", m as u64));
            quota.custom_windows.push(QuotaWindow {
                label,
                display_label: None,
                percent: pct,
                reset_at: reset,
                scope: None,
                model_id: None,
                weekly_allowance_percent: None,
                rejected: None,
            });
        }
    }
    if let Some(wk) = usage.get("weekly").and_then(Value::as_object)
        && let Some(pct) =
            parse_json_percent(wk.get("used_percent").or_else(|| wk.get("usedPercent")))
    {
        quota.weekly_percent = Some(pct);
        quota.weekly_reset_at =
            parse_json_reset_at(wk.get("resets_at").or_else(|| wk.get("resetsAtMs")));
    }
    quota.has_rows().then_some(quota)
}

pub fn fetch_muse_subscription<C: QuotaClock>(
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let Some(payload) = &req.observed_sse_payload else {
        return VendorFetchOutcome::unavailable(QuotaUnavailableReason::PassiveNotObserved, false);
    };
    let sub = payload.get("subscription").unwrap_or(payload);
    match parse_muse_windows(sub, clock.now_ms()) {
        Some(mut quota) => {
            quota.observed_only = true;
            VendorFetchOutcome::available("meta-muse:subscription-observation", quota)
        }
        None => malformed(),
    }
}

pub async fn fetch_muse_key<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://api.muse.meta.ai",
            "https://api.muse.meta.ai/v1",
            "https://api.muse.meta.ai/v1/muse-code/key",
        ],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Post,
        "https://api.muse.meta.ai/v1/muse-code/key",
        &req.credential.access_token,
        BTreeMap::new(),
        b"{}".to_vec(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["api.muse.meta.ai"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    if body.get("isSubsActive").and_then(Value::as_bool) == Some(false) {
        return VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::AccessDenied,
            },
            true,
        );
    }
    let usage = body.get("subsUsage").or_else(|| body.get("subs_usage"));
    match usage.and_then(|u| parse_muse_windows(u, clock.now_ms())) {
        Some(quota) => VendorFetchOutcome::available("meta-muse:key-endpoint", quota),
        None => malformed(),
    }
}

pub async fn fetch_grok_legacy<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://cli-chat-proxy.grok.com",
            "https://cli-chat-proxy.grok.com/v1",
            "https://cli-chat-proxy.grok.com/v1/billing",
        ],
    ) {
        return out;
    }
    let mut headers = BTreeMap::from([
        ("x-xai-token-auth".to_owned(), "xai-grok-cli".to_owned()),
        (
            "x-authenticateresponse".to_owned(),
            "authenticate-response".to_owned(),
        ),
        ("x-grok-client-version".to_owned(), "1.0.46".to_owned()),
    ]);
    if let Some(uid) = &req.credential.upstream_account_id {
        headers.insert("x-userid".to_owned(), uid.clone());
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
        &req.credential.access_token,
        headers,
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["cli-chat-proxy.grok.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let Some(cfg) = body.get("config").and_then(Value::as_object) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    if let Some(period) = cfg.get("currentPeriod").and_then(Value::as_object)
        && period.get("type").and_then(Value::as_str) == Some("USAGE_PERIOD_TYPE_WEEKLY")
    {
        let pct = match cfg.get("creditUsagePercent") {
            Some(v) => match parse_json_percent(Some(v)) {
                Some(p) => p,
                None => return malformed(),
            },
            None => 0.0,
        };
        quota.weekly_percent = Some(pct);
        quota.weekly_reset_at = parse_json_reset_at(period.get("end"));
        return VendorFetchOutcome::available("xai:grok-billing-credits", quota);
    }
    let limit = parse_json_f64(cfg.get("monthlyLimit").and_then(|v| v.get("val")));
    let used = parse_json_f64(cfg.get("used").and_then(|v| v.get("val")));
    if let (Some(limit), Some(used)) = (limit.filter(|l| *l > 0.0), used.filter(|u| *u >= 0.0))
        && let Some(pct) = normalize_percent((used * 100.0) / limit)
    {
        quota.monthly_percent = Some(pct);
        quota.monthly_reset_at = parse_json_reset_at(cfg.get("billingPeriodEnd"));
        return VendorFetchOutcome::available("xai:grok-billing", quota);
    }
    malformed()
}

pub async fn fetch_antigravity<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://daily-cloudcode-pa.googleapis.com",
            "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
        ],
    ) {
        return out;
    }
    let project = req.credential.project_id.as_deref().unwrap_or("");
    let http = auth_bearer_request(
        QuotaHttpMethod::Post,
        "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
        &req.credential.access_token,
        BTreeMap::from([("Content-Type".to_owned(), "application/json".to_owned())]),
        serde_json::json!({ "project": project })
            .to_string()
            .into_bytes(),
        req.timeout_ms,
    );
    let body =
        match execute_pinned_json(transport, http, &["daily-cloudcode-pa.googleapis.com"]).await {
            Ok(b) => b,
            Err(out) => return out,
        };
    let Some(groups) = body.get("groups").and_then(Value::as_array) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    for group in groups {
        let gname = group
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("Group");
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let pct = if let Some(frac) = parse_json_f64(bucket.get("remainingFraction")) {
                if !(0.0..=1.0).contains(&frac) {
                    continue;
                }
                normalize_percent((1.0 - frac) * 100.0)
            } else if let Some(rem_pct) = parse_json_f64(bucket.get("remainingPercentage")) {
                if !(0.0..=100.0).contains(&rem_pct) {
                    continue;
                }
                normalize_percent(100.0 - rem_pct)
            } else {
                None
            };
            let Some(pct) = pct else { continue };
            quota.custom_windows.push(QuotaWindow {
                label: gname.to_owned(),
                display_label: None,
                percent: pct,
                reset_at: parse_json_reset_at(bucket.get("resetTime")),
                scope: None,
                model_id: None,
                weekly_allowance_percent: None,
                rejected: None,
            });
        }
    }
    if !quota.has_rows() {
        return malformed();
    }
    VendorFetchOutcome::available("google-antigravity:retrieveUserQuotaSummary", quota)
}

pub async fn fetch_cursor<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://api2.cursor.sh",
            "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
        ],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Post,
        "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
        &req.credential.access_token,
        BTreeMap::from([
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Connect-Protocol-Version".to_owned(), "1".to_owned()),
        ]),
        b"{}".to_vec(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["api2.cursor.sh"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let Some(plan) = body.get("planUsage").and_then(Value::as_object) else {
        return malformed();
    };
    let pct = parse_json_percent(
        plan.get("totalPercentUsed")
            .or_else(|| plan.get("percentUsed")),
    )
    .or_else(|| {
        let used = parse_json_f64(plan.get("includedSpend").or_else(|| plan.get("used")))?;
        let limit = parse_json_f64(plan.get("limit")).filter(|l| *l > 0.0)?;
        normalize_percent((used / limit) * 100.0)
    });
    let Some(pct) = pct else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    quota.monthly_percent = Some(pct);
    quota.monthly_reset_at = parse_json_reset_at(
        body.get("billingCycleEnd")
            .or_else(|| plan.get("billingCycleEnd")),
    );
    VendorFetchOutcome::available("cursor:period-usage", quota)
}

pub async fn fetch_devin<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://server.self-serve.cognition.ai",
            "https://server.self-serve.cognition.ai/exa.seat_management_pb.SeatManagementService/GetUserStatus",
        ],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Post,
        "https://server.self-serve.cognition.ai/exa.seat_management_pb.SeatManagementService/GetUserStatus",
        &req.credential.access_token,
        BTreeMap::from([("Content-Type".to_owned(), "application/json".to_owned())]),
        b"{}".to_vec(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["server.self-serve.cognition.ai"]).await
    {
        Ok(b) => b,
        Err(out) => return out,
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    if let Some(rem) = parse_json_f64(body.get("weeklyRemainingPercent")) {
        quota.weekly_percent = normalize_percent(100.0 - rem.clamp(0.0, 100.0));
        quota.weekly_reset_at = parse_json_reset_at(body.get("weeklyResetMs"));
    }
    if let (Some(used), Some(avail)) = (
        parse_json_f64(body.get("usedPromptCredits")).filter(|v| *v >= 0.0),
        parse_json_f64(body.get("availablePromptCredits")).filter(|v| *v >= 0.0),
    ) && (used + avail) > 0.0
    {
        quota.monthly_percent = normalize_percent((used / (used + avail)) * 100.0);
    }
    if !quota.has_rows() {
        return malformed();
    }
    VendorFetchOutcome::available("devin:user-status", quota)
}

pub async fn fetch_workbuddy<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://copilot.tencent.com",
            "https://copilot.tencent.com/billing/meter/get-user-resource-summary",
        ],
    ) {
        return out;
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Post,
        "https://copilot.tencent.com/billing/meter/get-user-resource-summary",
        &req.credential.access_token,
        BTreeMap::new(),
        b"{}".to_vec(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["copilot.tencent.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let total = parse_json_f64(body.get("total")).filter(|v| *v > 0.0);
    let used = parse_json_f64(body.get("used")).filter(|v| *v >= 0.0);
    let (Some(total), Some(used)) = (total, used) else {
        return malformed();
    };
    let Some(pct) = normalize_percent((used / total) * 100.0) else {
        return malformed();
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    quota.custom_windows.push(QuotaWindow {
        label: "WorkBuddy credits".to_owned(),
        display_label: None,
        percent: pct,
        reset_at: None,
        scope: None,
        model_id: None,
        weekly_allowance_percent: None,
        rejected: None,
    });
    VendorFetchOutcome::available("workbuddy:credits", quota)
}

pub async fn fetch_dsh<T: QuotaHttpTransport>(
    transport: &T,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://platform.deepseek.com",
            "https://platform.deepseek.com/api/v0/users/get_user_summary",
        ],
    ) {
        return out;
    }
    let http = QuotaHttpRequest {
        method: QuotaHttpMethod::Get,
        url: "https://platform.deepseek.com/api/v0/users/get_user_summary".to_owned(),
        headers: BTreeMap::from([("Accept".to_owned(), "application/json".to_owned())]),
        secret_headers: vec![(
            "x-dsh-auth-token".to_owned(),
            req.credential.access_token.clone(),
        )],
        body: Vec::new(),
        timeout_ms: req.timeout_ms,
    };
    let body = match execute_pinned_json(transport, http, &["platform.deepseek.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let biz_data = body.get("data").and_then(|d| d.get("biz_data"));
    let has_summary = biz_data
        .and_then(|bd| {
            bd.get("user_summary")
                .filter(|u| u.is_object())
                .or(Some(bd))
        })
        .is_some_and(Value::is_object);
    if body.get("code").and_then(Value::as_i64) == Some(0)
        && body
            .get("data")
            .and_then(|d| d.get("biz_code"))
            .and_then(Value::as_i64)
            == Some(0)
        && has_summary
    {
        return VendorFetchOutcome::AuthoritativeEmpty {
            source: "dsh:user-summary".to_owned(),
            headers: BTreeMap::new(),
        };
    }
    malformed()
}

pub fn fetch_header_based<C: QuotaClock>(
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    let Some(headers) = &req.observed_headers else {
        return VendorFetchOutcome::unavailable(QuotaUnavailableReason::PassiveNotObserved, false);
    };
    let now = clock.now_ms();
    let parsed = parse_anthropic_ratelimit_headers(headers, now, None)
        .or_else(|| parse_codex_quota_headers(headers, now, None))
        .or_else(|| parse_generic_ratelimit_headers(headers, now));
    match parsed {
        Some(quota) => VendorFetchOutcome::available(format!("{}:headers", req.provider), quota),
        None => VendorFetchOutcome::unavailable(QuotaUnavailableReason::PassiveNotObserved, false),
    }
}
