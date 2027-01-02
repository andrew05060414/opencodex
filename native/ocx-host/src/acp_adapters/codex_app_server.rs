//! P15-25a: `codex-app-server` per-profile `CODEX_HOME` isolation, strict D8 SIWC / unknown-auth
//! auto-failover prohibition, and unconditional zero fallback to `openai` OAuth pool.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::env_scrub::{
    EgressMode, EnvScrubConfig, build_scrubbed_env, canonicalize_best_effort,
    path_is_private_non_empty_file, paths_overlap, resolve_isolated_profile_dir,
};

pub const CODEX_APP_SERVER_PROVIDER_ID: &str = "codex-app-server";
pub const CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED: &str = "codex_app_server_siwc_rotation_blocked";
pub const CODEX_APP_SERVER_PROFILE_REQUIRED: &str = "codex_app_server_profile_required";
pub const CODEX_MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;
pub const CODEX_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
pub const CODEX_MAX_TOTAL_STDOUT_BYTES: usize = 64 * 1024 * 1024;

pub const CODEX_LOCKDOWN_ARGS: &[&str] = &[
    "-c",
    "model_provider=\"openai\"",
    "-c",
    "web_search=\"disabled\"",
    "-c",
    "features.shell_tool=false",
    "-c",
    "features.apply_patch_freeform=false",
    "-c",
    "features.unified_exec=false",
    "-c",
    "features.view_image_tool=false",
    "-c",
    "features.web_search_request=false",
    "-c",
    "features.remote_compaction=false",
    "-c",
    "features.rmcp_client=false",
    "-c",
    "features.mcp_oauth_credentials_store=false",
    "-c",
    "features.child_agents_md=false",
    "-c",
    "features.skills=false",
    "-c",
    "features.undo=false",
    "-c",
    "features.collab=false",
    "-c",
    "features.exec_policy=false",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexProfileAuthKind {
    Siwc,
    ApiKey,
    None,
    Unknown,
}

/// Fail-closed: `Siwc`, `Unknown`, and `None` are all protected from automatic rotation/failover.
pub fn is_siwc_rotation_protected(auth_kind: CodexProfileAuthKind) -> bool {
    auth_kind != CodexProfileAuthKind::ApiKey
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexSelectionMode {
    Manual,
    AutoRotate,
    PoolFailover,
    RoundRobin,
    LeastUsed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexSelectionTrigger {
    UserSelected,
    QuotaExhausted,
    RateLimit,
    ErrorFailover,
}

#[derive(Debug, Clone, Default)]
pub struct AutomatedTurnSignals {
    pub combo_attempt: bool,
    pub subagent_fallback: bool,
    pub policy_route: bool,
    pub internal_decision_call: bool,
}

impl AutomatedTurnSignals {
    pub fn is_automated(&self) -> bool {
        self.combo_attempt
            || self.subagent_fallback
            || self.policy_route
            || self.internal_decision_call
    }
}

#[derive(Debug, Clone)]
pub struct SiwcRotationPolicyInput {
    pub auth_kind: CodexProfileAuthKind,
    pub selection_mode: CodexSelectionMode,
    pub profile_name: Option<String>,
    pub candidate_profiles: Vec<String>,
    pub triggered_by: Option<CodexSelectionTrigger>,
    pub allow_openai_codex_pool_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexPolicyRefusal {
    pub status: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

pub fn valid_codex_profile_name(name: &str) -> bool {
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

fn refuse(code: &'static str, message: &str) -> CodexPolicyRefusal {
    CodexPolicyRefusal {
        status: 403,
        error_type: "permission_error",
        code,
        message: message.to_owned(),
        retryable: false,
    }
}

/// Evaluates D8 SIWC / unknown-auth no-rotation and zero OpenAI OAuth pool fallback rules.
pub fn evaluate_siwc_rotation_policy(
    input: &SiwcRotationPolicyInput,
) -> Result<String, CodexPolicyRefusal> {
    if input.allow_openai_codex_pool_fallback {
        return Err(refuse(
            CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
            "Codex (App Server) is a separate provider and cannot automatically fall back to the OpenAI (Codex OAuth) account pool.",
        ));
    }

    if is_siwc_rotation_protected(input.auth_kind) {
        if input.selection_mode != CodexSelectionMode::Manual {
            return Err(refuse(
                CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
                "Automatic account rotation and pool failover are disabled for Codex (App Server) Sign in with ChatGPT (SIWC) and unknown-auth profiles.",
            ));
        }
        if let Some(trigger) = input.triggered_by
            && trigger != CodexSelectionTrigger::UserSelected
        {
            return Err(refuse(
                CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
                "Automatic failover triggers are disabled for Codex (App Server) SIWC and unknown-auth profiles.",
            ));
        }
        if input.candidate_profiles.len() > 1 {
            return Err(refuse(
                CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED,
                "Multi-profile failover candidate lists are disabled for Codex (App Server) SIWC and unknown-auth profiles.",
            ));
        }
    }

    let Some(name) = input.profile_name.as_deref() else {
        return Err(refuse(
            CODEX_APP_SERVER_PROFILE_REQUIRED,
            "Codex (App Server) requires an explicitly selected named profile isolated from default ~/.codex.",
        ));
    };
    if !valid_codex_profile_name(name) {
        return Err(refuse(
            CODEX_APP_SERVER_PROFILE_REQUIRED,
            "Codex (App Server) requires a valid named profile slug isolated from default ~/.codex.",
        ));
    }
    Ok(name.to_owned())
}

/// Evaluates turn dispatch policy including automated-turn signals (combo/subagent/policy-route).
pub fn evaluate_codex_turn_dispatch(
    base: &SiwcRotationPolicyInput,
    automated: &AutomatedTurnSignals,
) -> Result<String, CodexPolicyRefusal> {
    if !automated.is_automated() {
        return evaluate_siwc_rotation_policy(base);
    }
    let forced = SiwcRotationPolicyInput {
        auth_kind: base.auth_kind,
        selection_mode: CodexSelectionMode::PoolFailover,
        profile_name: base.profile_name.clone(),
        candidate_profiles: base.candidate_profiles.clone(),
        triggered_by: Some(CodexSelectionTrigger::ErrorFailover),
        allow_openai_codex_pool_fallback: base.allow_openai_codex_pool_fallback
            || automated.combo_attempt,
    };
    evaluate_siwc_rotation_policy(&forced)
}

/// Bidirectional path containment check ensuring a named profile directory never aliases,
/// nests inside, or encloses default `~/.codex` or an explicit host `CODEX_HOME`.
pub fn assert_isolated_from_default_codex_home(
    candidate: &Path,
    default_codex_home: &Path,
    host_codex_home: Option<&Path>,
) -> Result<PathBuf, String> {
    let canon_candidate = std::fs::canonicalize(candidate)
        .map_err(|e| format!("failed to resolve codex profile directory: {e}"))?;
    let mut forbidden = vec![default_codex_home];
    if let Some(host) = host_codex_home {
        forbidden.push(host);
    }
    for base in forbidden {
        let resolved = canonicalize_best_effort(base)?;
        if paths_overlap(&canon_candidate, &resolved) {
            return Err(format!(
                "codex-app-server profile {} must be strictly isolated from {}",
                canon_candidate.display(),
                resolved.display()
            ));
        }
    }
    Ok(canon_candidate)
}

/// Read-only inspection of `<codex_home>/auth.json` without mutating or logging secrets.
pub fn read_profile_auth_kind(codex_home: &Path) -> CodexProfileAuthKind {
    let auth_path = codex_home.join("auth.json");
    match std::fs::symlink_metadata(&auth_path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return CodexProfileAuthKind::None;
        }
        Err(_) => return CodexProfileAuthKind::Unknown,
    }
    if !path_is_private_non_empty_file(&auth_path, CODEX_MAX_AUTH_FILE_BYTES) {
        return CodexProfileAuthKind::Unknown;
    }
    let Ok(raw) = std::fs::read_to_string(&auth_path) else {
        return CodexProfileAuthKind::Unknown;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return CodexProfileAuthKind::Unknown;
    };
    let Some(obj) = parsed.as_object() else {
        return CodexProfileAuthKind::Unknown;
    };

    let auth_mode = obj
        .get("auth_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let has_chatgpt_tokens = obj
        .get("tokens")
        .and_then(Value::as_object)
        .is_some_and(|tokens| {
            ["access_token", "refresh_token", "id_token"]
                .iter()
                .any(|k| {
                    tokens
                        .get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                })
        });
    if matches!(auth_mode.as_str(), "chatgpt" | "chatgptauthtokens" | "siwc") || has_chatgpt_tokens
    {
        return CodexProfileAuthKind::Siwc;
    }

    let has_api_key = obj
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if matches!(auth_mode.as_str(), "apikey" | "api_key") || has_api_key {
        return CodexProfileAuthKind::ApiKey;
    }

    CodexProfileAuthKind::Unknown
}

#[derive(Debug, Clone)]
pub struct CodexProfileLaunchSpec {
    pub profile_name: String,
    pub codex_home: PathBuf,
    pub auth_kind: CodexProfileAuthKind,
    pub env: BTreeMap<String, String>,
}

pub fn prepare_codex_profile_launch(
    profiles_root: &Path,
    default_codex_home: &Path,
    host_codex_home: Option<&Path>,
    profile_name: &str,
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
    egress: Option<EgressMode>,
) -> Result<CodexProfileLaunchSpec, String> {
    if !valid_codex_profile_name(profile_name) {
        return Err(format!(
            "invalid codex-app-server profile name: {profile_name}"
        ));
    }
    let mut forbidden = vec![default_codex_home];
    if let Some(host) = host_codex_home {
        forbidden.push(host);
    }
    let isolated = resolve_isolated_profile_dir(profiles_root, profile_name, &forbidden)?;
    let auth_kind = read_profile_auth_kind(&isolated);
    let home_str = isolated.to_string_lossy().into_owned();
    let mut cfg = EnvScrubConfig::standard(workspace_tmp)
        .pin("OCX_SHIM_BYPASS", "1")
        .pin("CODEX_HOME", home_str.clone())
        .pin("CODEX_SQLITE_HOME", home_str);
    cfg.egress = egress;
    let env = build_scrubbed_env(host_env, &cfg);
    Ok(CodexProfileLaunchSpec {
        profile_name: profile_name.to_owned(),
        codex_home: isolated,
        auth_kind,
        env,
    })
}
