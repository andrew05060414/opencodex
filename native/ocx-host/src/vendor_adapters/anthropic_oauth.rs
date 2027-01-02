//! P15-35: Anthropic OAuth & DSH Account pure request protocol.
//!
//! Authority: `src/adapters/anthropic/client-identity.ts`, `src/adapters/client-fingerprint.ts`,
//! `src/adapters/anthropic-wire.ts`, `src/adapters/anthropic/passthrough.ts`,
//! `src/providers/anthropic-instance-id.ts`, `src/adapters/dsh-account.ts`,
//! `src/providers/dsh-account-destination.ts`.

use std::collections::HashSet;
use std::fmt;

use crate::secret::{SecretString, redact_url_userinfo};

pub use super::anthropic_identity::{
    AnthropicClientIdentity, CLAUDE_CLI_RUNTIME_VERSION, CLAUDE_CLI_SDK_PACKAGE_VERSION,
    CLAUDE_CLI_USER_AGENT, CLAUDE_CLI_VERSION, StainlessPlatform, apply_anthropic_client_identity,
    capture_anthropic_client_identity, claude_code_headers, claude_code_session_id,
    intercept_entrypoint,
};
pub use super::dsh_account::{
    DSH_ACCOUNT_DEFAULT_MESSAGES_URL, DSH_ACCOUNT_HOST, DshAccountRequestInput,
    build_dsh_account_request, format_dsh_error_body, resolve_dsh_account_messages_url,
};
use super::origin_guard::{
    OrderedHeaders, ParsedUrl, first_header_with_control_bytes, has_header_crlf_or_nul,
    random_uuid_v4, resolve_redirect_target,
};

pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";
pub const FIRST_PARTY_ANTHROPIC_HOST: &str = "api.anthropic.com";
pub const ANTHROPIC_OAUTH_BETA: &str = "claude-code-20250219,oauth-2025-04-20";
pub const ANTHROPIC_FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
pub const CLAUDE_CODE_SYSTEM_INSTRUCTION: &str =
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
pub const CLAUDE_TOOL_PREFIX: &str = "custom_";

const ANTHROPIC_BUILTIN_TOOLS: [&str; 4] =
    ["web_search", "code_execution", "text_editor", "computer"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnthropicOAuthError {
    MissingToken(&'static str),
    MalformedBaseUrl(String),
    UnresolvedPlaceholder(String),
    UntrustedDestination(String),
    PoolIsolationViolation {
        requested: String,
        credential_pool: String,
    },
    UnmarkedSecondaryPoolRow,
    CredentialHeaderOverridden,
    CrossOriginRedirectBlocked {
        status: u16,
        target_origin: String,
    },
    ReservedDshHeader(String),
    UntrustedDshDestination(String),
    InvalidHeaderControlBytes(String),
}

impl fmt::Display for AnthropicOAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingToken(msg) => f.write_str(msg),
            Self::MalformedBaseUrl(msg) => {
                write!(f, "anthropic provider has malformed baseUrl: {msg}")
            }
            Self::UnresolvedPlaceholder(p) => {
                write!(f, "anthropic baseUrl contains unresolved {p}")
            }
            Self::UntrustedDestination(msg) | Self::UntrustedDshDestination(msg) => f.write_str(msg),
            Self::PoolIsolationViolation {
                requested,
                credential_pool,
            } => write!(
                f,
                "Anthropic OAuth pool isolation violation: requested '{requested}' cannot use credential from '{credential_pool}'"
            ),
            Self::UnmarkedSecondaryPoolRow => f.write_str(
                "provider 'anthropic2' lacks explicit anthropicOAuthInstance=\"anthropic2\" pool marker",
            ),
            Self::CredentialHeaderOverridden => {
                f.write_str("native OAuth serving credential was overridden by provider headers")
            }
            Self::CrossOriginRedirectBlocked {
                status,
                target_origin,
            } => write!(
                f,
                "Anthropic OAuth blocked HTTP {status} redirect to {target_origin} (manual redirect policy prevents token leakage)"
            ),
            Self::ReservedDshHeader(key) => write!(
                f,
                "Reserved header \"{key}\" cannot be overridden in dsh-account provider configuration"
            ),
            Self::InvalidHeaderControlBytes(name) => write!(
                f,
                "Header \"{name}\" contains forbidden CR/LF/NUL control bytes"
            ),
        }
    }
}

impl std::error::Error for AnthropicOAuthError {}

/// Builtin Anthropic OAuth account-pool instances (`anthropic` vs `anthropic2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnthropicInstanceId {
    Anthropic,
    Anthropic2,
}

impl AnthropicInstanceId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Anthropic2 => "anthropic2",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "anthropic" => Some(Self::Anthropic),
            "anthropic2" => Some(Self::Anthropic2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicInstanceRow {
    pub adapter: String,
    pub auth_mode: String,
    pub base_url: String,
    pub anthropic_oauth_instance: Option<String>,
    pub disabled: bool,
}

pub fn anthropic_instance_row_shape_matches(
    name: &str,
    row: Option<&AnthropicInstanceRow>,
) -> bool {
    if name == "anthropic" {
        return true;
    }
    if name != "anthropic2" {
        return false;
    }
    let Some(row) = row else {
        return false;
    };
    row.anthropic_oauth_instance.as_deref() == Some("anthropic2")
        && row.adapter == "anthropic"
        && row.auth_mode == "oauth"
}

pub fn resolve_anthropic_pool_instance(
    name: &str,
    row: Option<&AnthropicInstanceRow>,
) -> Result<AnthropicInstanceId, AnthropicOAuthError> {
    let Some(id) = AnthropicInstanceId::parse(name) else {
        return Err(AnthropicOAuthError::PoolIsolationViolation {
            requested: name.to_owned(),
            credential_pool: "none".to_owned(),
        });
    };
    if id == AnthropicInstanceId::Anthropic {
        return Ok(id);
    }
    let Some(row) = row else {
        return Err(AnthropicOAuthError::UnmarkedSecondaryPoolRow);
    };
    if row.disabled || !anthropic_instance_row_shape_matches(name, Some(row)) {
        return Err(AnthropicOAuthError::UnmarkedSecondaryPoolRow);
    }
    Ok(AnthropicInstanceId::Anthropic2)
}

pub fn verify_anthropic_pool_isolation(
    requested: AnthropicInstanceId,
    credential_pool: AnthropicInstanceId,
) -> Result<(), AnthropicOAuthError> {
    if requested != credential_pool {
        return Err(AnthropicOAuthError::PoolIsolationViolation {
            requested: requested.as_str().to_owned(),
            credential_pool: credential_pool.as_str().to_owned(),
        });
    }
    Ok(())
}

pub fn is_first_party_anthropic_url(base_url: &str) -> bool {
    let Ok(parsed) = ParsedUrl::parse(base_url) else {
        return false;
    };
    parsed.is_default_https() && parsed.host == FIRST_PARTY_ANTHROPIC_HOST
}

pub fn resolve_anthropic_messages_url(base_url: &str) -> Result<String, AnthropicOAuthError> {
    let _parsed = ParsedUrl::parse(base_url)
        .map_err(|_| AnthropicOAuthError::MalformedBaseUrl(redact_url_userinfo(base_url)))?;
    let trimmed = base_url.trim().trim_end_matches('/');
    let stripped = strip_suffix_ascii_case(trimmed, "/v1/messages")
        .or_else(|| strip_suffix_ascii_case(trimmed, "/v1"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    let url = format!("{stripped}/v1/messages");
    if let Some(open) = url.find('{')
        && let Some(rel_close) = url[open..].find('}')
    {
        return Err(AnthropicOAuthError::UnresolvedPlaceholder(
            url[open..=open + rel_close].to_owned(),
        ));
    }
    Ok(url)
}

fn strip_suffix_ascii_case<'a>(input: &'a str, suffix: &str) -> Option<&'a str> {
    if input.len() < suffix.len() {
        return None;
    }
    let split = input.len() - suffix.len();
    if input[split..].eq_ignore_ascii_case(suffix) {
        Some(&input[..split])
    } else {
        None
    }
}

pub fn apply_claude_tool_prefix(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if ANTHROPIC_BUILTIN_TOOLS.contains(&lower.as_str()) || lower.starts_with(CLAUDE_TOOL_PREFIX) {
        return name.to_owned();
    }
    format!("{CLAUDE_TOOL_PREFIX}{name}")
}

pub fn strip_claude_tool_prefix(name: &str) -> &str {
    name.strip_prefix(CLAUDE_TOOL_PREFIX).unwrap_or(name)
}

pub fn merge_anthropic_beta_header(headers: &mut OrderedHeaders, extra_betas: &[&str]) {
    let existing = headers.remove_case_insensitive("anthropic-beta");
    let mut tokens: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_list = |raw: &str| {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if seen.insert(lower) {
                tokens.push(trimmed.to_owned());
            }
        }
    };
    for raw in &existing {
        push_list(raw);
    }
    for &extra in extra_betas {
        push_list(extra);
    }
    if !tokens.is_empty() {
        headers.set("anthropic-beta", tokens.join(","));
    }
}

#[derive(Debug, Clone)]
pub struct AnthropicOAuthRequestInput {
    pub requested_instance: AnthropicInstanceId,
    pub credential_pool: AnthropicInstanceId,
    pub instance_row: Option<AnthropicInstanceRow>,
    pub base_url: String,
    pub access_token: SecretString,
    pub stream: bool,
    pub session_key: Option<String>,
    pub client_request_id: Option<String>,
    pub operator_headers: OrderedHeaders,
    pub extra_betas: Vec<String>,
    pub client_identity: Option<AnthropicClientIdentity>,
    pub platform: StainlessPlatform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltVendorRequest {
    pub url: String,
    pub headers: OrderedHeaders,
    pub redirect_manual: bool,
}

/// Builds an Anthropic OAuth Messages request with exact TS header names, casing, and ordering.
/// Fails closed with ZERO token bytes emitted on custom/rewritten host or pool mismatch.
pub fn build_anthropic_oauth_request(
    input: &AnthropicOAuthRequestInput,
) -> Result<BuiltVendorRequest, AnthropicOAuthError> {
    let resolved_pool = resolve_anthropic_pool_instance(
        input.requested_instance.as_str(),
        input.instance_row.as_ref(),
    )?;
    verify_anthropic_pool_isolation(resolved_pool, input.credential_pool)?;

    if !is_first_party_anthropic_url(&input.base_url) {
        return Err(AnthropicOAuthError::UntrustedDestination(
            "Anthropic OAuth credentials may only be dispatched to https://api.anthropic.com"
                .to_owned(),
        ));
    }

    let url = resolve_anthropic_messages_url(&input.base_url)?;
    if !is_first_party_anthropic_url(&url) {
        return Err(AnthropicOAuthError::UntrustedDestination(
            "Anthropic OAuth resolved URL left https://api.anthropic.com".to_owned(),
        ));
    }

    let token = input
        .access_token
        .trim_non_empty()
        .ok_or(AnthropicOAuthError::MissingToken(
            "anthropic oauth token missing — run ocx login anthropic",
        ))?;
    if token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(AnthropicOAuthError::MissingToken(
            "anthropic oauth token contains invalid whitespace or control bytes",
        ));
    }

    let mut headers = OrderedHeaders::new();
    headers.set("Content-Type", "application/json");
    headers.set("anthropic-version", ANTHROPIC_API_VERSION);
    headers.set(
        "Accept",
        if input.stream {
            "text/event-stream"
        } else {
            "application/json"
        },
    );
    headers.set(
        "User-Agent",
        format!("@anthropic-ai/sdk/{CLAUDE_CLI_SDK_PACKAGE_VERSION}"),
    );

    headers.set("Authorization", format!("Bearer {token}"));
    headers.set("anthropic-beta", ANTHROPIC_OAUTH_BETA);
    headers.set("User-Agent", CLAUDE_CLI_USER_AGENT);
    for (name, value) in claude_code_headers(&input.platform) {
        headers.set(name, value);
    }
    let clean_token = SecretString::new(token);
    headers.set(
        "X-Claude-Code-Session-Id",
        claude_code_session_id(Some(&clean_token), input.session_key.as_deref()),
    );
    let client_req_id = input
        .client_request_id
        .clone()
        .unwrap_or_else(random_uuid_v4);
    if has_header_crlf_or_nul(&client_req_id) {
        return Err(AnthropicOAuthError::InvalidHeaderControlBytes(
            "x-client-request-id".to_owned(),
        ));
    }
    headers.set("x-client-request-id", client_req_id);

    for (name, value) in input.operator_headers.iter() {
        if has_header_crlf_or_nul(name) || has_header_crlf_or_nul(value) {
            return Err(AnthropicOAuthError::InvalidHeaderControlBytes(name.clone()));
        }
        if name.eq_ignore_ascii_case("anthropic-beta") {
            let extra = [value.as_str()];
            merge_anthropic_beta_header(&mut headers, &extra);
        } else {
            headers.set(name.clone(), value.clone());
        }
    }

    if headers.get_case_insensitive("authorization") != Some(&format!("Bearer {token}"))
        || headers.has_case_insensitive("x-api-key")
    {
        return Err(AnthropicOAuthError::CredentialHeaderOverridden);
    }

    apply_anthropic_client_identity(
        &mut headers,
        input.client_identity.as_ref(),
        &input.operator_headers,
    );

    if input.extra_betas.iter().any(|b| has_header_crlf_or_nul(b)) {
        return Err(AnthropicOAuthError::InvalidHeaderControlBytes(
            "anthropic-beta".to_owned(),
        ));
    }
    let refs: Vec<&str> = input.extra_betas.iter().map(String::as_str).collect();
    merge_anthropic_beta_header(&mut headers, &refs);

    if let Some(bad) = first_header_with_control_bytes(&headers) {
        return Err(AnthropicOAuthError::InvalidHeaderControlBytes(
            bad.to_owned(),
        ));
    }

    Ok(BuiltVendorRequest {
        url,
        headers,
        redirect_manual: true,
    })
}

/// Fail-closed redirect guard for Anthropic OAuth & DSH: refuses any 3xx redirect so credentials
/// are never auto-forwarded across origins or hosts.
pub fn guard_anthropic_redirect(
    request_url: &str,
    status: u16,
    location: Option<&str>,
) -> Result<(), AnthropicOAuthError> {
    if !(300..400).contains(&status) {
        return Ok(());
    }
    let target_origin = location
        .and_then(|loc| resolve_redirect_target(request_url, loc).ok())
        .map(|u| u.origin_string())
        .unwrap_or_else(|| "unknown-origin".to_owned());
    Err(AnthropicOAuthError::CrossOriginRedirectBlocked {
        status,
        target_origin,
    })
}
