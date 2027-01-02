//! P15-25b: `grok-acp` per-profile `GROK_HOME` isolation, 4-way provider separation,
//! strict no-auto-failover for SIWC/unknown auth, and zero `openai` OAuth pool fallback.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::env_scrub::{
    EgressMode, EnvScrubConfig, build_scrubbed_env, path_is_private_non_empty_file,
    path_is_strictly_private_dir, resolve_isolated_profile_dir,
};

pub const GROK_ACP_PROVIDER_ID: &str = "grok-acp";
pub const GROK_MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;

const GROK_DENIED_ENV_KEYS: &[&str] = &[
    "XAI_API_KEY",
    "CURSOR_API_KEY",
    "CURSOR_AUTH_TOKEN",
    "CURSOR_CONFIG_DIR",
    "OPENAI_API_KEY",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokAcpFailureCode {
    RequiredToolContractUnsatisfied,
    NeedsLogin,
    NotEligible,
    QuotaExhausted,
    Unavailable,
    Protocol,
    Cancelled,
    TurnLimit,
    ModelNotOffered,
    ModelUnproven,
    ModelSwitched,
    InvalidProxy,
    ToolCatalog,
    UnsupportedInputModality,
    AutoFailoverBlocked,
    OpenAiPoolFallbackBlocked,
}

impl GrokAcpFailureCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RequiredToolContractUnsatisfied => "required_tool_contract_unsatisfied",
            Self::NeedsLogin => "grok_acp_needs_login",
            Self::NotEligible => "grok_acp_not_eligible",
            Self::QuotaExhausted => "grok_acp_quota_exhausted",
            Self::Unavailable => "grok_acp_unavailable",
            Self::Protocol => "grok_acp_protocol",
            Self::Cancelled => "grok_acp_cancelled",
            Self::TurnLimit => "grok_acp_turn_limit",
            Self::ModelNotOffered => "grok_acp_model_not_offered",
            Self::ModelUnproven => "grok_acp_model_unproven",
            Self::ModelSwitched => "grok_acp_model_switched",
            Self::InvalidProxy => "grok_acp_invalid_proxy",
            Self::ToolCatalog => "grok_acp_tool_catalog",
            Self::UnsupportedInputModality => "unsupported_input_modality",
            Self::AutoFailoverBlocked => "grok_acp_auto_failover_blocked",
            Self::OpenAiPoolFallbackBlocked => "grok_acp_openai_pool_fallback_blocked",
        }
    }

    pub fn http_status(self) -> u16 {
        match self {
            Self::NeedsLogin => 401,
            Self::NotEligible | Self::AutoFailoverBlocked | Self::OpenAiPoolFallbackBlocked => 403,
            Self::QuotaExhausted => 429,
            Self::ModelNotOffered
            | Self::InvalidProxy
            | Self::ToolCatalog
            | Self::UnsupportedInputModality => 400,
            Self::Unavailable => 503,
            _ => 502,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokErrorEnvelope {
    pub status: u16,
    pub code: GrokAcpFailureCode,
    pub message: String,
    pub retryable: bool,
}

pub fn grok_error(code: GrokAcpFailureCode, detail: Option<&str>) -> GrokErrorEnvelope {
    let message = detail
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match code {
            GrokAcpFailureCode::NeedsLogin => {
                "Grok Build (ACP) account is signed out; sign in with grok login.".to_owned()
            }
            GrokAcpFailureCode::NotEligible => {
                "Grok Build (ACP) account is not eligible for this tier.".to_owned()
            }
            GrokAcpFailureCode::QuotaExhausted => {
                "Grok Build (ACP) quota exhausted.".to_owned()
            }
            GrokAcpFailureCode::AutoFailoverBlocked => {
                "Automatic account failover is disabled for Grok Build (ACP) SIWC/unknown-auth profiles.".to_owned()
            }
            GrokAcpFailureCode::OpenAiPoolFallbackBlocked => {
                "Grok Build (ACP) cannot fall back to the OpenAI OAuth pool or other xAI providers.".to_owned()
            }
            GrokAcpFailureCode::Unavailable => "Grok Build (ACP) CLI could not be started.".to_owned(),
            _ => "Grok Build (ACP) ended the turn without a valid ACP answer.".to_owned(),
        });
    GrokErrorEnvelope {
        status: code.http_status(),
        code,
        message,
        retryable: false,
    }
}

pub fn valid_grok_profile_name(name: &str) -> bool {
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

pub fn is_signed_in_grok_profile(profile_dir: &Path) -> bool {
    if !path_is_strictly_private_dir(profile_dir) {
        return false;
    }
    path_is_private_non_empty_file(&profile_dir.join("auth.json"), GROK_MAX_AUTH_FILE_BYTES)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokProfileLaunchSpec {
    pub name: String,
    pub profile_key: String,
    pub profile_dir: Option<PathBuf>,
    pub leader_socket: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

pub fn build_grok_acp_env(
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    profile_dir: Option<&Path>,
    egress: Option<EgressMode>,
) -> BTreeMap<String, String> {
    let mut cfg = EnvScrubConfig::standard(workspace_tmp).deny_keys(GROK_DENIED_ENV_KEYS);
    cfg.egress = egress;
    if let Some(dir) = profile_dir {
        cfg = cfg.pin("GROK_HOME", dir.to_string_lossy().into_owned());
    } else if let Some(inherited) = host_env
        .get("GROK_HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        cfg = cfg.pin("GROK_HOME", inherited);
    }
    build_scrubbed_env(host_env, &cfg)
}

/// Resolves an isolated `GROK_HOME` launch spec ensuring zero cross-profile credential mixing
/// and verifying private `0o700` directory + non-empty `auth.json` when signed-in is required.
pub fn launch_for_grok_profile(
    profiles_root: &Path,
    default_grok_home: &Path,
    name: &str,
    require_signed_in: bool,
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    egress: Option<EgressMode>,
) -> Result<GrokProfileLaunchSpec, GrokErrorEnvelope> {
    if name == "default" {
        return Ok(GrokProfileLaunchSpec {
            name: "default".to_owned(),
            profile_key: "default".to_owned(),
            profile_dir: None,
            leader_socket: None,
            env: build_grok_acp_env(host_env, workspace_tmp, None, egress),
        });
    }
    if !valid_grok_profile_name(name) {
        return Err(grok_error(
            GrokAcpFailureCode::Unavailable,
            Some("Invalid Grok Build (ACP) account label."),
        ));
    }
    let canon_dir = resolve_isolated_profile_dir(profiles_root, name, &[default_grok_home])
        .map_err(|msg| grok_error(GrokAcpFailureCode::Unavailable, Some(&msg)))?;
    if require_signed_in && !is_signed_in_grok_profile(&canon_dir) {
        return Err(grok_error(
            GrokAcpFailureCode::NeedsLogin,
            Some(&format!(
                "Selected Grok Build (ACP) account \"{name}\" is signed out."
            )),
        ));
    }
    let env = build_grok_acp_env(host_env, workspace_tmp, Some(&canon_dir), egress);
    Ok(GrokProfileLaunchSpec {
        name: name.to_owned(),
        profile_key: format!("profile:{name}:{}", canon_dir.display()),
        leader_socket: Some(canon_dir.join("leader.sock")),
        profile_dir: Some(canon_dir),
        env,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokAuthKind {
    Siwc,
    GrokOAuth,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct GrokFailoverPolicyInput {
    pub auth_kind: GrokAuthKind,
    pub auto_switch_requested: bool,
    pub candidate_profiles: Vec<String>,
    pub allow_openai_pool_fallback: bool,
}

/// Enforces strict prohibition on SIWC/unknown-auth auto-failover and zero `openai` OAuth pool fallback.
pub fn evaluate_grok_failover_policy(
    input: &GrokFailoverPolicyInput,
) -> Result<(), GrokErrorEnvelope> {
    if input.allow_openai_pool_fallback {
        return Err(grok_error(
            GrokAcpFailureCode::OpenAiPoolFallbackBlocked,
            None,
        ));
    }
    if matches!(input.auth_kind, GrokAuthKind::Siwc | GrokAuthKind::Unknown)
        && (input.auto_switch_requested || input.candidate_profiles.len() > 1)
    {
        return Err(grok_error(GrokAcpFailureCode::AutoFailoverBlocked, None));
    }
    Ok(())
}
