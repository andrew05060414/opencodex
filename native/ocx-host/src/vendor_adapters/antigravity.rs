//! P15-37: Google Antigravity (Cloud Code Assist) pure protocol.
//!
//! Authority: `src/adapters/google-antigravity-replay.ts`,
//! `src/adapters/google-antigravity-wire.ts`, `src/adapters/client-fingerprint.ts`,
//! `src/lib/provider-tls-profile.ts`.

use sha2::{Digest, Sha256};

pub use super::antigravity_replay::{
    ANTIGRAVITY_CANONICAL_MAX_DEPTH, ANTIGRAVITY_CANONICAL_MAX_KEYS_PER_OBJECT,
    ANTIGRAVITY_REPLAY_MAX_CANONICAL_ARGS_BYTES, JsJsonValue, Wtf16String,
    antigravity_canonical_json_bounded, antigravity_function_call_key,
    antigravity_function_call_key_from_json, antigravity_replay_key, antigravity_replay_key_utf16,
    format_js_number, parse_js_json,
};
use super::origin_guard::{ParsedUrl, SwitchBlocker};

pub const ANTIGRAVITY_IDE_VERSION: &str = "2.5.5";
pub const ANTIGRAVITY_IDE_CLIENT_NAME: &str = "aidev_client";
pub const ANTIGRAVITY_IDE_OS_TYPE: &str = "windows";
pub const ANTIGRAVITY_IDE_ARCH: &str = "amd64";

pub const ANTIGRAVITY_CLI_VERSION: &str = "1.3.4";
pub const ANTIGRAVITY_CLI_OS_TYPE: &str = "darwin";
pub const ANTIGRAVITY_CLI_ARCH: &str = "arm64";

pub const THOUGHT_SIGNATURE_BYPASS: &str = "skip_thought_signature_validator";
pub const THOUGHT_SIGNATURE_CONTEXT_BYPASS: &str = "context_engineering_is_the_way_to_go";
pub const ANTIGRAVITY_MIN_SIGNATURE_LEN: usize = 16;

pub const ANTIGRAVITY_TLS_HOSTS: [&str; 2] = [
    "daily-cloudcode-pa.googleapis.com",
    "cloudcode-pa.googleapis.com",
];

pub fn antigravity_ide_user_agent(
    version: &str,
    auth_method: &str,
    env_override: Option<&str>,
) -> String {
    if let Some(ov) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return ov.to_owned();
    }
    format!(
        "antigravity/ide/{version} (os_type={ANTIGRAVITY_IDE_OS_TYPE}; arch={ANTIGRAVITY_IDE_ARCH}; {ANTIGRAVITY_IDE_CLIENT_NAME}; auth_method={auth_method})"
    )
}

pub fn antigravity_cli_user_agent(version: &str, auth_method: &str) -> String {
    format!(
        "antigravity/cli/{version} (os_type={ANTIGRAVITY_CLI_OS_TYPE}; arch={ANTIGRAVITY_CLI_ARCH}; {ANTIGRAVITY_IDE_CLIENT_NAME}; auth_method={auth_method})"
    )
}

pub fn antigravity_discovery_user_agent() -> String {
    antigravity_cli_user_agent(ANTIGRAVITY_CLI_VERSION, "oauth")
}

/// Matches `^gemini-4-[a-z][a-z0-9]*(?:-(?:low|medium|high|xhigh))?$`.
pub fn is_antigravity_cli_only_wire_model(wire_model_id: &str) -> bool {
    let Some(rest) = wire_model_id.strip_prefix("gemini-4-") else {
        return false;
    };
    let codename = rest
        .strip_suffix("-low")
        .or_else(|| rest.strip_suffix("-medium"))
        .or_else(|| rest.strip_suffix("-high"))
        .or_else(|| rest.strip_suffix("-xhigh"))
        .unwrap_or(rest);
    let bytes = codename.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Model-specific Antigravity IDE/CLI User-Agent table matching TS `antigravityUserAgentForWireModel`.
pub fn antigravity_user_agent_for_wire_model(
    wire_model_id: &str,
    ide_env_override: Option<&str>,
) -> String {
    if is_antigravity_cli_only_wire_model(wire_model_id) {
        antigravity_cli_user_agent(ANTIGRAVITY_CLI_VERSION, "oauth")
    } else {
        antigravity_ide_user_agent(ANTIGRAVITY_IDE_VERSION, "oauth", ide_env_override)
    }
}

/// Deterministic Cloud Code Assist session id matching TS `antigravitySessionId`.
pub fn antigravity_session_id(
    first_user_text: Option<&str>,
    parent_thread_id: Option<&str>,
    own_thread_id: Option<&str>,
    account_scope: Option<&str>,
) -> Option<String> {
    let anchor = match (
        parent_thread_id.map(str::trim).filter(|s| !s.is_empty()),
        own_thread_id.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(parent), Some(own)) => format!("codex-thread:{parent}\0{own}"),
        (Some(parent), None) => format!("codex-thread:{parent}"),
        (None, _) => first_user_text.filter(|s| !s.is_empty())?.to_owned(),
    };
    let scope = account_scope.map(str::trim).unwrap_or("");
    let preimage = if scope.is_empty() {
        anchor
    } else {
        format!("acct:{scope}\0{anchor}")
    };
    let digest = Sha256::digest(preimage.as_bytes());
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&digest[..8]);
    let masked = u64::from_be_bytes(first8) & 0x7fff_ffff_ffff_ffff;
    Some(format!("-{masked}"))
}

pub fn is_likely_real_thought_signature(sig: &str) -> bool {
    if sig.len() < ANTIGRAVITY_MIN_SIGNATURE_LEN
        || sig == THOUGHT_SIGNATURE_BYPASS
        || sig == THOUGHT_SIGNATURE_CONTEXT_BYPASS
    {
        return false;
    }
    let lower = sig.to_ascii_lowercase();
    for prefix in [
        "fc",
        "ctc",
        "tsc",
        "call",
        "msg",
        "rs",
        "resp",
        "reasoning",
        "item",
        "ws",
        "toolu",
        "tool",
        "func",
        "function",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && rest.starts_with(['-', '_'])
        {
            return false;
        }
    }
    sig.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'=' | b'-'))
}

pub fn antigravity_supports_thought_signature_sentinel(model: &str) -> bool {
    let after_transport = model.rsplit_once(':').map_or(model, |(_, tail)| tail);
    let wire_model = after_transport
        .rsplit_once('/')
        .map_or(after_transport, |(_, tail)| tail);
    let lower = wire_model.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("gemini") else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'-' | b'.') || b.is_ascii_digit())
}

pub fn is_canonical_antigravity_url(url: &str) -> bool {
    let Ok(parsed) = ParsedUrl::parse(url) else {
        return false;
    };
    parsed.is_default_https() && ANTIGRAVITY_TLS_HOSTS.contains(&parsed.host.as_str())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTlsProfileConfig {
    pub adapter: String,
    pub auth_mode: Option<String>,
    pub google_mode: Option<String>,
    pub base_url: String,
    pub tls_profile: Option<String>,
}

pub fn provider_tls_profile_config_error(
    provider_name: &str,
    config: &ProviderTlsProfileConfig,
) -> Option<&'static str> {
    let profile = config.tls_profile.as_deref()?;
    if profile != "antigravity-browser" {
        return Some("tlsProfile must be antigravity-browser");
    }
    if provider_name != "google-antigravity"
        || config.adapter != "google"
        || config.auth_mode.as_deref() != Some("oauth")
        || config.google_mode.as_deref() != Some("cloud-code-assist")
        || !is_canonical_antigravity_url(&config.base_url)
    {
        return Some(
            "tlsProfile antigravity-browser requires the canonical Google Antigravity OAuth destination",
        );
    }
    None
}

/// Reports an explicit unsupported switch blocker whenever `tlsProfile` is configured.
/// Rust `ocx-host` does not ship `wreq-js` Chrome TLS impersonation, so engine switching fails
/// closed and never silently downgrades to standard rustls.
pub fn evaluate_tls_profile_switch_blocker(
    provider_name: &str,
    config: &ProviderTlsProfileConfig,
) -> Option<SwitchBlocker> {
    let profile = config.tls_profile.as_deref()?;
    if let Some(err) = provider_tls_profile_config_error(provider_name, config) {
        return Some(SwitchBlocker::new(
            "invalid_tls_profile",
            provider_name,
            "tlsProfile",
            err,
        ));
    }
    Some(SwitchBlocker::new(
        "unsupported_tls_profile",
        provider_name,
        "tlsProfile",
        format!(
            "Provider '{provider_name}' configures tlsProfile '{profile}', which requires browser TLS impersonation not supported by native ocx-host; keep engine='ts' to avoid silent downgrade."
        ),
    ))
}
