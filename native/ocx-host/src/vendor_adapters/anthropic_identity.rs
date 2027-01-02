//! Anthropic OAuth client fingerprint & observed Claude Code client identity.
//!
//! Authority: `src/adapters/client-fingerprint.ts`, `src/adapters/anthropic/client-identity.ts`,
//! `src/claude/intercept/client-class.ts`.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::secret::SecretString;

use super::origin_guard::{OrderedHeaders, hex_lower, is_printable_ascii, is_uuid_ascii};

pub const CLAUDE_CLI_VERSION: &str = "2.1.321";
pub const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.321 (external, cli)";
pub const CLAUDE_CLI_SDK_PACKAGE_VERSION: &str = "0.128.0";
pub const CLAUDE_CLI_RUNTIME_VERSION: &str = "v26.12.1";

const MAX_IDENTITY_BYTES: usize = 4096;
const MAX_VALUE_BYTES: usize = 512;

const CLIENT_IDENTITY_NAMES: [&str; 12] = [
    "User-Agent",
    "X-App",
    "X-Claude-Code-Session-Id",
    "x-client-request-id",
    "X-Stainless-Lang",
    "X-Stainless-Runtime",
    "X-Stainless-Runtime-Version",
    "X-Stainless-Package-Version",
    "X-Stainless-OS",
    "X-Stainless-Arch",
    "X-Stainless-Retry-Count",
    "X-Stainless-Timeout",
];

const CLIENT_IDENTITY_REQUIRED: [&str; 5] = [
    "User-Agent",
    "X-App",
    "X-Claude-Code-Session-Id",
    "X-Stainless-Lang",
    "X-Stainless-Runtime",
];

const DESKTOP_ENTRYPOINTS: [&str; 3] = ["claude-desktop", "claude-desktop-3p", "local-agent"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StainlessPlatform {
    pub os: String,
    pub arch: String,
}

impl StainlessPlatform {
    pub fn current() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            "x86" => "ia32",
            other => other,
        };
        Self {
            os: os.to_owned(),
            arch: arch.to_owned(),
        }
    }

    pub fn stainless_os_name(&self) -> String {
        match self.os.to_ascii_lowercase().as_str() {
            "darwin" | "macos" => "MacOS".to_owned(),
            "linux" => "Linux".to_owned(),
            "win32" | "windows" => "Windows".to_owned(),
            "freebsd" => "FreeBSD".to_owned(),
            "openbsd" => "OpenBSD".to_owned(),
            "" => "Unknown".to_owned(),
            _ => format!("Other:{}", self.os),
        }
    }

    pub fn stainless_arch_name(&self) -> String {
        match self.arch.as_str() {
            "x64" | "x86_64" => "x64".to_owned(),
            "arm64" | "aarch64" => "arm64".to_owned(),
            "arm" => "arm".to_owned(),
            "ia32" | "x32" | "x86" => "x32".to_owned(),
            "" => "unknown".to_owned(),
            other => format!("other:{other}"),
        }
    }
}

/// Exact `CLAUDE_CODE_HEADERS` key names, casing, values, and insertion order.
pub fn claude_code_headers(platform: &StainlessPlatform) -> Vec<(&'static str, String)> {
    vec![
        ("X-App", "cli".to_owned()),
        (
            "anthropic-dangerous-direct-browser-access",
            "true".to_owned(),
        ),
        ("X-Stainless-Retry-Count", "0".to_owned()),
        ("X-Stainless-Runtime", "node".to_owned()),
        ("X-Stainless-Lang", "js".to_owned()),
        ("X-Stainless-Timeout", "600".to_owned()),
        ("X-Stainless-Arch", platform.stainless_arch_name()),
        ("X-Stainless-OS", platform.stainless_os_name()),
        (
            "X-Stainless-Package-Version",
            CLAUDE_CLI_SDK_PACKAGE_VERSION.to_owned(),
        ),
        (
            "X-Stainless-Runtime-Version",
            CLAUDE_CLI_RUNTIME_VERSION.to_owned(),
        ),
    ]
}

/// Matches `claudeCodeSessionId` bit-for-bit: SHA-256 of `claude-code-session:<seed>[:conv:<conv>]`
/// shaped into a UUIDv4-looking string without exposing token bytes.
pub fn claude_code_session_id(token: Option<&SecretString>, session_key: Option<&str>) -> String {
    let seed = token
        .map(SecretString::expose_secret)
        .filter(|s| !s.is_empty())
        .unwrap_or("opencodex-anon");
    let conv = session_key.map(str::trim).unwrap_or("");
    let input = if conv.is_empty() {
        format!("claude-code-session:{seed}")
    } else {
        format!("claude-code-session:{seed}:conv:{conv}")
    };
    let digest = Sha256::digest(input.as_bytes());
    let h = hex_lower(&digest);
    let nibble16 = u8::from_str_radix(&h[16..17], 16).unwrap_or(0);
    let variant = format!("{:x}", (nibble16 & 0x3) | 0x8);
    format!(
        "{}-{}-4{}-{}{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        variant,
        &h[17..20],
        &h[20..32]
    )
}

/// Extracts the Claude Code entrypoint token from a `claude-cli/<ver> (external, <entry>...)` UA.
pub fn intercept_entrypoint(user_agent: &str) -> Option<&str> {
    let rest = user_agent.strip_prefix("claude-cli/")?;
    let (ver, paren) = rest.split_once(" (external, ")?;
    if ver.is_empty()
        || ver
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'(' || b == b')')
    {
        return None;
    }
    let inside = paren.strip_suffix(')')?;
    let mut parts = inside.split(", ");
    let entry = parts.next()?;
    if entry.is_empty()
        || !entry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    for extra in parts {
        if extra.is_empty() || extra.bytes().any(|b| matches!(b, b',' | b'(' | b')')) {
            return None;
        }
    }
    Some(entry)
}

/// Opaque, validated caller compatibility bundle; never grants credential authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicClientIdentity {
    values: OrderedHeaders,
}

impl AnthropicClientIdentity {
    pub fn headers(&self) -> &OrderedHeaders {
        &self.values
    }
}

fn valid_identity_header(name: &str, value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_VALUE_BYTES || !is_printable_ascii(value) {
        return false;
    }
    match name {
        "User-Agent" => match intercept_entrypoint(value) {
            Some("cli" | "sdk-cli" | "sdk" | "sdk-ts" | "local_projects") => true,
            Some(ep) => DESKTOP_ENTRYPOINTS.contains(&ep),
            None => false,
        },
        "X-App" => matches!(value, "cli" | "cli-bg"),
        "X-Claude-Code-Session-Id" | "x-client-request-id" => is_uuid_ascii(value),
        "X-Stainless-Lang" => value == "js",
        "X-Stainless-Runtime" => value == "node",
        "X-Stainless-Retry-Count" | "X-Stainless-Timeout" => {
            !value.is_empty() && value.len() <= 6 && value.bytes().all(|b| b.is_ascii_digit())
        }
        _ => {
            value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
        }
    }
}

pub fn capture_anthropic_client_identity(
    incoming: &OrderedHeaders,
) -> Option<AnthropicClientIdentity> {
    let connection = incoming.get_case_insensitive("connection").unwrap_or("");
    if connection.len() > MAX_VALUE_BYTES {
        return None;
    }
    let hop_names: HashSet<String> = connection
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut selected = OrderedHeaders::new();
    let mut bytes = 0usize;
    for &name in &CLIENT_IDENTITY_NAMES {
        let Some(value) = incoming.get_case_insensitive(name) else {
            continue;
        };
        if hop_names.contains(&name.to_ascii_lowercase()) || !valid_identity_header(name, value) {
            if CLIENT_IDENTITY_REQUIRED.contains(&name) {
                return None;
            }
            continue;
        }
        bytes = bytes.saturating_add(name.len() + value.len());
        if bytes > MAX_IDENTITY_BYTES {
            return None;
        }
        selected.set(name, value);
    }
    if CLIENT_IDENTITY_REQUIRED
        .iter()
        .any(|req| selected.get_exact(req).is_none())
    {
        return None;
    }
    Some(AnthropicClientIdentity { values: selected })
}

pub fn apply_anthropic_client_identity(
    headers: &mut OrderedHeaders,
    identity: Option<&AnthropicClientIdentity>,
    operator_headers: &OrderedHeaders,
) {
    let Some(identity) = identity else {
        return;
    };
    for (name, value) in identity.values.iter() {
        if operator_headers.has_case_insensitive(name) {
            continue;
        }
        headers.set(name.clone(), value.clone());
    }
}
