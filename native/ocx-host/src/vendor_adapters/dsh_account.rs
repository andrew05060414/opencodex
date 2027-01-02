//! DeepSeek Harness (DSH) Account pure request builder.
//!
//! Authority: `src/adapters/dsh-account.ts`, `src/providers/dsh-account-destination.ts`.

use crate::secret::SecretString;

use super::anthropic_identity::CLAUDE_CLI_SDK_PACKAGE_VERSION;
use super::anthropic_oauth::{ANTHROPIC_API_VERSION, AnthropicOAuthError, BuiltVendorRequest};
use super::origin_guard::{OrderedHeaders, ParsedUrl, has_header_crlf_or_nul};

pub const DSH_ACCOUNT_DEFAULT_MESSAGES_URL: &str = "https://api.deepseek.com/anthropic/v1/messages";
pub const DSH_ACCOUNT_HOST: &str = "api.deepseek.com";

const DSH_RESERVED_HEADERS: [&str; 5] = [
    "x-dsh-auth-token",
    "anthropic-version",
    "authorization",
    "x-api-key",
    "host",
];

const DSH_STRIPPED_HEADERS: [&str; 7] = [
    "authorization",
    "x-api-key",
    "x-dsh-auth-token",
    "anthropic-version",
    "anthropic-beta",
    "x-claude-code-session-id",
    "x-client-request-id",
];

/// Pins DSH account requests strictly to `https://api.deepseek.com/anthropic/v1/messages`.
pub fn resolve_dsh_account_messages_url(
    base_url: Option<&str>,
) -> Result<String, AnthropicOAuthError> {
    let Some(raw) = base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DSH_ACCOUNT_DEFAULT_MESSAGES_URL.to_owned());
    };
    let parsed = ParsedUrl::parse(raw).map_err(|_| {
        AnthropicOAuthError::UntrustedDshDestination(
            "Untrusted dsh-account destination. DSH credentials may only be transmitted to https://api.deepseek.com".to_owned(),
        )
    })?;
    if !parsed.is_default_https() || parsed.host != DSH_ACCOUNT_HOST {
        return Err(AnthropicOAuthError::UntrustedDshDestination(format!(
            "Untrusted dsh-account destination host: \"{}\". DSH credentials may only be transmitted to https://api.deepseek.com",
            parsed.host
        )));
    }
    let pathname = parsed.path.trim_end_matches('/');
    if matches!(
        pathname,
        "" | "/anthropic" | "/anthropic/v1" | "/anthropic/v1/messages"
    ) {
        return Ok(DSH_ACCOUNT_DEFAULT_MESSAGES_URL.to_owned());
    }
    Err(AnthropicOAuthError::UntrustedDshDestination(format!(
        "Untrusted dsh-account destination path: \"{}\". Expected /anthropic/v1/messages.",
        parsed.path
    )))
}

#[derive(Debug, Clone)]
pub struct DshAccountRequestInput {
    pub base_url: Option<String>,
    pub token: SecretString,
    pub stream: bool,
    pub operator_headers: OrderedHeaders,
}

/// Builds a DSH Account request, failing closed on untrusted host/path or reserved header overrides,
/// stripping all Anthropic/Claude auth headers, and pinning `redirect_manual = true`.
pub fn build_dsh_account_request(
    input: &DshAccountRequestInput,
) -> Result<BuiltVendorRequest, AnthropicOAuthError> {
    let token = input.token.trim_non_empty().ok_or(
        AnthropicOAuthError::MissingToken(
            "DeepSeek Harness account token missing — import your account in Providers > DeepSeek Account (DSH)",
        ),
    )?;
    if token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(AnthropicOAuthError::MissingToken(
            "DeepSeek Harness account token contains invalid whitespace or control bytes",
        ));
    }
    for (key, value) in input.operator_headers.iter() {
        if has_header_crlf_or_nul(key) || has_header_crlf_or_nul(value) {
            return Err(AnthropicOAuthError::InvalidHeaderControlBytes(key.clone()));
        }
        let lower = key.to_ascii_lowercase();
        if DSH_RESERVED_HEADERS.contains(&lower.as_str()) {
            return Err(AnthropicOAuthError::ReservedDshHeader(key.clone()));
        }
    }

    let url = resolve_dsh_account_messages_url(input.base_url.as_deref())?;
    let mut headers = OrderedHeaders::new();
    headers.set("Content-Type", "application/json");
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

    for (key, value) in input.operator_headers.iter() {
        let lower = key.to_ascii_lowercase();
        if !DSH_RESERVED_HEADERS.contains(&lower.as_str()) {
            headers.set(key.clone(), value.clone());
        }
    }

    for &stripped in &DSH_STRIPPED_HEADERS {
        headers.remove_case_insensitive(stripped);
    }

    headers.set("x-dsh-auth-token", token);
    headers.set("anthropic-version", ANTHROPIC_API_VERSION);
    headers.set_if_absent("Content-Type", "application/json");
    headers.set_if_absent(
        "Accept",
        if input.stream {
            "text/event-stream"
        } else {
            "application/json"
        },
    );

    Ok(BuiltVendorRequest {
        url,
        headers,
        redirect_manual: true,
    })
}

pub fn format_dsh_error_body(status: u16, fallback: &str) -> String {
    if status == 401 {
        "DeepSeek Harness account authentication failed (401 / ACCOUNT_TOKEN_INVALID). Please sign in to DeepSeek Harness Desktop and re-import.".to_owned()
    } else {
        fallback.to_owned()
    }
}
