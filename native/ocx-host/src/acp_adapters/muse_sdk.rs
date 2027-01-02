//! P15-25c: Meta Muse (`muse` MSP/SDK) adapter env isolation, per-profile boundary,
//! zero SIWC/unknown-auth auto-failover, zero `openai` OAuth pool fallback, and 403 plan refusal.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::env_scrub::{
    EgressMode, EnvScrubConfig, build_scrubbed_env, has_sensitive_key_shape,
    resolve_isolated_profile_dir,
};

pub const MUSE_PROVIDER_ID: &str = "meta-muse";
pub const MUSE_MAX_REFUSAL_CHARS: usize = 8 * 1024;
pub const MUSE_MSP_MAX_CLOCK_SKEW_MS: u64 = 5 * 60 * 1000;
pub const MUSE_METHOD_NOT_FOUND_CODE: i64 = -32601;

pub const META_MUSE_PLAN_REFUSAL_MESSAGE: &str = "Meta rejected this request because the configured key is billed to a Muse Code subscription, and Meta restricts Muse Code subscription keys to the Muse Code client. This is a plan restriction on a valid credential, not an expired one, so a new login cannot lift it. Use a pay-as-you-go Meta API key with the meta-model provider instead (export it as META_MODEL_API_KEY); OpenCodex cannot serve this request with a Muse Code subscription key.";

const MUSE_PLAN_REFUSAL_CORE: &str = "this api key is billed to a muse code subscription. muse code subscriptions cover requests from the muse code client only. use it in muse code, or use a pay-as-you-go api key for other clients";

const PERMISSION_TYPES: &[&str] = &[
    "permission_error",
    "permission_denied",
    "invalid_request_error",
];

const PERMISSION_CODES: &[&str] = &[
    "permission_denied",
    "permission_error",
    "subscription_required",
    "forbidden",
    "client_attestation_denied",
];

const MUSE_INHERITED_KEYS: &[&str] = &[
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
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

/// Read-only `muse serve` probe arguments (no shell, no file writes, no session log).
pub fn muse_serve_probe_args() -> Vec<String> {
    vec![
        "serve".to_owned(),
        "--disable-shell".to_owned(),
        "--disable-write".to_owned(),
        "--no-session-log".to_owned(),
    ]
}

pub fn is_denied_muse_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper == "META_API_KEY"
        || upper == "MUSE_API_KEY"
        || upper.starts_with("META_")
        || upper.starts_with("OPENAI_")
        || upper.starts_with("ANTHROPIC_")
        || upper.starts_with("GEMINI_")
        || upper.starts_with("XAI_")
        || upper.starts_with("MISTRAL_")
        || upper.starts_with("OPENCODEX_")
        || upper.starts_with("OCX_")
        || has_sensitive_key_shape(&upper)
}

pub fn valid_muse_profile_name(name: &str) -> bool {
    if name == "default" || name.is_empty() || name.len() > 32 {
        return false;
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

pub fn build_muse_msp_env(
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    profile_dir: Option<&Path>,
    egress: Option<EgressMode>,
) -> BTreeMap<String, String> {
    let mut cfg = EnvScrubConfig {
        workspace_tmp: Some(workspace_tmp.to_owned()),
        inherited_keys: MUSE_INHERITED_KEYS
            .iter()
            .map(|k| (*k).to_owned())
            .collect(),
        egress,
        ..EnvScrubConfig::default()
    };
    cfg = cfg
        .deny_prefix("META_")
        .deny_key("MUSE_API_KEY")
        .pin("MUSE_NO_AUTO_UPDATE", "1");
    if let Some(dir) = profile_dir {
        let dir_str = dir.to_string_lossy().into_owned();
        cfg = cfg
            .pin("MUSE_HOME", dir_str)
            .pin(
                "XDG_CONFIG_HOME",
                dir.join(".config").to_string_lossy().into_owned(),
            )
            .pin(
                "XDG_DATA_HOME",
                dir.join(".local")
                    .join("share")
                    .to_string_lossy()
                    .into_owned(),
            );
    }
    build_scrubbed_env(host_env, &cfg)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuseProfileLaunchSpec {
    pub profile_name: String,
    pub profile_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

pub fn prepare_muse_profile_launch(
    profiles_root: &Path,
    default_muse_home: &Path,
    profile_name: &str,
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    egress: Option<EgressMode>,
) -> Result<MuseProfileLaunchSpec, String> {
    if profile_name == "default" {
        return Ok(MuseProfileLaunchSpec {
            profile_name: "default".to_owned(),
            profile_dir: None,
            env: build_muse_msp_env(host_env, workspace_tmp, None, egress),
        });
    }
    if !valid_muse_profile_name(profile_name) {
        return Err(format!("invalid Muse profile name: {profile_name}"));
    }
    let canon_dir = resolve_isolated_profile_dir(profiles_root, profile_name, &[default_muse_home])
        .map_err(|e| format!("Muse profile isolation failed: {e}"))?;
    let env = build_muse_msp_env(host_env, workspace_tmp, Some(&canon_dir), egress);
    Ok(MuseProfileLaunchSpec {
        profile_name: profile_name.to_owned(),
        profile_dir: Some(canon_dir),
        env,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuseAuthKind {
    Siwc,
    DeviceOAuth,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct MuseFailoverPolicyInput {
    pub auth_kind: MuseAuthKind,
    pub auto_switch_requested: bool,
    pub candidate_profiles: Vec<String>,
    pub allow_openai_pool_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusePolicyRefusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

/// Strictly blocks SIWC/unknown-auth automatic switches and any silent fallback to `openai` OAuth pool.
pub fn evaluate_muse_failover_policy(
    input: &MuseFailoverPolicyInput,
) -> Result<(), MusePolicyRefusal> {
    if input.allow_openai_pool_fallback {
        return Err(MusePolicyRefusal {
            status: 403,
            code: "muse_openai_pool_fallback_blocked",
            message:
                "Meta Muse is isolated and cannot fall back silently to the OpenAI OAuth pool."
                    .to_owned(),
            retryable: false,
        });
    }
    if matches!(input.auth_kind, MuseAuthKind::Siwc | MuseAuthKind::Unknown)
        && (input.auto_switch_requested || input.candidate_profiles.len() > 1)
    {
        return Err(MusePolicyRefusal {
            status: 403,
            code: "muse_auto_failover_blocked",
            message: "Automatic account failover is disabled for Meta Muse SIWC and unknown-auth profiles."
                .to_owned(),
            retryable: false,
        });
    }
    Ok(())
}

fn matches_plan_refusal_sentence(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.len() > MUSE_MAX_REFUSAL_CHARS {
        return false;
    }
    let normalized = trimmed.trim_end_matches('.').to_ascii_lowercase();
    normalized == MUSE_PLAN_REFUSAL_CORE
}

pub fn is_meta_muse_plan_refusal(status: u16, payload: &Value) -> bool {
    if status != 403 {
        return false;
    }
    let Some(error) = payload.get("error").and_then(Value::as_object) else {
        return false;
    };
    let Some(message) = error.get("message").and_then(Value::as_str) else {
        return false;
    };
    if message.len() > MUSE_MAX_REFUSAL_CHARS {
        return false;
    }
    if let Some(ty) = error.get("type") {
        let Some(ty_str) = ty.as_str() else {
            return false;
        };
        if !PERMISSION_TYPES.contains(&ty_str) {
            return false;
        }
    }
    if let Some(code) = error.get("code") {
        let Some(code_str) = code.as_str() else {
            return false;
        };
        if !PERMISSION_CODES.contains(&code_str) {
            return false;
        }
    }
    matches_plan_refusal_sentence(message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusePlanRefusalStamp {
    pub failure_cause: &'static str,
    pub client_message: &'static str,
    pub resend_verdict: &'static str,
}

pub fn stamp_meta_muse_plan_refusal(status: u16, body_text: &str) -> Option<MusePlanRefusalStamp> {
    if status != 403 || body_text.len() > MUSE_MAX_REFUSAL_CHARS {
        return None;
    }
    let mut text = body_text.trim();
    if text == META_MUSE_PLAN_REFUSAL_MESSAGE {
        return Some(MusePlanRefusalStamp {
            failure_cause: "quota-exhausted",
            client_message: META_MUSE_PLAN_REFUSAL_MESSAGE,
            resend_verdict: "refused-futile",
        });
    }
    let prefix = format!("Provider error {status}: ");
    if let Some(rest) = text.strip_prefix(&prefix) {
        text = rest.trim();
    }
    let matched = if text == META_MUSE_PLAN_REFUSAL_MESSAGE {
        true
    } else if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        is_meta_muse_plan_refusal(status, &parsed)
            || parsed.pointer("/error/message").and_then(Value::as_str)
                == Some(META_MUSE_PLAN_REFUSAL_MESSAGE)
    } else {
        matches_plan_refusal_sentence(text)
    };
    matched.then_some(MusePlanRefusalStamp {
        failure_cause: "quota-exhausted",
        client_message: META_MUSE_PLAN_REFUSAL_MESSAGE,
        resend_verdict: "refused-futile",
    })
}

pub fn build_muse_initialize_frame(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": "1.4",
            "clientInfo": { "name": "opencodex", "version": "0.1.0" }
        }
    })
}

pub fn build_muse_model_list_frame(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "model/list",
        "params": {}
    })
}

pub fn build_muse_method_not_found_frame(id: &Value, method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": MUSE_METHOD_NOT_FOUND_CODE,
            "message": format!("Unsupported MSP reverse method: {method}")
        }
    })
}
