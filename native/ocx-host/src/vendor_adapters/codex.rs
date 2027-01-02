//! P15-38: OpenAI / Codex Pool Request Policy & Compaction v1/v2 Framing.
//!
//! Authority: `src/codex/forward-transport-headers.ts`, `src/adapters/openai-responses/transport.ts`,
//! `src/providers/openai-forward-destination.ts`, `src/providers/openai-tiers-destination.ts`,
//! `src/lib/canonical-codex-url.ts`, `src/server/responses/codex-ws-request.ts`,
//! `src/responses/compaction.ts`, `src/adapters/openai-responses/passthrough.ts`.

use std::fmt;

use serde_json::Value;

use crate::secret::{SecretString, constant_time_eq_bytes, redact_url_userinfo};

use super::codex_compaction::{
    apply_codex_ws_lite_metadata, codex_responses_lite_selected, escape_non_ascii_json,
};

pub use super::codex_compaction::{
    COMPACT_PROMPT, COMPACT_V1_RETAINED_CHAR_BUDGET, CompactionFramingMode, CompactionVersion,
    OCX_COMPACTION_PREFIX, OPAQUE_COMPACTION_NOTE, SUMMARY_PREFIX, apply_codex_routing_hint,
    build_compact_v1_output, build_routed_compaction_v2_body, decode_compaction_summary,
    encode_compaction_summary, is_compaction_item_type,
};
use super::origin_guard::{
    OrderedHeaders, ParsedUrl, first_header_with_control_bytes, has_header_crlf_or_nul,
    is_printable_ascii,
};

pub const CODEX_FORWARD_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const CODEX_RESPONSES_HTTP_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const CODEX_RESPONSES_COMPACT_URL: &str =
    "https://chatgpt.com/backend-api/codex/responses/compact";
pub const CODEX_RESPONSES_WS_URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
pub const OPENAI_API_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENAI_API_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
pub const OPENAI_API_COMPACT_URL: &str = "https://api.openai.com/v1/responses/compact";

pub const CODEX_RESPONSES_LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
pub const CODEX_RESPONSES_LITE_METADATA_KEY: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";
pub const CODEX_ROUTING_HINT_HEADER: &str = "x-codex-routing-hint";
pub const CODEX_INSTALLATION_ID_HEADER: &str = "x-codex-installation-id";
pub const CODEX_TURN_METADATA_HEADER: &str = "x-codex-turn-metadata";
pub const CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
pub const CODEX_ATTESTATION_HEADER: &str = "x-oai-attestation";
pub const CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER: &str = "x-openai-account-routing-override";
pub const AGENT_ASSERTION_HEADER: &str = "x-openai-agent-assertion";
pub const CODEX_WS_BETA: &str = "responses_websockets=2026-02-06";

const MAX_TURN_METADATA_BYTES: usize = 32 * 1024;
const MAX_ESCAPED_TURN_METADATA_BYTES: usize = 3 * MAX_TURN_METADATA_BYTES;

pub const FORWARD_HEADERS: [&str; 27] = [
    "authorization",
    "chatgpt-account-id",
    "openai-beta",
    "originator",
    "session_id",
    "session-id",
    "thread-id",
    "x-client-request-id",
    "x-codex-beta-features",
    "x-codex-installation-id",
    "x-codex-parent-thread-id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-window-id",
    "x-oai-attestation",
    "x-openai-subagent",
    "x-responsesapi-include-timing-metrics",
    "version",
    CODEX_RESPONSES_LITE_HEADER,
    "x-codex-exclude",
    "x-codex-exclude-stream-fields",
    "x-codex-root-turn-id",
    "x-codex-cyber-access-program",
    "x-openai-memgen-request",
    "x-codex-image-turn-id",
    "traceparent",
    "tracestate",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexPolicyError {
    HostNotAllowed(String),
    PoolAccountRequired,
    TokenMixingForbidden(&'static str),
    InstallationIdUnavailable,
    MissingToken,
    InvalidHeaderControlBytes(String),
    InvalidWsClientMetadata,
}

impl fmt::Display for CodexPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostNotAllowed(host) => write!(
                f,
                "Codex request destination host '{host}' is outside the strict allowlist (0 bytes dispatched)"
            ),
            Self::PoolAccountRequired => {
                f.write_str("Codex pool account auth is required but unavailable")
            }
            Self::TokenMixingForbidden(msg) => f.write_str(msg),
            Self::InstallationIdUnavailable => {
                f.write_str("Codex installation identity unavailable")
            }
            Self::MissingToken => f.write_str("Codex request requires a non-empty token"),
            Self::InvalidHeaderControlBytes(name) => {
                write!(
                    f,
                    "Header '{name}' contains forbidden CR/LF/NUL control bytes"
                )
            }
            Self::InvalidWsClientMetadata => {
                f.write_str("Codex WebSocket client_metadata must be an object of strings")
            }
        }
    }
}

impl std::error::Error for CodexPolicyError {}

pub fn normalized_codex_base_url(raw: &str) -> Option<String> {
    ParsedUrl::parse(raw).ok()?.normalized_base_no_query()
}

pub fn is_canonical_codex_forward_url(base_url: &str) -> bool {
    normalized_codex_base_url(base_url).as_deref() == Some(CODEX_FORWARD_BASE_URL)
}

pub fn is_canonical_codex_responses_url(url: &str) -> bool {
    url == CODEX_RESPONSES_HTTP_URL || url == CODEX_RESPONSES_COMPACT_URL
}

pub fn is_official_openai_api_base_url(base_url: &str) -> bool {
    normalized_codex_base_url(base_url).as_deref() == Some(OPENAI_API_BASE_URL)
}

/// Validates that a Codex/OpenAI dispatch URL belongs strictly to the allowed first-party hosts
/// (`chatgpt.com/backend-api/codex` or `api.openai.com/v1`), rejecting lookalikes, userinfo,
/// non-default ports, and cleartext HTTP with 0 bytes dispatched.
pub fn validate_codex_allowed_base_url(
    base_url: &str,
    allow_official_openai_api: bool,
) -> Result<String, CodexPolicyError> {
    let parsed = ParsedUrl::parse(base_url)
        .map_err(|_| CodexPolicyError::HostNotAllowed("malformed-url".to_owned()))?;
    if !parsed.is_default_https() || parsed.has_query || parsed.has_fragment {
        return Err(CodexPolicyError::HostNotAllowed(parsed.host));
    }
    let normalized = parsed
        .normalized_base_no_query()
        .ok_or_else(|| CodexPolicyError::HostNotAllowed(parsed.host.clone()))?;
    if normalized == CODEX_FORWARD_BASE_URL {
        return Ok(normalized);
    }
    if allow_official_openai_api && normalized == OPENAI_API_BASE_URL {
        return Ok(normalized);
    }
    Err(CodexPolicyError::HostNotAllowed(parsed.host))
}

#[derive(Debug, Clone)]
pub enum CodexTokenAuthority {
    CallerForward {
        bearer: SecretString,
        chatgpt_account_id: Option<String>,
        agent_assertion: Option<SecretString>,
        account_routing_override: Option<String>,
    },
    ManagedPool {
        access_token: SecretString,
        chatgpt_account_id: String,
        account_installation_id: String,
        is_main_pool: bool,
    },
    OfficialApiKey {
        api_key: SecretString,
    },
}

#[derive(Debug, Clone)]
pub struct CodexRequestPolicyInput {
    pub base_url: String,
    pub authority: CodexTokenAuthority,
    pub require_pool_account: bool,
    pub incoming_headers: OrderedHeaders,
    pub operator_headers: OrderedHeaders,
    pub model: String,
    pub service_tier: Option<String>,
    pub body: Value,
    pub compaction: Option<CompactionVersion>,
    pub supports_native_compaction_v2: bool,
    pub websocket: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltCodexRequest {
    pub url: String,
    pub headers: OrderedHeaders,
    pub body: Value,
    pub compaction_mode: Option<CompactionFramingMode>,
}

pub fn rewrite_turn_metadata_installation_id(
    raw_metadata: &str,
    account_installation_id: &str,
) -> Result<String, CodexPolicyError> {
    if account_installation_id.trim().is_empty()
        || raw_metadata.len() > MAX_ESCAPED_TURN_METADATA_BYTES
    {
        return Err(CodexPolicyError::InstallationIdUnavailable);
    }
    let pass_through = || -> Result<String, CodexPolicyError> {
        if raw_metadata.len() > MAX_TURN_METADATA_BYTES {
            return Err(CodexPolicyError::InstallationIdUnavailable);
        }
        Ok(raw_metadata.to_owned())
    };
    let Ok(mut parsed) = serde_json::from_str::<Value>(raw_metadata) else {
        return pass_through();
    };
    let Some(obj) = parsed.as_object_mut() else {
        return pass_through();
    };
    let has_install_id = obj
        .get("installation_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_install_id {
        return pass_through();
    }
    obj.insert(
        "installation_id".to_owned(),
        Value::String(account_installation_id.trim().to_owned()),
    );
    let canonical =
        serde_json::to_string(&parsed).map_err(|_| CodexPolicyError::InstallationIdUnavailable)?;
    if canonical.len() > MAX_TURN_METADATA_BYTES {
        return Err(CodexPolicyError::InstallationIdUnavailable);
    }
    let escaped = escape_non_ascii_json(&canonical);
    if escaped.len() > MAX_ESCAPED_TURN_METADATA_BYTES {
        return Err(CodexPolicyError::InstallationIdUnavailable);
    }
    Ok(escaped)
}

pub fn isolate_codex_pool_client_metadata(
    body: &Value,
    account_installation_id: &str,
) -> Result<Value, CodexPolicyError> {
    if account_installation_id.trim().is_empty() {
        return Err(CodexPolicyError::InstallationIdUnavailable);
    }
    let Some(obj) = body.as_object() else {
        return Ok(body.clone());
    };
    let Some(cm) = obj.get("client_metadata").and_then(Value::as_object) else {
        return Ok(body.clone());
    };
    let mut next_meta = cm.clone();
    let mut changed = false;
    if next_meta.contains_key(CODEX_INSTALLATION_ID_HEADER) {
        next_meta.insert(
            CODEX_INSTALLATION_ID_HEADER.to_owned(),
            Value::String(account_installation_id.trim().to_owned()),
        );
        changed = true;
    }
    if let Some(raw_turn_meta) = next_meta
        .get(CODEX_TURN_METADATA_HEADER)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let rewritten =
            rewrite_turn_metadata_installation_id(raw_turn_meta, account_installation_id)?;
        if rewritten != raw_turn_meta {
            next_meta.insert(
                CODEX_TURN_METADATA_HEADER.to_owned(),
                Value::String(rewritten),
            );
            changed = true;
        }
    }
    if !changed {
        return Ok(body.clone());
    }
    let mut out = obj.clone();
    out.insert("client_metadata".to_owned(), Value::Object(next_meta));
    Ok(Value::Object(out))
}

/// Builds a Codex Responses or Compaction v1/v2 request enforcing strict host allowlist,
/// caller-vs-pool token isolation, and v1/v2 compaction policy framing.
pub fn build_codex_request(
    input: &CodexRequestPolicyInput,
) -> Result<BuiltCodexRequest, CodexPolicyError> {
    let allow_official_api = matches!(input.authority, CodexTokenAuthority::OfficialApiKey { .. });
    let base_url = validate_codex_allowed_base_url(&input.base_url, allow_official_api)?;
    if allow_official_api && base_url != OPENAI_API_BASE_URL {
        return Err(CodexPolicyError::HostNotAllowed(redact_url_userinfo(
            &input.base_url,
        )));
    }
    let canonical_codex = base_url == CODEX_FORWARD_BASE_URL;

    if input.require_pool_account
        && !matches!(input.authority, CodexTokenAuthority::ManagedPool { .. })
    {
        return Err(CodexPolicyError::PoolAccountRequired);
    }
    if !canonical_codex
        && matches!(
            input.authority,
            CodexTokenAuthority::CallerForward { .. } | CodexTokenAuthority::ManagedPool { .. }
        )
    {
        return Err(CodexPolicyError::HostNotAllowed(redact_url_userinfo(
            &input.base_url,
        )));
    }

    let mut headers = OrderedHeaders::new();
    headers.set("Content-Type", "application/json");
    for (k, v) in input.operator_headers.iter() {
        if has_header_crlf_or_nul(k) || has_header_crlf_or_nul(v) {
            return Err(CodexPolicyError::InvalidHeaderControlBytes(k.clone()));
        }
        headers.set(k.clone(), v.clone());
    }

    if canonical_codex {
        for &strip in &[
            "chatgpt-account-id",
            CODEX_INSTALLATION_ID_HEADER,
            CODEX_TURN_METADATA_HEADER,
            CODEX_ATTESTATION_HEADER,
            CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER,
            AGENT_ASSERTION_HEADER,
        ] {
            headers.remove_case_insensitive(strip);
        }
        for &name in &FORWARD_HEADERS {
            if let Some(val) = input.incoming_headers.get_case_insensitive(name) {
                headers.set(name, val);
            }
        }
    }

    let mut body = input.body.clone();
    apply_token_authority(
        &input.authority,
        &input.incoming_headers,
        &mut headers,
        &mut body,
    )?;

    if !headers.has_case_insensitive("user-agent")
        && let Some(ua) = input.incoming_headers.get_case_insensitive("user-agent")
    {
        headers.set("User-Agent", ua);
    }
    if canonical_codex {
        apply_codex_routing_hint(&mut headers, &input.model, input.service_tier.as_deref());
    }
    if let Some(bad) = first_header_with_control_bytes(&headers) {
        return Err(CodexPolicyError::InvalidHeaderControlBytes(bad.to_owned()));
    }

    let (url, compaction_mode) = match input.compaction {
        Some(CompactionVersion::V1) => (
            format!("{base_url}/responses/compact"),
            Some(CompactionFramingMode::NativeV1Endpoint),
        ),
        Some(CompactionVersion::V2) => {
            let native_v2 = canonical_codex || input.supports_native_compaction_v2;
            let mode = if native_v2 {
                CompactionFramingMode::NativeV2Trigger
            } else {
                let responses_lite = codex_responses_lite_selected(&headers, &body);
                body = build_routed_compaction_v2_body(&body, responses_lite, COMPACT_PROMPT);
                CompactionFramingMode::RoutedV2Fallback
            };
            (format!("{base_url}/responses"), Some(mode))
        }
        None => (format!("{base_url}/responses"), None),
    };

    if input.websocket && input.compaction != Some(CompactionVersion::V1) {
        if canonical_codex {
            apply_codex_ws_lite_metadata(&mut body, &headers)?;
        }
        let ws_url = url.replacen("https://", "wss://", 1);
        for &drop in &[
            "content-type",
            "content-length",
            "accept",
            "accept-encoding",
        ] {
            headers.remove_case_insensitive(drop);
        }
        let next_beta = match headers.get_case_insensitive("openai-beta") {
            Some(existing) if existing.contains("responses_websockets") => existing.to_owned(),
            Some(existing) => format!("{existing}, {CODEX_WS_BETA}"),
            None => CODEX_WS_BETA.to_owned(),
        };
        headers.set("openai-beta", next_beta);
        if let Some(obj) = body.as_object_mut() {
            obj.remove("stream");
            obj.insert(
                "type".to_owned(),
                Value::String("response.create".to_owned()),
            );
        }
        return Ok(BuiltCodexRequest {
            url: ws_url,
            headers,
            body,
            compaction_mode,
        });
    }

    Ok(BuiltCodexRequest {
        url,
        headers,
        body,
        compaction_mode,
    })
}

fn apply_token_authority(
    authority: &CodexTokenAuthority,
    incoming_headers: &OrderedHeaders,
    headers: &mut OrderedHeaders,
    body: &mut Value,
) -> Result<(), CodexPolicyError> {
    match authority {
        CodexTokenAuthority::ManagedPool {
            access_token,
            chatgpt_account_id,
            account_installation_id,
            is_main_pool,
        } => {
            let token = access_token
                .trim_non_empty()
                .ok_or(CodexPolicyError::MissingToken)?;
            if token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                return Err(CodexPolicyError::MissingToken);
            }
            if chatgpt_account_id.trim().is_empty() {
                return Err(CodexPolicyError::InstallationIdUnavailable);
            }
            if let Some(caller_auth) = incoming_headers.get_case_insensitive("authorization")
                && let Some(caller_tok) = extract_bearer_token(caller_auth)
                && constant_time_eq_bytes(caller_tok.as_bytes(), token.as_bytes())
                && !*is_main_pool
            {
                return Err(CodexPolicyError::TokenMixingForbidden(
                    "caller bearer must never be reused as a managed pool credential",
                ));
            }
            headers.set("authorization", format!("Bearer {token}"));
            headers.set("chatgpt-account-id", chatgpt_account_id.trim());
            headers.remove_case_insensitive(CODEX_ATTESTATION_HEADER);
            headers.remove_case_insensitive(CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER);
            headers.remove_case_insensitive(AGENT_ASSERTION_HEADER);
            if !*is_main_pool {
                if headers.has_case_insensitive(CODEX_INSTALLATION_ID_HEADER) {
                    if account_installation_id.trim().is_empty() {
                        return Err(CodexPolicyError::InstallationIdUnavailable);
                    }
                    headers.set(CODEX_INSTALLATION_ID_HEADER, account_installation_id.trim());
                }
                if let Some(raw_meta) = headers
                    .get_case_insensitive(CODEX_TURN_METADATA_HEADER)
                    .map(ToOwned::to_owned)
                    && !raw_meta.trim().is_empty()
                {
                    let rewritten =
                        rewrite_turn_metadata_installation_id(&raw_meta, account_installation_id)?;
                    headers.set(CODEX_TURN_METADATA_HEADER, rewritten);
                }
                *body = isolate_codex_pool_client_metadata(body, account_installation_id)?;
            }
        }
        CodexTokenAuthority::CallerForward {
            bearer,
            chatgpt_account_id,
            agent_assertion,
            account_routing_override,
        } => {
            let token = bearer
                .trim_non_empty()
                .ok_or(CodexPolicyError::MissingToken)?;
            if token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                return Err(CodexPolicyError::MissingToken);
            }
            headers.set("authorization", format!("Bearer {token}"));
            if let Some(acct) = chatgpt_account_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                headers.set("chatgpt-account-id", acct.trim());
            } else if incoming_headers
                .get_case_insensitive("chatgpt-account-id")
                .is_none()
            {
                headers.remove_case_insensitive("chatgpt-account-id");
            }
            if let Some(assertion) = agent_assertion
                .as_ref()
                .and_then(SecretString::trim_non_empty)
            {
                if assertion.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                    return Err(CodexPolicyError::InvalidHeaderControlBytes(
                        AGENT_ASSERTION_HEADER.to_owned(),
                    ));
                }
                headers.set(AGENT_ASSERTION_HEADER, assertion);
            }
            if let Some(override_val) = account_routing_override.as_deref() {
                if has_header_crlf_or_nul(override_val) {
                    return Err(CodexPolicyError::InvalidHeaderControlBytes(
                        CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER.to_owned(),
                    ));
                }
                if is_printable_ascii(override_val) {
                    headers.set(CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER, override_val);
                }
            }
        }
        CodexTokenAuthority::OfficialApiKey { api_key } => {
            let key = api_key
                .trim_non_empty()
                .ok_or(CodexPolicyError::MissingToken)?;
            if key.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                return Err(CodexPolicyError::MissingToken);
            }
            headers.set("Authorization", format!("Bearer {key}"));
            headers.remove_case_insensitive("chatgpt-account-id");
            headers.remove_case_insensitive(CODEX_ATTESTATION_HEADER);
            headers.remove_case_insensitive(AGENT_ASSERTION_HEADER);
            headers.remove_case_insensitive(CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER);
        }
    }
    Ok(())
}

fn extract_bearer_token(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    let split = trimmed.find(|c: char| c.is_ascii_whitespace())?;
    if !trimmed[..split].eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = trimmed[split..].trim();
    (!token.is_empty()).then_some(token)
}
