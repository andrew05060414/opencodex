//! P15-23: Mistral Vibe (`mistral-vibe-acp`) adapter env lockdown and zero paid-API fallback guard.

use std::collections::BTreeMap;
use std::path::Path;

use super::env_scrub::{EgressMode, EnvScrubConfig, build_scrubbed_env, has_sensitive_key_shape};

pub const VIBE_ACP_PROVIDER_ID: &str = "mistral-vibe-acp";
pub const VIBE_ACP_INTERACTIVE_ONLY: &str = "vibe_acp_interactive_only";
pub const VIBE_ACP_LOCAL_ONLY: &str = "vibe_acp_local_only";
pub const VIBE_ACP_PAID_API_FALLBACK_FORBIDDEN: &str = "vibe_acp_paid_api_fallback_forbidden";
pub const VIBE_ACP_AUTH_REQUIRED: &str = "vibe_acp_auth_required";
pub const VIBE_ACP_ALLOWANCE_EXHAUSTED: &str = "vibe_acp_allowance_exhausted";
pub const VIBE_ACP_UNAVAILABLE: &str = "vibe_acp_unavailable";

const VIBE_INHERITED_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "USERNAME",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMSPEC",
    "PATHEXT",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "VIBE_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

const VIBE_DENIED_LOCKDOWN_KEYS: &[&str] = &[
    "MISTRAL_API_KEY",
    "VIBE_AUTO_APPROVE",
    "VIBE_ENABLE_AUTO_APPROVE",
    "VIBE_DEFAULT_APPROVAL_POLICY",
    "VIBE_DISABLED_TOOLS",
    "VIBE_ENABLED_TOOLS",
    "VIBE_MCP_SERVERS",
    "VIBE_ENABLE_MCP",
    "VIBE_ENABLE_CONNECTORS",
    "VIBE_INCLUDE_PROJECT_CONTEXT",
    "VIBE_TOKEN_STORE",
    "VIBE_TEST_DISABLE_KEYRING",
    "VIBE_AUTH_MECHANISM",
];

pub const VIBE_ACP_LOCKDOWN_ENV: &[(&str, &str)] = &[
    ("VIBE_ENABLE_AUTO_APPROVE", "false"),
    ("VIBE_DEFAULT_APPROVAL_POLICY", "ask"),
    ("VIBE_DISABLED_TOOLS", "[\"*\"]"),
    ("VIBE_MCP_SERVERS", "[]"),
    ("VIBE_ENABLE_MCP", "false"),
    ("VIBE_ENABLE_CONNECTORS", "false"),
    ("VIBE_INCLUDE_PROJECT_CONTEXT", "false"),
];

pub fn is_denied_vibe_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("MISTRAL_")
        || upper.starts_with("OPENCODEX_")
        || upper.starts_with("OCX_")
        || VIBE_DENIED_LOCKDOWN_KEYS.contains(&upper.as_str())
        || has_sensitive_key_shape(&upper)
}

#[derive(Debug, Clone, Default)]
pub struct VibeEnvOptions {
    pub profile_dir: Option<String>,
    pub egress: Option<EgressMode>,
    pub provider_no_proxy: Vec<String>,
}

/// Builds a strictly scrubbed environment for `vibe-acp`.
/// Guarantees that `MISTRAL_API_KEY` and all `MISTRAL_*` keys are NEVER passed to the child.
pub fn build_vibe_acp_env(
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    options: &VibeEnvOptions,
) -> BTreeMap<String, String> {
    let mut cfg = EnvScrubConfig {
        workspace_tmp: Some(workspace_tmp.to_owned()),
        inherited_keys: VIBE_INHERITED_KEYS
            .iter()
            .map(|k| (*k).to_owned())
            .collect(),
        egress: options.egress.clone(),
        provider_no_proxy: options.provider_no_proxy.clone(),
        ..EnvScrubConfig::default()
    };
    cfg = cfg
        .deny_prefix("MISTRAL_")
        .deny_keys(VIBE_DENIED_LOCKDOWN_KEYS);
    for (k, v) in VIBE_ACP_LOCKDOWN_ENV {
        cfg = cfg.pin(*k, *v);
    }
    if let Some(dir) = &options.profile_dir {
        let root = Path::new(dir);
        cfg = cfg
            .pin("VIBE_HOME", dir.clone())
            .pin("VIBE_TOKEN_STORE", "file")
            .pin("VIBE_TEST_DISABLE_KEYRING", "1")
            .pin(
                "XDG_CONFIG_HOME",
                root.join(".config").to_string_lossy().into_owned(),
            )
            .pin(
                "XDG_DATA_HOME",
                root.join(".local")
                    .join("share")
                    .to_string_lossy()
                    .into_owned(),
            )
            .pin(
                "XDG_STATE_HOME",
                root.join(".local")
                    .join("state")
                    .to_string_lossy()
                    .into_owned(),
            )
            .pin(
                "XDG_CACHE_HOME",
                root.join(".cache").to_string_lossy().into_owned(),
            );
    }
    let mut env = build_scrubbed_env(host_env, &cfg);
    // Belt-and-suspenders invariant: remove any MISTRAL_* key even if added indirectly.
    env.retain(|k, _| !k.to_ascii_uppercase().starts_with("MISTRAL_"));
    env
}

/// Verifies that a child environment obeys the Mistral Vibe secret boundary.
pub fn verify_vibe_child_env_clean(env: &BTreeMap<String, String>) -> Result<(), String> {
    for key in env.keys() {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("MISTRAL_") {
            return Err(format!(
                "mistral-vibe-acp child environment must never contain {key}"
            ));
        }
        if has_sensitive_key_shape(&upper) {
            return Err(format!(
                "mistral-vibe-acp child environment leaked sensitive key {key}"
            ));
        }
    }
    for (k, expected) in VIBE_ACP_LOCKDOWN_ENV {
        if env.get(*k).map(String::as_str) != Some(*expected) {
            return Err(format!(
                "mistral-vibe-acp child environment missing pinned lockdown {k}={expected}"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VibeFailureVerdict {
    pub status: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
    pub allow_paid_mistral_api_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VibeFailureKind {
    BinaryMissing,
    AuthRequired,
    AllowanceExhausted,
    ProcessCrashed,
    ProtocolError,
    PaidApiFallbackRequested,
}

/// Classifies a `mistral-vibe-acp` failure.
/// INVARIANT: `allow_paid_mistral_api_fallback` is ALWAYS `false`; failing Vibe ACP turns
/// NEVER fall back silently to the paid Mistral HTTP API.
pub fn classify_vibe_failure(kind: VibeFailureKind, detail: Option<&str>) -> VibeFailureVerdict {
    let suffix = detail
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(": {s}"))
        .unwrap_or_default();
    match kind {
        VibeFailureKind::AuthRequired => VibeFailureVerdict {
            status: 401,
            error_type: "authentication_error",
            code: VIBE_ACP_AUTH_REQUIRED,
            message: format!(
                "Mistral Vibe (ACP) requires local CLI login; paid Mistral API fallback is disabled{suffix}"
            ),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        },
        VibeFailureKind::AllowanceExhausted => VibeFailureVerdict {
            status: 429,
            error_type: "rate_limit_error",
            code: VIBE_ACP_ALLOWANCE_EXHAUSTED,
            message: format!(
                "Mistral Vibe (ACP) allowance exhausted; paid Mistral API fallback is disabled{suffix}"
            ),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        },
        VibeFailureKind::PaidApiFallbackRequested => VibeFailureVerdict {
            status: 403,
            error_type: "permission_error",
            code: VIBE_ACP_PAID_API_FALLBACK_FORBIDDEN,
            message: format!(
                "mistral-vibe-acp is strictly isolated from the paid Mistral API and cannot fall back silently{suffix}"
            ),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        },
        VibeFailureKind::BinaryMissing | VibeFailureKind::ProcessCrashed => VibeFailureVerdict {
            status: 503,
            error_type: "api_error",
            code: VIBE_ACP_UNAVAILABLE,
            message: format!(
                "Mistral Vibe (ACP) CLI is unavailable; paid Mistral API fallback is disabled{suffix}"
            ),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        },
        VibeFailureKind::ProtocolError => VibeFailureVerdict {
            status: 502,
            error_type: "upstream_error",
            code: VIBE_ACP_UNAVAILABLE,
            message: format!(
                "Mistral Vibe (ACP) protocol failure; paid Mistral API fallback is disabled{suffix}"
            ),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        },
    }
}

#[derive(Debug, Clone, Default)]
pub struct VibePolicySignals {
    pub restrict_to_local_interactive: bool,
    pub is_local_connection: bool,
    pub is_policy_route: bool,
    pub is_delegated_turn: bool,
    pub request_paid_mistral_fallback: bool,
}

pub fn evaluate_vibe_policy(signals: &VibePolicySignals) -> Option<VibeFailureVerdict> {
    if signals.request_paid_mistral_fallback {
        return Some(classify_vibe_failure(
            VibeFailureKind::PaidApiFallbackRequested,
            None,
        ));
    }
    if !signals.restrict_to_local_interactive {
        return None;
    }
    if !signals.is_local_connection {
        return Some(VibeFailureVerdict {
            status: 403,
            error_type: "permission_error",
            code: VIBE_ACP_LOCAL_ONLY,
            message: "Mistral Vibe (ACP) is restricted to local host connections.".to_owned(),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        });
    }
    if signals.is_policy_route || signals.is_delegated_turn {
        return Some(VibeFailureVerdict {
            status: 403,
            error_type: "permission_error",
            code: VIBE_ACP_INTERACTIVE_ONLY,
            message: "Mistral Vibe (ACP) is restricted to interactive user-directed turns."
                .to_owned(),
            retryable: false,
            allow_paid_mistral_api_fallback: false,
        });
    }
    None
}
