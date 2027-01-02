//! Ollama-Cloud / `ollama-native` URL and remote-request security policy
//! matching `src/adapters/ollama-native-url.ts` and `src/adapters/ollama-native.ts`.

use std::collections::BTreeSet;
use std::fmt;

use crate::json_doc::{JsonObject, JsonValue};
use crate::vendor_streams::ollama_cloud::{OLLAMA_TOOL_ID_MAX_LEN, OllamaUsage};

const SENSITIVE_HEADER_KEYS: [&str; 36] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "set-cookie2",
    "api-key",
    "api_key",
    "apikey",
    "x-api-key",
    "x-opencodex-api-key",
    "x-goog-api-key",
    "x-amz-security-token",
    "x-dsh-auth-token",
    "x-openai-agent-assertion",
    "copilot-session-token",
    "copilot_session_token",
    "copilotsessiontoken",
    "session-token",
    "session_token",
    "sessiontoken",
    "access-token",
    "access_token",
    "accesstoken",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "id-token",
    "id_token",
    "idtoken",
    "token",
    "secret",
    "client-secret",
    "client_secret",
    "clientsecret",
    "password",
    "profile-arn",
];

fn is_sensitive_header_key(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    SENSITIVE_HEADER_KEYS.contains(&lower.as_str())
        || matches!(
            lower.as_str(),
            "profile_arn" | "profilearn" | "exa-api-key" | "exa_api_key" | "exaapikey"
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OllamaEndpointKind {
    Local,
    Cloud,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OllamaPolicyError {
    EmptyBaseUrl,
    InvalidBaseUrl,
    UnsupportedScheme,
    ForbiddenUrlComponent(&'static str),
    RejectedCloudAlias,
    CloudRequiresHttps,
    CloudRejectsNonDefaultPort,
    UnsupportedPath(String),
    ForwardedAuthUnsupported,
    PlaintextRemoteCredential,
    MissingRemoteCredential,
    CloudStructuredOutputUnsupported,
    RemoteImageUrlUnsupported,
}

impl fmt::Display for OllamaPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyBaseUrl => write!(f, "ollama-native requires a non-empty baseUrl"),
            Self::InvalidBaseUrl => write!(f, "ollama-native requires an absolute http(s) baseUrl"),
            Self::UnsupportedScheme => write!(f, "ollama-native only supports http(s) base URLs"),
            Self::ForbiddenUrlComponent(part) => {
                write!(f, "ollama-native baseUrl must not contain {part}")
            }
            Self::RejectedCloudAlias => write!(
                f,
                "ollama-native requires canonical Ollama Cloud host ollama.com; www.ollama.com is rejected"
            ),
            Self::CloudRequiresHttps => {
                write!(f, "ollama-native canonical Ollama Cloud requires HTTPS")
            }
            Self::CloudRejectsNonDefaultPort => {
                write!(
                    f,
                    "ollama-native canonical Ollama Cloud rejects non-default ports"
                )
            }
            Self::UnsupportedPath(p) => write!(f, "ollama-native refuses baseUrl path \"{p}\""),
            Self::ForwardedAuthUnsupported => {
                write!(
                    f,
                    "ollama-native does not support forwarded caller credentials"
                )
            }
            Self::PlaintextRemoteCredential => write!(
                f,
                "ollama-native refuses to send credentials over plaintext non-loopback HTTP"
            ),
            Self::MissingRemoteCredential => write!(
                f,
                "ollama-native cloud/custom endpoint requires a non-empty API credential"
            ),
            Self::CloudStructuredOutputUnsupported => {
                write!(
                    f,
                    "ollama-native does not support structured output on Ollama Cloud"
                )
            }
            Self::RemoteImageUrlUnsupported => write!(
                f,
                "ollama-native does not fetch remote image URLs; provide a data URL/base64 image"
            ),
        }
    }
}

impl std::error::Error for OllamaPolicyError {}

struct ParsedUrl<'a> {
    scheme: &'static str,
    host_normalized: String,
    port: Option<&'a str>,
    path_trimmed: &'a str,
}

fn parse_http_url(base_url: &str) -> Result<ParsedUrl<'_>, OllamaPolicyError> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(OllamaPolicyError::EmptyBaseUrl);
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7F || b == b'\\')
    {
        return Err(OllamaPolicyError::InvalidBaseUrl);
    }
    let (scheme, rest) = if let Some(r) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
    {
        ("https", r)
    } else if let Some(r) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
    {
        ("http", r)
    } else if trimmed.contains("://") {
        return Err(OllamaPolicyError::UnsupportedScheme);
    } else {
        return Err(OllamaPolicyError::InvalidBaseUrl);
    };
    if rest.contains('?') {
        return Err(OllamaPolicyError::ForbiddenUrlComponent("a query"));
    }
    if rest.contains('#') {
        return Err(OllamaPolicyError::ForbiddenUrlComponent("a fragment"));
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(OllamaPolicyError::InvalidBaseUrl);
    }
    if authority.contains('@') {
        return Err(OllamaPolicyError::ForbiddenUrlComponent("credentials"));
    }
    let (host_raw, port) = split_host_port(authority)?;
    let host_lower = host_raw.to_ascii_lowercase();
    let host_normalized = host_lower
        .strip_suffix('.')
        .unwrap_or(&host_lower)
        .to_owned();
    if host_normalized.is_empty() {
        return Err(OllamaPolicyError::InvalidBaseUrl);
    }
    Ok(ParsedUrl {
        scheme,
        host_normalized,
        port,
        path_trimmed: path.trim_end_matches('/'),
    })
}

fn validate_port(port: &str) -> Result<&str, OllamaPolicyError> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(OllamaPolicyError::InvalidBaseUrl);
    }
    let parsed: u16 = port
        .parse()
        .map_err(|_| OllamaPolicyError::InvalidBaseUrl)?;
    if parsed == 0 {
        return Err(OllamaPolicyError::InvalidBaseUrl);
    }
    Ok(port)
}

fn split_host_port(authority: &str) -> Result<(&str, Option<&str>), OllamaPolicyError> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or(OllamaPolicyError::InvalidBaseUrl)?;
        let host = &after_open[..close];
        let rem = &after_open[close + 1..];
        let port = if rem.is_empty() {
            None
        } else if let Some(p) = rem.strip_prefix(':') {
            Some(validate_port(p)?)
        } else {
            return Err(OllamaPolicyError::InvalidBaseUrl);
        };
        return Ok((host, port));
    }
    if let Some(colon) = authority.rfind(':') {
        let host = &authority[..colon];
        let port = &authority[colon + 1..];
        if host.is_empty() {
            return Err(OllamaPolicyError::InvalidBaseUrl);
        }
        return Ok((host, Some(validate_port(port)?)));
    }
    Ok((authority, None))
}

fn classify_url(parsed: &ParsedUrl<'_>) -> Result<OllamaEndpointKind, OllamaPolicyError> {
    if parsed.host_normalized == "www.ollama.com" {
        return Err(OllamaPolicyError::RejectedCloudAlias);
    }
    let kind = match parsed.host_normalized.as_str() {
        "localhost" | "127.0.0.1" | "::1" => OllamaEndpointKind::Local,
        "ollama.com" => OllamaEndpointKind::Cloud,
        _ => OllamaEndpointKind::Custom,
    };
    if kind == OllamaEndpointKind::Cloud {
        if parsed.scheme != "https" {
            return Err(OllamaPolicyError::CloudRequiresHttps);
        }
        if let Some(port) = parsed.port
            && port != "443"
        {
            return Err(OllamaPolicyError::CloudRejectsNonDefaultPort);
        }
    }
    Ok(kind)
}

/// Classify a configured base URL into Local, Cloud, or Custom.
pub fn ollama_native_endpoint_kind(
    base_url: &str,
) -> Result<OllamaEndpointKind, OllamaPolicyError> {
    let parsed = parse_http_url(base_url)?;
    classify_url(&parsed)
}

/// Build the canonical `/api/chat` URL for a configured Ollama base URL.
pub fn ollama_native_chat_url(base_url: &str) -> Result<String, OllamaPolicyError> {
    let parsed = parse_http_url(base_url)?;
    let kind = classify_url(&parsed)?;
    let allowed = match kind {
        OllamaEndpointKind::Custom => matches!(parsed.path_trimmed, "" | "/api" | "/api/chat"),
        OllamaEndpointKind::Local | OllamaEndpointKind::Cloud => matches!(
            parsed.path_trimmed,
            "" | "/api" | "/api/chat" | "/v1" | "/v1/chat/completions"
        ),
    };
    if !allowed {
        let shown = if parsed.path_trimmed.is_empty() {
            "/"
        } else {
            parsed.path_trimmed
        };
        return Err(OllamaPolicyError::UnsupportedPath(shown.to_owned()));
    }
    let host_part = if parsed.host_normalized.contains(':') {
        format!("[{}]", parsed.host_normalized)
    } else {
        parsed.host_normalized
    };
    match parsed.port {
        Some(p)
            if !((parsed.scheme == "https" && p == "443")
                || (parsed.scheme == "http" && p == "80")) =>
        {
            Ok(format!("{}://{host_part}:{p}/api/chat", parsed.scheme))
        }
        _ => Ok(format!("{}://{host_part}/api/chat", parsed.scheme)),
    }
}

/// Enforce Ollama-Cloud / remote-request security policy.
pub fn validate_ollama_remote_request(
    base_url: &str,
    auth_mode: Option<&str>,
    has_api_key: bool,
    key_optional: bool,
    headers: &[(&str, &str)],
    has_structured_output: bool,
    image_urls: &[&str],
) -> Result<OllamaEndpointKind, OllamaPolicyError> {
    let parsed = parse_http_url(base_url)?;
    let kind = classify_url(&parsed)?;
    let _ = ollama_native_chat_url(base_url)?;
    if auth_mode == Some("forward") {
        return Err(OllamaPolicyError::ForwardedAuthUnsupported);
    }
    let local = kind == OllamaEndpointKind::Local || auth_mode == Some("local");
    let has_cred_header = headers.iter().any(|&(k, v)| {
        is_sensitive_header_key(k) || v.trim().starts_with('$') || v.trim().starts_with("env:")
    });
    if kind == OllamaEndpointKind::Custom
        && parsed.scheme == "http"
        && (has_api_key || has_cred_header)
    {
        return Err(OllamaPolicyError::PlaintextRemoteCredential);
    }
    let requires_cred = !local && matches!(auth_mode, None | Some("key") | Some("oauth"));
    if requires_cred && !has_api_key && !key_optional {
        return Err(OllamaPolicyError::MissingRemoteCredential);
    }
    if kind == OllamaEndpointKind::Cloud && has_structured_output {
        return Err(OllamaPolicyError::CloudStructuredOutputUnsupported);
    }
    for &img in image_urls {
        if !is_allowed_inline_image(img) {
            return Err(OllamaPolicyError::RemoteImageUrlUnsupported);
        }
    }
    Ok(kind)
}

fn is_allowed_inline_image(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:") {
        return lower.starts_with("data:image/") && trimmed.contains(";base64,");
    }
    if has_uri_scheme(trimmed) {
        return false;
    }
    true
}

fn has_uri_scheme(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let scheme = &value.as_bytes()[..colon];
    scheme[0].is_ascii_alphabetic()
        && scheme
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

pub(crate) fn valid_native_tool_call_id(value: &JsonValue) -> Option<String> {
    let s = value.as_str()?;
    if s.is_empty()
        || s.len() > OLLAMA_TOOL_ID_MAX_LEN
        || s != s.trim()
        || s.bytes().any(|b| b <= 0x1F || b == 0x7F)
    {
        return None;
    }
    Some(s.to_owned())
}

pub(crate) fn allocate_tool_call_id(
    native_id: Option<&str>,
    native_index: Option<u64>,
    order: usize,
    issued: &mut BTreeSet<String>,
) -> String {
    if let Some(id) = native_id
        && !issued.contains(id)
    {
        issued.insert(id.to_owned());
        return id.to_owned();
    }
    let idx_label = native_index
        .map(|n| n.to_string())
        .unwrap_or_else(|| "na".to_owned());
    let mut seq = order;
    loop {
        let candidate = format!("ollama_call_{seq}_{idx_label}");
        if issued.insert(candidate.clone()) {
            return candidate;
        }
        seq += 1;
    }
}

pub(crate) fn as_non_negative_u64(value: &JsonValue) -> Option<u64> {
    let n = value.as_f64()?;
    (n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0)
        .then_some(n as u64)
}

pub(crate) fn parse_usage(obj: &JsonObject) -> Option<OllamaUsage> {
    let input = obj.get("prompt_eval_count").and_then(as_non_negative_u64);
    let output = obj.get("eval_count").and_then(as_non_negative_u64);
    if input.is_none() && output.is_none() {
        return None;
    }
    let cached = input.and_then(|inp| {
        obj.get("prompt_eval_cached_count")
            .and_then(as_non_negative_u64)
            .filter(|&c| c <= inp)
    });
    Some(OllamaUsage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        cached_input_tokens: cached,
    })
}

pub(crate) fn parse_stop_reason(value: &JsonValue) -> Option<String> {
    let s = value.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    Some(if s == "length" {
        "max_tokens".to_owned()
    } else {
        s.to_owned()
    })
}

pub(crate) fn extract_error_detail(value: &JsonValue) -> Option<String> {
    if let Some(s) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    let obj = value.as_object()?;
    for key in ["message", "detail", "error"] {
        if let Some(s) = obj
            .get(key)
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}
