//! Vendor quota dispatcher plus ChatGPT WHAM, Anthropic OAuth, and CLI/header fetchers (P15-54).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::secret::SecretString;

use super::vendors_extended::{fetch_extended_key_vendor, fetch_kimi};
use super::vendors_key::{
    fetch_cline, fetch_deepseek, fetch_minimax, fetch_mistral, fetch_moonshot, fetch_ollama_cloud,
    fetch_openrouter, fetch_zai,
};
use super::vendors_oauth::{
    fetch_antigravity, fetch_cursor, fetch_devin, fetch_dsh, fetch_grok_legacy, fetch_header_based,
    fetch_kiro, fetch_muse_key, fetch_muse_subscription, fetch_workbuddy,
};
use super::{
    QuotaClock, QuotaFailureCode, QuotaHttpError, QuotaHttpMethod, QuotaHttpRequest,
    QuotaHttpTransport, QuotaSnapshot, QuotaUnavailableReason, QuotaWindow, http_error_to_failure,
    http_status_to_failure, is_forbidden_inference_path, normalize_percent, normalize_reset_at_ms,
    parse_iso8601_timestamp_ms, parse_strict_https_url, validate_pinned_target_url,
};

const MAX_QUOTA_BODY_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaVendor {
    ChatGpt,
    Anthropic,
    ClaudeCli,
    HeaderBased,
    Kiro,
    MuseSubscription,
    MuseKey,
    GrokLegacy,
    Antigravity,
    Cursor,
    Devin,
    WorkBuddy,
    DshAccount,
    KeyAuth(String),
    Unknown(String),
}

impl QuotaVendor {
    pub fn from_provider_id(provider: &str) -> Self {
        let norm = provider.trim().to_ascii_lowercase();
        match norm.as_str() {
            "chatgpt" | "openai" | "codex" => Self::ChatGpt,
            "anthropic" | "anthropic2" => Self::Anthropic,
            "claude-cli" => Self::ClaudeCli,
            "header-based" | "codex-headers" => Self::HeaderBased,
            "kiro" => Self::Kiro,
            "meta-muse-subscription" => Self::MuseSubscription,
            "meta-muse" => Self::MuseKey,
            "grok-legacy-oauth" | "xai" => Self::GrokLegacy,
            "google-antigravity" => Self::Antigravity,
            "cursor" => Self::Cursor,
            "devin" => Self::Devin,
            "workbuddy-ai" => Self::WorkBuddy,
            "dsh-account" => Self::DshAccount,
            "openrouter"
            | "deepseek"
            | "mistral"
            | "cline-pass"
            | "ollama-cloud"
            | "zai"
            | "glm"
            | "glm-cn"
            | "zhipu-bigmodel-coding"
            | "minimax"
            | "minimax-cn"
            | "moonshot"
            | "venice"
            | "synthetic"
            | "deepinfra"
            | "neuralwatt"
            | "abliteration"
            | "bf16"
            | "kimi"
            | "command-code"
            | "opencode-go"
            | "a6api"
            | "vercel-ai-gateway"
            | "volcengine" => Self::KeyAuth(norm),
            _ => Self::Unknown(provider.to_owned()),
        }
    }
}

#[derive(Clone)]
pub struct VendorCredential {
    pub access_token: SecretString,
    pub upstream_account_id: Option<String>,
    pub project_id: Option<String>,
    pub kiro_profile_arn: Option<String>,
    pub kiro_region: Option<String>,
}

impl std::fmt::Debug for VendorCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VendorCredential")
            .field("access_token", &self.access_token)
            .field("upstream_account_id", &self.upstream_account_id)
            .field("project_id", &self.project_id)
            .field("kiro_region", &self.kiro_region)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct VendorQuotaRequest {
    pub provider: String,
    pub account_id: String,
    pub vendor: QuotaVendor,
    pub base_url: Option<String>,
    pub credential: VendorCredential,
    pub timeout_ms: u64,
    pub observed_headers: Option<BTreeMap<String, String>>,
    pub observed_sse_payload: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VendorFetchOutcome {
    Available {
        source: String,
        quota: Box<QuotaSnapshot>,
        headers: BTreeMap<String, String>,
    },
    AuthoritativeEmpty {
        source: String,
        headers: BTreeMap<String, String>,
    },
    Unavailable {
        reason: QuotaUnavailableReason,
        terminal: bool,
        status: Option<u16>,
        error_body: Option<Value>,
        headers: BTreeMap<String, String>,
    },
}

impl VendorFetchOutcome {
    pub fn available(source: impl Into<String>, quota: QuotaSnapshot) -> Self {
        Self::Available {
            source: source.into(),
            quota: Box::new(quota),
            headers: BTreeMap::new(),
        }
    }

    pub fn unavailable(reason: QuotaUnavailableReason, terminal: bool) -> Self {
        Self::Unavailable {
            reason,
            terminal,
            status: None,
            error_body: None,
            headers: BTreeMap::new(),
        }
    }
}

pub(crate) fn auth_bearer_request(
    method: QuotaHttpMethod,
    url: &str,
    token: &SecretString,
    mut headers: BTreeMap<String, String>,
    body: Vec<u8>,
    timeout_ms: u64,
) -> QuotaHttpRequest {
    headers
        .entry("Accept".to_owned())
        .or_insert_with(|| "application/json".to_owned());
    QuotaHttpRequest {
        method,
        url: url.to_owned(),
        headers,
        secret_headers: vec![(
            "Authorization".to_owned(),
            SecretString::new(format!("Bearer {}", token.expose_secret())),
        )],
        body,
        timeout_ms,
    }
}

/// Validate an optional operator-configured `base_url` for an OAuth vendor before sending
/// to the hardcoded canonical quota endpoint. Rejects inference paths and non-canonical origins.
pub(crate) fn validate_oauth_base_url(
    base_url: Option<&str>,
    allowed_bases: &[&str],
) -> Result<(), VendorFetchOutcome> {
    let Some(raw) = base_url else {
        return Ok(());
    };
    let parsed = parse_strict_https_url(raw, false).map_err(|err| {
        VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::HostPinRejected { reason: err.reason },
            false,
        )
    })?;
    if is_forbidden_inference_path(&parsed.path) {
        return Err(VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::InferencePathForbidden,
            false,
        ));
    }
    let canonical = parsed.canonical_base();
    if !allowed_bases
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&canonical))
    {
        return Err(VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::HostPinRejected {
                reason: "configured base_url is not a canonical vendor origin".to_owned(),
            },
            false,
        ));
    }
    Ok(())
}

/// Validates host pinning + zero-inference-turn guard BEFORE handing request to transport,
/// overwrites `request.url` with the canonicalized URL, blocks all `300..=399` redirects,
/// caps response body at 512 KiB, and parses JSON.
pub(crate) async fn execute_pinned_json<T: QuotaHttpTransport>(
    transport: &T,
    mut request: QuotaHttpRequest,
    allowed_hosts: &[&str],
) -> Result<Value, VendorFetchOutcome> {
    let parsed = validate_pinned_target_url(&request.url, allowed_hosts).map_err(|err| {
        VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::HostPinRejected { reason: err.reason },
            false,
        )
    })?;
    if is_forbidden_inference_path(&parsed.path) {
        return Err(VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::InferencePathForbidden,
            false,
        ));
    }
    request.url = parsed.canonical_url();
    let resp = transport.send(request).await.map_err(|err| {
        VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: http_error_to_failure(&err),
            },
            matches!(err, QuotaHttpError::DestinationBlocked(_)),
        )
    })?;

    if (300..400).contains(&resp.status) {
        return Err(VendorFetchOutcome::Unavailable {
            reason: QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::RedirectBlocked,
            },
            terminal: false,
            status: Some(resp.status),
            error_body: None,
            headers: resp.headers,
        });
    }

    if !(200..300).contains(&resp.status) {
        let error_body = if resp.body.len() <= 16_384 {
            serde_json::from_slice::<Value>(&resp.body).ok()
        } else {
            None
        };
        let terminal = (400..500).contains(&resp.status) && !matches!(resp.status, 402 | 408 | 429);
        return Err(VendorFetchOutcome::Unavailable {
            reason: QuotaUnavailableReason::ProbeFailed {
                code: http_status_to_failure(resp.status),
            },
            terminal,
            status: Some(resp.status),
            error_body,
            headers: resp.headers,
        });
    }

    if resp.body.len() > MAX_QUOTA_BODY_BYTES {
        return Err(VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::ResponseUnusable,
            },
            false,
        ));
    }

    serde_json::from_slice::<Value>(&resp.body).map_err(|_| {
        VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::ResponseUnusable,
            },
            false,
        )
    })
}

pub(crate) fn parse_json_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

pub(crate) fn parse_json_percent(value: Option<&Value>) -> Option<f64> {
    parse_json_f64(value).and_then(normalize_percent)
}

pub(crate) fn parse_json_reset_at(value: Option<&Value>) -> Option<u64> {
    if let Some(ms) = parse_json_f64(value).and_then(normalize_reset_at_ms) {
        return Some(ms);
    }
    value
        .and_then(Value::as_str)
        .and_then(parse_iso8601_timestamp_ms)
}

/// Dispatch one vendor quota probe. Unknown/unsupported vendors return typed `UnsupportedVendor`
/// without making any network call and NEVER fabricate 0% utilization.
pub async fn fetch_vendor_quota<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    match &req.vendor {
        QuotaVendor::ChatGpt => fetch_chatgpt_wham(transport, clock, req).await,
        QuotaVendor::Anthropic => fetch_anthropic_oauth(transport, clock, req).await,
        QuotaVendor::ClaudeCli | QuotaVendor::HeaderBased => fetch_header_based(clock, req),
        QuotaVendor::Kiro => fetch_kiro(transport, clock, req).await,
        QuotaVendor::MuseSubscription => fetch_muse_subscription(clock, req),
        QuotaVendor::MuseKey => fetch_muse_key(transport, clock, req).await,
        QuotaVendor::GrokLegacy => fetch_grok_legacy(transport, clock, req).await,
        QuotaVendor::Antigravity => fetch_antigravity(transport, clock, req).await,
        QuotaVendor::Cursor => fetch_cursor(transport, clock, req).await,
        QuotaVendor::Devin => fetch_devin(transport, clock, req).await,
        QuotaVendor::WorkBuddy => fetch_workbuddy(transport, clock, req).await,
        QuotaVendor::DshAccount => fetch_dsh(transport, req).await,
        QuotaVendor::KeyAuth(id) => match id.as_str() {
            "openrouter" => fetch_openrouter(transport, clock, req).await,
            "deepseek" => fetch_deepseek(transport, clock, req).await,
            "mistral" => fetch_mistral(transport, clock, req).await,
            "cline-pass" => fetch_cline(transport, clock, req).await,
            "ollama-cloud" => fetch_ollama_cloud(transport, clock, req).await,
            "zai" | "glm" | "glm-cn" | "zhipu-bigmodel-coding" => {
                fetch_zai(transport, clock, req).await
            }
            "minimax" | "minimax-cn" => fetch_minimax(transport, clock, req).await,
            "moonshot" => fetch_moonshot(transport, clock, req).await,
            "kimi" => fetch_kimi(transport, clock, req).await,
            other => fetch_extended_key_vendor(transport, clock, req, other).await,
        },
        QuotaVendor::Unknown(name) => VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::UnsupportedVendor {
                vendor: name.clone(),
            },
            false,
        ),
    }
}

async fn fetch_chatgpt_wham<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://chatgpt.com",
            "https://chatgpt.com/backend-api",
            "https://chatgpt.com/backend-api/codex",
            "https://chatgpt.com/backend-api/wham/usage",
        ],
    ) {
        return out;
    }
    let mut headers = BTreeMap::new();
    if let Some(id) = &req.credential.upstream_account_id {
        headers.insert("ChatGPT-Account-Id".to_owned(), id.clone());
    }
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://chatgpt.com/backend-api/wham/usage",
        &req.credential.access_token,
        headers,
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["chatgpt.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    if let Some(avail) = body
        .get("rate_limit_reset_credits")
        .and_then(|v| v.get("available_count"))
        .and_then(Value::as_u64)
    {
        quota.reset_credits = Some(avail);
    }
    if let Some(rl) = body.get("rate_limit").and_then(Value::as_object) {
        let primary = rl.get("primary_window").and_then(Value::as_object);
        let secondary = rl.get("secondary_window").and_then(Value::as_object);
        let tertiary = rl.get("tertiary_window").and_then(Value::as_object);
        let primary_secs = primary.and_then(|w| parse_json_f64(w.get("limit_window_seconds")));
        let primary_pct = primary.and_then(|w| parse_json_percent(w.get("used_percent")));
        let primary_reset = primary.and_then(|w| parse_json_reset_at(w.get("reset_at")));
        let secondary_pct = secondary.and_then(|w| parse_json_percent(w.get("used_percent")));
        let secondary_reset = secondary.and_then(|w| parse_json_reset_at(w.get("reset_at")));
        let tertiary_pct = tertiary.and_then(|w| parse_json_percent(w.get("used_percent")));
        let tertiary_reset = tertiary.and_then(|w| parse_json_reset_at(w.get("reset_at")));

        let short_primary = primary_secs.is_some_and(|s| s > 0.0 && s < 86_400.0);
        let monthly_primary =
            primary_secs.is_some_and(|s| s >= 28.0 * 86_400.0) && primary_pct.is_some();

        if short_primary {
            quota.five_hour_percent = primary_pct;
            quota.five_hour_reset_at = primary_reset;
            quota.short_window_seconds = primary_secs.map(|s| s.round() as u64);
            quota.weekly_percent = secondary_pct;
            quota.weekly_reset_at = secondary_reset;
        } else if monthly_primary {
            quota.monthly_percent = primary_pct;
            quota.monthly_reset_at = primary_reset;
            quota.weekly_percent = secondary_pct;
            quota.weekly_reset_at = secondary_reset;
        } else {
            quota.weekly_percent = primary_pct.or(secondary_pct);
            quota.weekly_reset_at = if primary_pct.is_some() {
                primary_reset
            } else {
                secondary_reset
            };
        }
        if quota.monthly_percent.is_none() && tertiary_pct.is_some() {
            quota.monthly_percent = tertiary_pct;
            quota.monthly_reset_at = tertiary_reset;
        }
    }
    if !quota.has_rows() && quota.reset_credits.is_none() {
        return VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::ResponseUnusable,
            },
            false,
        );
    }
    VendorFetchOutcome::available("chatgpt:wham", quota)
}

async fn fetch_anthropic_oauth<T: QuotaHttpTransport, C: QuotaClock>(
    transport: &T,
    clock: &C,
    req: &VendorQuotaRequest,
) -> VendorFetchOutcome {
    if let Err(out) = validate_oauth_base_url(
        req.base_url.as_deref(),
        &[
            "https://api.anthropic.com",
            "https://api.anthropic.com/v1",
            "https://api.anthropic.com/api/oauth/usage",
        ],
    ) {
        return out;
    }
    let mut headers = BTreeMap::new();
    headers.insert(
        "anthropic-beta".to_owned(),
        "claude-code-20250219,oauth-2025-04-20".to_owned(),
    );
    let http = auth_bearer_request(
        QuotaHttpMethod::Get,
        "https://api.anthropic.com/api/oauth/usage",
        &req.credential.access_token,
        headers,
        Vec::new(),
        req.timeout_ms,
    );
    let body = match execute_pinned_json(transport, http, &["api.anthropic.com"]).await {
        Ok(b) => b,
        Err(out) => return out,
    };
    let mut quota = QuotaSnapshot::empty(clock.now_ms());
    let mut represented_session = false;
    let mut represented_weekly = false;
    if let Some(limits) = body.get("limits").and_then(Value::as_array) {
        for row in limits {
            let Some(kind) = row.get("kind").and_then(Value::as_str) else {
                continue;
            };
            let Some(pct) = parse_json_percent(row.get("percent")) else {
                continue;
            };
            let reset = parse_json_reset_at(row.get("resets_at"));
            let active = row
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            match kind {
                "session" if active => {
                    represented_session = true;
                    quota.five_hour_percent = Some(pct);
                    quota.five_hour_reset_at = reset;
                }
                "session" => {
                    represented_session = true;
                    quota.display_windows.push(QuotaWindow {
                        label: "5h".to_owned(),
                        display_label: None,
                        percent: pct,
                        reset_at: reset,
                        scope: None,
                        model_id: None,
                        weekly_allowance_percent: None,
                        rejected: None,
                    });
                }
                "weekly_all" => {
                    represented_weekly = true;
                    quota.weekly_percent = Some(pct);
                    quota.weekly_reset_at = reset;
                }
                "weekly_scoped" => {
                    let label = row
                        .get("scope")
                        .and_then(|s| s.get("model"))
                        .and_then(|m| m.get("display_name"))
                        .and_then(Value::as_str)
                        .unwrap_or("Scoped");
                    let win = QuotaWindow {
                        label: label.to_owned(),
                        display_label: None,
                        percent: pct,
                        reset_at: reset,
                        scope: Some("model".to_owned()),
                        model_id: None,
                        weekly_allowance_percent: None,
                        rejected: None,
                    };
                    if active {
                        quota.custom_windows.push(win);
                    } else {
                        quota.display_windows.push(win);
                    }
                }
                _ => {}
            }
        }
    }
    if !represented_session
        && quota.five_hour_percent.is_none()
        && let Some(fh) = body.get("five_hour")
        && let Some(pct) = parse_json_percent(fh.get("utilization"))
    {
        quota.five_hour_percent = Some(pct);
        quota.five_hour_reset_at = parse_json_reset_at(fh.get("resets_at"));
    }
    if !represented_weekly
        && quota.weekly_percent.is_none()
        && let Some(wk) = body.get("seven_day")
        && let Some(pct) = parse_json_percent(wk.get("utilization"))
    {
        quota.weekly_percent = Some(pct);
        quota.weekly_reset_at = parse_json_reset_at(wk.get("resets_at"));
    }
    if !quota.has_rows()
        && let Some(extra) = body.get("extra_usage").and_then(Value::as_object)
        && extra.get("is_enabled").and_then(Value::as_bool) == Some(true)
        && let Some(pct) = parse_json_percent(extra.get("utilization"))
    {
        quota.monthly_percent = Some(pct);
    }
    if !quota.has_rows() {
        return VendorFetchOutcome::unavailable(
            QuotaUnavailableReason::ProbeFailed {
                code: QuotaFailureCode::ResponseUnusable,
            },
            false,
        );
    }
    VendorFetchOutcome::available("anthropic:oauth-usage", quota)
}
