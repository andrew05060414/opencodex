//! P15-26a: `codebuddy` / `codebuddy-cn` and `qoder` / `qoder-cn` strict region-key isolation.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::secret::SecretString;

use super::env_scrub::{EnvScrubConfig, build_scrubbed_env};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdapterRegion {
    Global,
    Cn,
}

impl AdapterRegion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Cn => "cn",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegionProviderFamily {
    CodeBuddy,
    Qoder,
}

#[derive(Debug, Clone)]
pub struct RegionCredential {
    pub family: RegionProviderFamily,
    pub region: AdapterRegion,
    pub secret: SecretString,
}

impl RegionCredential {
    pub fn new(
        family: RegionProviderFamily,
        region: AdapterRegion,
        secret: impl Into<SecretString>,
    ) -> Self {
        Self {
            family,
            region,
            secret: secret.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionIsolationError {
    EmptyCredential,
    FamilyMismatch {
        expected: RegionProviderFamily,
        actual: RegionProviderFamily,
    },
    CrossRegionCredentialBlocked {
        provider_id: &'static str,
        expected_region: AdapterRegion,
        credential_region: AdapterRegion,
    },
    NonCanonicalBaseUrl {
        provider_id: &'static str,
        expected_url: &'static str,
        actual_url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeBuddyProfile {
    pub provider_id: &'static str,
    pub region: AdapterRegion,
    pub internet_environment: &'static str,
    pub canonical_base_url: &'static str,
    pub token_env: &'static str,
    pub binary_candidates: &'static [&'static str],
}

pub const CODEBUDDY_GLOBAL_PROFILE: CodeBuddyProfile = CodeBuddyProfile {
    provider_id: "codebuddy",
    region: AdapterRegion::Global,
    internet_environment: "public",
    canonical_base_url: "https://www.codebuddy.ai",
    token_env: "CODEBUDDY_API_KEY",
    binary_candidates: &["codebuddy", "cbc", "codebuddy-code"],
};

pub const CODEBUDDY_CN_PROFILE: CodeBuddyProfile = CodeBuddyProfile {
    provider_id: "codebuddy-cn",
    region: AdapterRegion::Cn,
    internet_environment: "internal",
    canonical_base_url: "https://www.codebuddy.cn",
    token_env: "CODEBUDDY_API_KEY",
    binary_candidates: &["codebuddy", "cbc", "codebuddy-code"],
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QoderProfile {
    pub provider_id: &'static str,
    pub region: AdapterRegion,
    pub canonical_base_url: &'static str,
    pub token_env: &'static str,
    pub opposite_token_env: &'static str,
    pub binary_candidates: &'static [&'static str],
}

pub const QODER_GLOBAL_PROFILE: QoderProfile = QoderProfile {
    provider_id: "qoder",
    region: AdapterRegion::Global,
    canonical_base_url: "https://qoder.com",
    token_env: "QODER_PERSONAL_ACCESS_TOKEN",
    opposite_token_env: "QODERCN_PERSONAL_ACCESS_TOKEN",
    binary_candidates: &["qoder", "qodercli"],
};

pub const QODER_CN_PROFILE: QoderProfile = QoderProfile {
    provider_id: "qoder-cn",
    region: AdapterRegion::Cn,
    canonical_base_url: "https://qoder.cn",
    token_env: "QODERCN_PERSONAL_ACCESS_TOKEN",
    opposite_token_env: "QODER_PERSONAL_ACCESS_TOKEN",
    binary_candidates: &["qodercn", "qoderclicn"],
};

pub fn resolve_codebuddy_profile(provider_id: &str) -> Option<CodeBuddyProfile> {
    match provider_id {
        "codebuddy" => Some(CODEBUDDY_GLOBAL_PROFILE),
        "codebuddy-cn" => Some(CODEBUDDY_CN_PROFILE),
        _ => None,
    }
}

pub fn resolve_qoder_profile(provider_id: &str) -> Option<QoderProfile> {
    match provider_id {
        "qoder" => Some(QODER_GLOBAL_PROFILE),
        "qoder-cn" => Some(QODER_CN_PROFILE),
        _ => None,
    }
}

fn normalize_origin(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

pub fn validate_codebuddy_base_url(
    profile: &CodeBuddyProfile,
    base_url: &str,
) -> Result<(), RegionIsolationError> {
    if normalize_origin(base_url) != profile.canonical_base_url {
        return Err(RegionIsolationError::NonCanonicalBaseUrl {
            provider_id: profile.provider_id,
            expected_url: profile.canonical_base_url,
            actual_url: base_url.to_owned(),
        });
    }
    Ok(())
}

pub fn validate_qoder_base_url(
    profile: &QoderProfile,
    base_url: &str,
) -> Result<(), RegionIsolationError> {
    if normalize_origin(base_url) != profile.canonical_base_url {
        return Err(RegionIsolationError::NonCanonicalBaseUrl {
            provider_id: profile.provider_id,
            expected_url: profile.canonical_base_url,
            actual_url: base_url.to_owned(),
        });
    }
    Ok(())
}

/// Builds a strictly region-isolated child environment for `codebuddy` or `codebuddy-cn`.
/// Refuses credentials from the opposite region and strips all parent `CODEBUDDY_*` / `QODER*` keys.
pub fn build_codebuddy_child_env(
    profile: &CodeBuddyProfile,
    credential: &RegionCredential,
    base_url: &str,
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
) -> Result<BTreeMap<String, String>, RegionIsolationError> {
    validate_codebuddy_base_url(profile, base_url)?;
    if credential.family != RegionProviderFamily::CodeBuddy {
        return Err(RegionIsolationError::FamilyMismatch {
            expected: RegionProviderFamily::CodeBuddy,
            actual: credential.family,
        });
    }
    if credential.region != profile.region {
        return Err(RegionIsolationError::CrossRegionCredentialBlocked {
            provider_id: profile.provider_id,
            expected_region: profile.region,
            credential_region: credential.region,
        });
    }
    let Some(token) = credential.secret.trim_non_empty() else {
        return Err(RegionIsolationError::EmptyCredential);
    };

    let cfg = EnvScrubConfig::standard(workspace_tmp)
        .deny_prefix("CODEBUDDY_")
        .deny_prefix("QODER_")
        .deny_prefix("QODERCN_")
        .pin(profile.token_env, token)
        .pin(
            "CODEBUDDY_INTERNET_ENVIRONMENT",
            profile.internet_environment,
        )
        .pin("CODEBUDDY_CODE_DISABLE_BACKGROUND_TASKS", "1");
    Ok(build_scrubbed_env(host_env, &cfg))
}

/// Builds a strictly region-isolated child environment for `qoder` or `qoder-cn`.
/// Refuses credentials from the opposite region and guarantees the opposite region's token env
/// (`QODER_PERSONAL_ACCESS_TOKEN` vs `QODERCN_PERSONAL_ACCESS_TOKEN`) is NEVER set.
pub fn build_qoder_child_env(
    profile: &QoderProfile,
    credential: &RegionCredential,
    base_url: &str,
    host_env: &BTreeMap<String, String>,
    workspace_tmp: &str,
) -> Result<BTreeMap<String, String>, RegionIsolationError> {
    validate_qoder_base_url(profile, base_url)?;
    if credential.family != RegionProviderFamily::Qoder {
        return Err(RegionIsolationError::FamilyMismatch {
            expected: RegionProviderFamily::Qoder,
            actual: credential.family,
        });
    }
    if credential.region != profile.region {
        return Err(RegionIsolationError::CrossRegionCredentialBlocked {
            provider_id: profile.provider_id,
            expected_region: profile.region,
            credential_region: credential.region,
        });
    }
    let Some(token) = credential.secret.trim_non_empty() else {
        return Err(RegionIsolationError::EmptyCredential);
    };

    let cfg = EnvScrubConfig::standard(workspace_tmp)
        .deny_prefix("QODER_")
        .deny_prefix("QODERCN_")
        .deny_prefix("CODEBUDDY_")
        .deny_key(profile.opposite_token_env)
        .pin(profile.token_env, token);
    let mut env = build_scrubbed_env(host_env, &cfg);
    env.remove(profile.opposite_token_env);
    Ok(env)
}

const EMBEDDED_ERROR_CODE_KEYS: &[&str] = &[
    "code",
    "error_code",
    "errorCode",
    "err_code",
    "errCode",
    "biz_code",
    "bizCode",
    "statusCode",
    "status_code",
    "status",
];

fn parse_qoder_error_code(raw: &Value) -> Option<u64> {
    if let Some(n) = raw.as_u64() {
        return Some(n);
    }
    if let Some(s) = raw.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return trimmed.parse::<u64>().ok();
        }
    }
    None
}

fn has_non_403_embedded_code(obj: &serde_json::Map<String, Value>) -> bool {
    EMBEDDED_ERROR_CODE_KEYS.iter().any(|k| {
        obj.get(*k).is_some_and(|val| {
            let present = match val {
                Value::Null => false,
                Value::String(s) => !s.trim().is_empty(),
                _ => true,
            };
            present && parse_qoder_error_code(val) != Some(403)
        })
    })
}

/// Detects `qoder-cn` 403 account-level resource-pack exhaustion via strict URL + allowlisted keys.
pub fn is_qoder_cn_quota_pricing_failure(message: &str) -> bool {
    let trimmed = message.trim();
    let Some(rest) = trimmed.strip_prefix("inference.remoteChat.stream failed (403):") else {
        return false;
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(rest.trim()) else {
        return false;
    };
    if has_non_403_embedded_code(&obj) {
        return false;
    }
    if let Some(Value::Object(err)) = obj.get("error")
        && has_non_403_embedded_code(err)
    {
        return false;
    }
    if let Some(Value::Object(data)) = obj.get("data")
        && has_non_403_embedded_code(data)
    {
        return false;
    }
    let only_allowed = obj
        .keys()
        .all(|k| k == "pricingUrl" || EMBEDDED_ERROR_CODE_KEYS.contains(&k.as_str()));
    if !only_allowed {
        return false;
    }
    obj.get("pricingUrl").and_then(Value::as_str) == Some("https://qoder.com.cn/pricing")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QoderFailureClass {
    InvalidApiKey,
    PermissionDenied,
    InsufficientQuota { api_key_recovery: bool },
    Other,
}

pub fn classify_qoder_vendor_code(raw: &Value) -> QoderFailureClass {
    match parse_qoder_error_code(raw) {
        Some(105) => QoderFailureClass::InvalidApiKey,
        Some(114) => QoderFailureClass::PermissionDenied,
        Some(110 | 118) => QoderFailureClass::InsufficientQuota {
            api_key_recovery: true,
        },
        Some(113 | 115 | 116 | 117 | 119 | 122) => QoderFailureClass::InsufficientQuota {
            api_key_recovery: false,
        },
        _ => QoderFailureClass::Other,
    }
}
