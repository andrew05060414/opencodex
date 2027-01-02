//! P15-41: GitHub Copilot pure protocol (per-account host allowlist, auto negotiation,
//! and strict single-retry-on-401 cap).
//!
//! Authority: `src/oauth/github-copilot-host.ts`, `src/oauth/github-copilot.ts`,
//! `src/providers/github-copilot-transport.ts`, `src/providers/github-copilot-auto.ts`,
//! `src/server/responses/transport-copilot-negotiation.ts`,
//! `src/server/responses/adapter-credential-recovery.ts`.

use std::fmt;

use super::origin_guard::{OrderedHeaders, ParsedUrl, first_header_with_control_bytes};

pub const GITHUB_COPILOT_DEFAULT_HOST: &str = "github.com";
pub const GITHUB_COPILOT_DEFAULT_API_BASE: &str = "https://api.githubcopilot.com";
pub const GITHUB_COPILOT_OAUTH_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const GITHUB_DEVICE_VERIFY_PATH: &str = "/login/device";
pub const GITHUB_COPILOT_API_VERSION: &str = "2026-08-01";
pub const GITHUB_COPILOT_MAX_401_RETRIES: u32 = 1;
pub const COPILOT_MAX_SESSION_TOKEN_LEN: usize = 32_768;

pub const GITHUB_COPILOT_EDITOR_HEADERS: [(&str, &str); 5] = [
    ("Editor-Version", "opencodex/0.1.0"),
    ("Editor-Plugin-Version", "opencodex/0.1.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
    ("User-Agent", "opencodex"),
    ("Accept", "application/json"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubCopilotError {
    InvalidHostConfig,
    EndpointOutsideTenant(String),
    InvalidUserCode,
    InvalidSessionToken,
    SessionExpired,
    NoEligibleAutoModel,
    UnsupportedAutoEndpoint,
    InvalidHeaderControlBytes(String),
}

impl fmt::Display for GithubCopilotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHostConfig => f.write_str("Invalid GitHub Copilot host configuration"),
            Self::EndpointOutsideTenant(msg) => f.write_str(msg),
            Self::InvalidUserCode => {
                f.write_str("GitHub Copilot device flow returned an invalid user code")
            }
            Self::InvalidSessionToken => {
                f.write_str("GitHub Copilot Auto session omitted its routing credentials")
            }
            Self::SessionExpired => f.write_str("GitHub Copilot Auto session is already expired"),
            Self::NoEligibleAutoModel => {
                f.write_str("GitHub Copilot Auto intent returned no eligible model")
            }
            Self::UnsupportedAutoEndpoint => f.write_str(
                "GitHub Copilot Auto selected a model with no supported inference endpoint",
            ),
            Self::InvalidHeaderControlBytes(name) => write!(
                f,
                "Header '{name}' contains forbidden CR/LF/NUL control bytes"
            ),
        }
    }
}

impl std::error::Error for GithubCopilotError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubCopilotEndpoints {
    pub host: String,
    pub enterprise: bool,
    pub sign_in_origin: String,
    pub device_code_url: String,
    pub access_token_url: String,
    pub api_origin: String,
    pub copilot_token_url: String,
    pub user_url: String,
    pub default_api_base: String,
}

fn is_valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && (last.is_ascii_lowercase() || last.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn is_ghe_tenant_host(host: &str) -> bool {
    let Some(tenant) = host.strip_suffix(".ghe.com") else {
        return false;
    };
    !tenant.contains('.') && is_valid_dns_label(tenant)
}

fn is_public_copilot_api_host(host: &str) -> bool {
    let Some(prefix) = host.strip_suffix(".githubcopilot.com") else {
        return false;
    };
    !prefix.is_empty() && prefix.split('.').all(is_valid_dns_label)
}

fn tenant_from_copilot_inference_host(host: &str) -> Option<&str> {
    let rest = host
        .strip_prefix("copilot-api.")
        .or_else(|| host.strip_prefix("copilot-proxy."))?;
    let tenant = rest.strip_suffix(".ghe.com")?;
    (!tenant.contains('.') && is_valid_dns_label(tenant)).then_some(tenant)
}

/// Normalizes `github.com` or a single-subdomain `<tenant>.ghe.com` host.
pub fn normalize_github_copilot_host(raw: &str) -> Option<String> {
    let host = raw.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    if host == GITHUB_COPILOT_DEFAULT_HOST || is_ghe_tenant_host(&host) {
        return Some(host);
    }
    None
}

pub fn github_copilot_endpoints(
    host_input: Option<&str>,
) -> Result<GithubCopilotEndpoints, GithubCopilotError> {
    let host = normalize_github_copilot_host(host_input.unwrap_or(GITHUB_COPILOT_DEFAULT_HOST))
        .ok_or(GithubCopilotError::InvalidHostConfig)?;
    if host == GITHUB_COPILOT_DEFAULT_HOST {
        return Ok(GithubCopilotEndpoints {
            host,
            enterprise: false,
            sign_in_origin: "https://github.com".to_owned(),
            device_code_url: "https://github.com/login/device/code".to_owned(),
            access_token_url: "https://github.com/login/oauth/access_token".to_owned(),
            api_origin: "https://api.github.com".to_owned(),
            copilot_token_url: "https://api.github.com/copilot_internal/v2/token".to_owned(),
            user_url: "https://api.github.com/user".to_owned(),
            default_api_base: GITHUB_COPILOT_DEFAULT_API_BASE.to_owned(),
        });
    }
    let api_origin = format!("https://api.{host}");
    let default_api_base = format!("https://copilot-api.{host}");
    Ok(GithubCopilotEndpoints {
        enterprise: true,
        sign_in_origin: format!("https://{host}"),
        device_code_url: format!("https://{host}/login/device/code"),
        access_token_url: format!("https://{host}/login/oauth/access_token"),
        copilot_token_url: format!("{api_origin}/copilot_internal/v2/token"),
        user_url: format!("{api_origin}/user"),
        api_origin,
        default_api_base,
        host,
    })
}

pub fn github_copilot_host_from_api_base(raw: Option<&str>) -> Option<String> {
    let parsed = ParsedUrl::parse(raw?.trim()).ok()?;
    if !parsed.is_default_https() {
        return None;
    }
    if is_public_copilot_api_host(&parsed.host) {
        return Some(GITHUB_COPILOT_DEFAULT_HOST.to_owned());
    }
    let tenant = tenant_from_copilot_inference_host(&parsed.host)?;
    normalize_github_copilot_host(&format!("{tenant}.ghe.com"))
}

pub fn github_copilot_credential_host(
    github_copilot_host: Option<&str>,
    api_base_url: Option<&str>,
) -> Result<String, GithubCopilotError> {
    if let Some(raw_host) = github_copilot_host {
        return normalize_github_copilot_host(raw_host)
            .ok_or(GithubCopilotError::InvalidHostConfig);
    }
    Ok(github_copilot_host_from_api_base(api_base_url)
        .unwrap_or_else(|| GITHUB_COPILOT_DEFAULT_HOST.to_owned()))
}

/// Tight per-account allowlist for Copilot API origins. Rejects HTTP, IPs, localhost, userinfo,
/// non-443 ports, and cross-tenant origins (enterprise accounts never match public `*.githubcopilot.com`
/// or another tenant's `*.ghe.com`).
pub fn validate_copilot_api_base_url(
    raw: Option<&str>,
    expected_host_input: Option<&str>,
) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expected_host = match expected_host_input {
        Some(h) => Some(normalize_github_copilot_host(h)?),
        None => None,
    };
    let parsed = ParsedUrl::parse(trimmed).ok()?;
    if !parsed.is_default_https() || parsed.is_ip_or_localhost() {
        return None;
    }
    match expected_host.as_deref() {
        Some(GITHUB_COPILOT_DEFAULT_HOST) => {
            if !is_public_copilot_api_host(&parsed.host) {
                return None;
            }
        }
        Some(tenant_host) => {
            if parsed.host != format!("copilot-api.{tenant_host}")
                && parsed.host != format!("copilot-proxy.{tenant_host}")
            {
                return None;
            }
        }
        None => {
            if !is_public_copilot_api_host(&parsed.host)
                && tenant_from_copilot_inference_host(&parsed.host).is_none()
            {
                return None;
            }
        }
    }
    Some(format!("https://{}", parsed.host))
}

pub fn resolve_copilot_api_base_url(
    raw: Option<&str>,
    host_input: Option<&str>,
) -> Result<String, GithubCopilotError> {
    let Some(raw_host) = host_input else {
        return Ok(validate_copilot_api_base_url(raw, None)
            .unwrap_or_else(|| GITHUB_COPILOT_DEFAULT_API_BASE.to_owned()));
    };
    let host =
        normalize_github_copilot_host(raw_host).ok_or(GithubCopilotError::InvalidHostConfig)?;
    if let Some(valid) = validate_copilot_api_base_url(raw, Some(&host)) {
        return Ok(valid);
    }
    let endpoints = github_copilot_endpoints(Some(&host))?;
    if host == GITHUB_COPILOT_DEFAULT_HOST {
        return Ok(endpoints.default_api_base);
    }
    if raw.map(str::trim).unwrap_or("").is_empty() {
        return Ok(endpoints.default_api_base);
    }
    Err(GithubCopilotError::EndpointOutsideTenant(
        "GitHub Copilot returned an inference endpoint outside the configured enterprise host"
            .to_owned(),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCopilotTransport {
    pub account_host: String,
    pub base_url: String,
    pub headers: OrderedHeaders,
}

/// Resolves Copilot base URL and editor headers while enforcing per-account host allowlisting.
pub fn resolve_github_copilot_transport(
    oauth: bool,
    configured_host: Option<&str>,
    provider_base_url: Option<&str>,
    token_api_base_url: Option<&str>,
    operator_headers: &OrderedHeaders,
) -> Result<ResolvedCopilotTransport, GithubCopilotError> {
    let mut headers = OrderedHeaders::new();
    for &(name, value) in &GITHUB_COPILOT_EDITOR_HEADERS {
        if !operator_headers.has_case_insensitive(name) {
            headers.set(name, value);
        }
    }
    for (name, value) in operator_headers.iter() {
        headers.set(name.clone(), value.clone());
    }
    if let Some(bad) = first_header_with_control_bytes(&headers) {
        return Err(GithubCopilotError::InvalidHeaderControlBytes(
            bad.to_owned(),
        ));
    }

    let normalized_host = match configured_host {
        None => Some(GITHUB_COPILOT_DEFAULT_HOST.to_owned()),
        Some(raw) => normalize_github_copilot_host(raw),
    };
    if oauth && normalized_host.is_none() {
        return Err(GithubCopilotError::InvalidHostConfig);
    }
    let effective_host = normalized_host.unwrap_or_else(|| GITHUB_COPILOT_DEFAULT_HOST.to_owned());
    let endpoints = github_copilot_endpoints(Some(&effective_host))?;

    let base_url = if oauth {
        validate_copilot_api_base_url(token_api_base_url, Some(&effective_host))
            .or_else(|| validate_copilot_api_base_url(provider_base_url, Some(&effective_host)))
            .unwrap_or(endpoints.default_api_base)
    } else {
        token_api_base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| provider_base_url.map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or(GITHUB_COPILOT_DEFAULT_API_BASE)
            .to_owned()
    };

    Ok(ResolvedCopilotTransport {
        account_host: effective_host,
        base_url,
        headers,
    })
}

pub fn build_github_device_verify_url(
    user_code: &str,
    host: Option<&str>,
) -> Result<String, GithubCopilotError> {
    let code = user_code.trim();
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(GithubCopilotError::InvalidUserCode);
    }
    let endpoints = github_copilot_endpoints(host)?;
    Ok(format!(
        "{}{GITHUB_DEVICE_VERIFY_PATH}?user_code={code}",
        endpoints.sign_in_origin
    ))
}

pub fn is_allowed_github_device_verify_url(url: &str, host: Option<&str>) -> bool {
    let Some(expected_host) =
        normalize_github_copilot_host(host.unwrap_or(GITHUB_COPILOT_DEFAULT_HOST))
    else {
        return false;
    };
    let Ok(parsed) = ParsedUrl::parse(url) else {
        return false;
    };
    if !parsed.is_default_https() || parsed.host != expected_host {
        return false;
    }
    let trimmed_path = parsed.path.trim_end_matches('/');
    trimmed_path == GITHUB_DEVICE_VERIFY_PATH
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotModelRow {
    pub id: String,
    pub model_picker_enabled: Option<bool>,
    pub supported_endpoints: Vec<String>,
}

pub fn copilot_requires_auto(models: &[CopilotModelRow]) -> bool {
    !models.is_empty() && models.iter().all(|m| m.model_picker_enabled == Some(false))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotAutoAdapter {
    OpenAiResponses,
    OpenAiChat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotAutoSelection {
    pub model_id: String,
    pub adapter: CopilotAutoAdapter,
    pub path: &'static str,
    pub api_version: &'static str,
}

pub fn select_copilot_auto_route(
    models: &[CopilotModelRow],
    session_token: &str,
    expires_at_ms: u64,
    now_ms: u64,
    available_pool: &[String],
    candidate_models: &[String],
) -> Result<CopilotAutoSelection, GithubCopilotError> {
    if session_token.is_empty()
        || session_token.len() > COPILOT_MAX_SESSION_TOKEN_LEN
        || !session_token.bytes().all(|b| (0x21..=0x7e).contains(&b))
        || available_pool.is_empty()
    {
        return Err(GithubCopilotError::InvalidSessionToken);
    }
    if expires_at_ms <= now_ms.saturating_add(1_000) {
        return Err(GithubCopilotError::SessionExpired);
    }
    let selected_id = candidate_models
        .iter()
        .find(|cand| available_pool.iter().any(|p| p == *cand))
        .ok_or(GithubCopilotError::NoEligibleAutoModel)?;
    let model_row = models
        .iter()
        .find(|m| &m.id == selected_id)
        .ok_or(GithubCopilotError::UnsupportedAutoEndpoint)?;
    let (adapter, path) = if model_row
        .supported_endpoints
        .iter()
        .any(|e| e == "/responses")
    {
        (CopilotAutoAdapter::OpenAiResponses, "/responses")
    } else if model_row
        .supported_endpoints
        .iter()
        .any(|e| e == "/chat/completions")
    {
        (CopilotAutoAdapter::OpenAiChat, "/chat/completions")
    } else {
        return Err(GithubCopilotError::UnsupportedAutoEndpoint);
    };
    Ok(CopilotAutoSelection {
        model_id: selected_id.clone(),
        adapter,
        path,
        api_version: GITHUB_COPILOT_API_VERSION,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copilot401Phase {
    AutoNegotiation,
    Inference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copilot401Decision {
    RefreshAndRetryOnce,
    StopRetryCapReached,
    StopNotEligible,
}

/// Strict single-retry-on-401 cap across BOTH Copilot Auto negotiation and inference dispatch
/// (matching `copilotNegotiationRefreshed || oauth401ReplayAttempted`).
#[derive(Debug, Clone)]
pub struct Copilot401RetryGuard {
    account_host: String,
    oauth_mode: bool,
    retries_used: u32,
    negotiation_refreshed: bool,
    inference_replayed: bool,
}

impl Copilot401RetryGuard {
    pub fn new(
        account_host: impl Into<String>,
        oauth_mode: bool,
    ) -> Result<Self, GithubCopilotError> {
        let host = normalize_github_copilot_host(&account_host.into())
            .ok_or(GithubCopilotError::InvalidHostConfig)?;
        Ok(Self {
            account_host: host,
            oauth_mode,
            retries_used: 0,
            negotiation_refreshed: false,
            inference_replayed: false,
        })
    }

    pub fn account_host(&self) -> &str {
        &self.account_host
    }

    pub fn retries_used(&self) -> u32 {
        self.retries_used
    }

    pub fn evaluate_401(
        &mut self,
        phase: Copilot401Phase,
        status: u16,
        permanent_account_refusal: bool,
        send_budget_exhausted: bool,
    ) -> Copilot401Decision {
        if status != 401 || !self.oauth_mode || permanent_account_refusal || send_budget_exhausted {
            return Copilot401Decision::StopNotEligible;
        }
        if self.retries_used >= GITHUB_COPILOT_MAX_401_RETRIES
            || self.negotiation_refreshed
            || self.inference_replayed
        {
            return Copilot401Decision::StopRetryCapReached;
        }
        self.retries_used += 1;
        match phase {
            Copilot401Phase::AutoNegotiation => self.negotiation_refreshed = true,
            Copilot401Phase::Inference => self.inference_replayed = true,
        }
        Copilot401Decision::RefreshAndRetryOnce
    }

    /// Validates that a refreshed Copilot token's `apiBaseUrl` remains pinned to this account's
    /// allowlisted host before executing the single retry.
    pub fn validate_refreshed_origin(
        &self,
        refreshed_api_base_url: Option<&str>,
    ) -> Result<String, GithubCopilotError> {
        resolve_copilot_api_base_url(refreshed_api_base_url, Some(&self.account_host))
    }
}
