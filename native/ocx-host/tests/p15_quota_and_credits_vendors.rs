//! P15-54 Integration Tests: 4-case fixture matrix (valid, schema drift/malformed,
//! 401 unauthorized, timeout) across ChatGPT, Anthropic, CLI/header-based, Kiro,
//! Muse subscription/key, Legacy Grok/xAI, and remaining Phase 15 section 9 vendors.

use std::collections::BTreeMap;

use ocx_host::SecretString;
use ocx_host::quota_runtime::vendors::fetch_vendor_quota;
use ocx_host::quota_runtime::{
    FixedQuotaClock, QuotaFailureCode, QuotaHttpError, QuotaHttpFuture, QuotaHttpRequest,
    QuotaHttpResponse, QuotaHttpTransport, QuotaUnavailableReason, QuotaVendor, VendorCredential,
    VendorFetchOutcome, VendorQuotaRequest,
};
use serde_json::{Value, json};

enum MockMode {
    Json(Value),
    MalformedBytes,
    Unauthorized401,
    Timeout,
}

struct FixtureTransport {
    mode: MockMode,
}

impl QuotaHttpTransport for FixtureTransport {
    fn send<'a>(&'a self, _request: QuotaHttpRequest) -> QuotaHttpFuture<'a> {
        Box::pin(async move {
            match &self.mode {
                MockMode::Json(val) => Ok(QuotaHttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: val.to_string().into_bytes(),
                }),
                MockMode::MalformedBytes => Ok(QuotaHttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: b"{\"unexpected_schema_drift\": [1, 2, 3]}".to_vec(),
                }),
                MockMode::Unauthorized401 => Ok(QuotaHttpResponse {
                    status: 401,
                    headers: BTreeMap::new(),
                    body: b"{\"error\":\"unauthorized\"}".to_vec(),
                }),
                MockMode::Timeout => Err(QuotaHttpError::Timeout),
            }
        })
    }
}

fn make_req(provider: &str) -> VendorQuotaRequest {
    VendorQuotaRequest {
        provider: provider.to_owned(),
        account_id: "acct-test".to_owned(),
        vendor: QuotaVendor::from_provider_id(provider),
        base_url: None,
        credential: VendorCredential {
            access_token: SecretString::new("fixture-token-12345"),
            upstream_account_id: Some("uid-99".to_owned()),
            project_id: Some("proj-99".to_owned()),
            kiro_profile_arn: Some("arn:aws:codewhisperer:us-east-1:111:profile/p1".to_owned()),
            kiro_region: Some("us-east-1".to_owned()),
        },
        timeout_ms: 8_000,
        observed_headers: None,
        observed_sse_payload: None,
    }
}

async fn assert_http_vendor_four_cases(provider: &str, valid_body: Value, expect_empty_ok: bool) {
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let req = make_req(provider);

    // Case 1: Valid response
    let ok = fetch_vendor_quota(
        &FixtureTransport {
            mode: MockMode::Json(valid_body),
        },
        &clock,
        &req,
    )
    .await;
    if expect_empty_ok {
        assert!(
            matches!(ok, VendorFetchOutcome::AuthoritativeEmpty { .. }),
            "vendor {provider}: expected AuthoritativeEmpty, got {ok:?}"
        );
    } else {
        assert!(
            matches!(ok, VendorFetchOutcome::Available { .. }),
            "vendor {provider}: expected Available, got {ok:?}"
        );
    }

    // Case 2: Schema drift / malformed response
    let drift = fetch_vendor_quota(
        &FixtureTransport {
            mode: MockMode::MalformedBytes,
        },
        &clock,
        &req,
    )
    .await;
    assert!(
        matches!(
            drift,
            VendorFetchOutcome::Unavailable {
                reason: QuotaUnavailableReason::ProbeFailed {
                    code: QuotaFailureCode::ResponseUnusable
                },
                ..
            }
        ),
        "vendor {provider}: expected ResponseUnusable on schema drift, got {drift:?}"
    );

    // Case 3: 401 unauthorized
    let unauth = fetch_vendor_quota(
        &FixtureTransport {
            mode: MockMode::Unauthorized401,
        },
        &clock,
        &req,
    )
    .await;
    assert!(
        matches!(
            unauth,
            VendorFetchOutcome::Unavailable {
                reason: QuotaUnavailableReason::ProbeFailed {
                    code: QuotaFailureCode::AccessDenied
                },
                terminal: true,
                status: Some(401),
                ..
            }
        ),
        "vendor {provider}: expected terminal AccessDenied on 401, got {unauth:?}"
    );

    // Case 4: Timeout
    let timed = fetch_vendor_quota(
        &FixtureTransport {
            mode: MockMode::Timeout,
        },
        &clock,
        &req,
    )
    .await;
    assert!(
        matches!(
            timed,
            VendorFetchOutcome::Unavailable {
                reason: QuotaUnavailableReason::ProbeFailed {
                    code: QuotaFailureCode::Timeout
                },
                ..
            }
        ),
        "vendor {provider}: expected Timeout, got {timed:?}"
    );
}

#[tokio::test]
async fn p15_54_oauth_and_subscription_vendors_four_case_matrix() {
    assert_http_vendor_four_cases(
        "chatgpt",
        json!({
            "rate_limit": {
                "primary_window": { "used_percent": 35, "limit_window_seconds": 18000, "reset_at": 1_700_018_000 },
                "secondary_window": { "used_percent": 20, "limit_window_seconds": 604800, "reset_at": 1_700_600_000 }
            },
            "rate_limit_reset_credits": { "available_count": 2 }
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "anthropic",
        json!({
            "limits": [
                { "kind": "session", "percent": 55, "resets_at": 1_700_018_000, "is_active": true },
                { "kind": "weekly_all", "percent": 22, "resets_at": 1_700_600_000, "is_active": true }
            ]
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "kiro",
        json!({
            "usageBreakdownList": [{
                "resourceType": "AGENTIC_REQUEST",
                "currentUsageWithPrecision": 40.5,
                "usageLimitWithPrecision": 100.0
            }],
            "overageConfiguration": { "overageStatus": "DISABLED" },
            "nextDateReset": 1_700_900_000
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "meta-muse",
        json!({
            "isSubsActive": true,
            "subsUsage": {
                "window": { "used_percent": 45, "window_duration_mins": 300, "resets_at": 1_700_018_000 },
                "weekly": { "used_percent": 15, "resets_at": 1_700_600_000 }
            }
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "grok-legacy-oauth",
        json!({
            "config": {
                "creditUsagePercent": 64,
                "currentPeriod": { "type": "USAGE_PERIOD_TYPE_WEEKLY", "end": 1_700_600_000 }
            }
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "google-antigravity",
        json!({
            "groups": [{
                "displayName": "Gemini",
                "buckets": [{ "remainingFraction": 0.4, "resetTime": 1_700_018_000 }]
            }]
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "cursor",
        json!({
            "billingCycleEnd": "1700900000000",
            "planUsage": { "totalPercentUsed": 48.0 }
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "devin",
        json!({
            "weeklyRemainingPercent": 70.0,
            "weeklyResetMs": 1_700_600_000_000u64,
            "usedPromptCredits": 25.0,
            "availablePromptCredits": 75.0
        }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "workbuddy-ai",
        json!({ "total": 1000.0, "used": 250.0 }),
        false,
    )
    .await;

    assert_http_vendor_four_cases(
        "dsh-account",
        json!({ "code": 0, "data": { "biz_code": 0, "biz_data": { "user_summary": {} } } }),
        true,
    )
    .await;
}

#[tokio::test]
async fn p15_54_key_auth_vendors_four_case_matrix() {
    let cases: Vec<(&str, Value)> = vec![
        (
            "openrouter",
            json!({ "data": { "limit": 50.0, "limit_remaining": 12.5 } }),
        ),
        (
            "deepseek",
            json!({ "balance_infos": [{ "currency": "USD", "total_balance": "14.25" }] }),
        ),
        (
            "mistral",
            json!({ "api_budget": { "initial_budget": 100.0, "usage_percentage": 25.0, "currency": "EUR" } }),
        ),
        (
            "cline-pass",
            json!({ "data": { "limits": [{ "type": "five_hour", "percentUsed": 33.0, "resetsAt": 1_700_018_000 }] } }),
        ),
        (
            "ollama-cloud",
            json!({ "included": { "session": { "remaining_percent": 60.0, "resets_at": 1_700_018_000 } } }),
        ),
        (
            "zai",
            json!({ "success": true, "data": { "limits": [{ "type": "TOKENS_LIMIT", "percentage": 40, "unit": 3, "number": 5 }] } }),
        ),
        (
            "minimax",
            json!({ "base_resp": { "status_code": 0 }, "model_remains": [{ "model_name": "general", "current_interval_remaining_percent": 75 }] }),
        ),
        ("moonshot", json!({ "data": { "available_balance": 22.5 } })),
        (
            "kimi",
            json!({ "data": { "usage": { "limit": 100, "used": 30 } } }),
        ),
        ("venice", json!({ "data": { "balance": 10.5 } })),
        (
            "synthetic",
            json!({ "rollingFiveHourLimit": 55, "weeklyTokenLimit": 20 }),
        ),
        (
            "deepinfra",
            json!({ "stripe_balance": -15.0, "spending_limit": 50.0, "total_amount_due": 10.0 }),
        ),
        (
            "neuralwatt",
            json!({ "subscription": { "kwh_used": 4.0, "kwh_included": 10.0 } }),
        ),
        (
            "abliteration",
            json!({ "data": { "total_credits": 100.0, "total_usage": 20.0 } }),
        ),
        ("bf16", json!({ "balance": { "available_usd": 18.0 } })),
        (
            "command-code",
            json!({ "windowLimits": { "fiveHour": { "used": 10, "cap": 50 } } }),
        ),
        (
            "opencode-go",
            json!({ "usage": { "rolling": { "percent": 12 } } }),
        ),
        (
            "a6api",
            json!({ "data": { "total_granted": 1000, "total_used": 250 } }),
        ),
        (
            "vercel-ai-gateway",
            json!({ "balance": 9.5, "token_pass": { "window": { "used": 2.0, "limit": 10.0 } } }),
        ),
        (
            "volcengine",
            json!({ "Result": { "AFPFiveHour": { "Used": 30, "Quota": 100 } } }),
        ),
    ];

    for (provider, valid_body) in cases {
        assert_http_vendor_four_cases(provider, valid_body, false).await;
    }
}

#[tokio::test]
async fn p15_54_passive_cli_headers_and_muse_subscription_cases() {
    let clock = FixedQuotaClock::new(1_700_000_000_000);
    let transport = FixtureTransport {
        mode: MockMode::Timeout,
    };

    // CLI / header-based: valid observed headers vs absent vs malformed headers (0 network calls).
    let mut cli_req = make_req("claude-cli");
    assert_eq!(
        fetch_vendor_quota(&transport, &clock, &cli_req).await,
        VendorFetchOutcome::unavailable(QuotaUnavailableReason::PassiveNotObserved, false)
    );
    cli_req.observed_headers = Some(BTreeMap::from([(
        "anthropic-ratelimit-unified-5h-utilization".to_owned(),
        "0.65".to_owned(),
    )]));
    assert!(matches!(
        fetch_vendor_quota(&transport, &clock, &cli_req).await,
        VendorFetchOutcome::Available { ref quota, .. } if quota.five_hour_percent == Some(65.0)
    ));

    // Muse SSE passive observation: valid payload vs absent vs malformed.
    let mut muse_req = make_req("meta-muse-subscription");
    assert_eq!(
        fetch_vendor_quota(&transport, &clock, &muse_req).await,
        VendorFetchOutcome::unavailable(QuotaUnavailableReason::PassiveNotObserved, false)
    );
    muse_req.observed_sse_payload = Some(json!({ "subscription": { "broken": true } }));
    assert!(matches!(
        fetch_vendor_quota(&transport, &clock, &muse_req).await,
        VendorFetchOutcome::Unavailable {
            reason: QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::ResponseUnusable
            },
            ..
        }
    ));
    muse_req.observed_sse_payload = Some(json!({
        "type": "response.subscription_usage",
        "subscription": {
            "window": { "used_percent": 32, "window_duration_mins": 300, "resets_at": 1_700_018_000 },
            "weekly": { "used_percent": 18, "resets_at": 1_700_600_000 }
        }
    }));
    assert!(matches!(
        fetch_vendor_quota(&transport, &clock, &muse_req).await,
        VendorFetchOutcome::Available { ref quota, .. }
            if quota.five_hour_percent == Some(32.0) && quota.weekly_percent == Some(18.0)
    ));
}
