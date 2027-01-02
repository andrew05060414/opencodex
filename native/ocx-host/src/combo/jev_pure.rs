//! Pure sans-IO JEV decision logic matching `src/combos/jev*.ts`:
//! timeout policy, URL & credential isolation, candidate bounds, and choice response validation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use super::jev_quota::*;
pub use super::jev_state::{
    build_jev_state, has_jev_decision_state, redact_judgment_secrets, strip_protected_envelopes,
};

pub const CANONICAL_JEV_PROVIDER_ID: &str = "jev";
pub const JEV_API_URL: &str = "https://api.typesafe.ai/v1/systemone";
pub const JEV_MODEL: &str = "jev-latest";

pub const JEV_DECISION_TIMEOUT_MIN_MS: u64 = 1_000;
pub const JEV_DECISION_TIMEOUT_MAX_MS: u64 = 120_000;
pub const JEV_DECISION_TIMEOUT_DEFAULT_MS: u64 = 4_000;

pub const JEV_MAX_CANDIDATES: usize = 64;
pub const JEV_MAX_CANDIDATE_FIELD_CHARS: usize = 512;
pub const JEV_MAX_REQUEST_BYTES: usize = 65_536;
pub const JEV_MAX_RESPONSE_BYTES: usize = 65_536;

pub const JEV_SESSION_PIN_TTL_MIN_MS: u64 = 60_000;
pub const JEV_SESSION_PIN_TTL_MAX_MS: u64 = 86_400_000;

const TYPESAFE_ENV_KEYS: &[&str] = &["TYPESAFE_API_KEY", "JEV_API_KEY"];
const VALID_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JevCostTier {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JevDecisionBackend {
    Typesafe,
    Systemone,
    Model,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JevGate {
    Apply,
    MissingKey,
    NoChoices,
    NoState,
    Timeout,
    Network,
    Redirect,
    Http,
    Malformed,
    Invalid,
}

/// Default 4s decision timeout, clamped into `1..=120s` (`1_000..=120_000` ms).
/// Runtime timeout resolution matching TS `jevDecisionTimeoutMs`:
/// returns `ms` iff within `1_000..=120_000`, otherwise falls back to `4_000` ms.
pub fn resolve_decision_timeout_ms(value: Option<u64>) -> u64 {
    match value {
        Some(ms) if (JEV_DECISION_TIMEOUT_MIN_MS..=JEV_DECISION_TIMEOUT_MAX_MS).contains(&ms) => ms,
        _ => JEV_DECISION_TIMEOUT_DEFAULT_MS,
    }
}

/// Strict validation for `POST /api/combos/decision-test` and config writes.
pub fn validate_decision_timeout_ms(value: Option<i64>) -> Result<u64, String> {
    let Some(ms) = value else {
        return Ok(JEV_DECISION_TIMEOUT_DEFAULT_MS);
    };
    if ms < JEV_DECISION_TIMEOUT_MIN_MS as i64 || ms > JEV_DECISION_TIMEOUT_MAX_MS as i64 {
        return Err(format!(
            "decisionTimeoutMs must be an integer from {JEV_DECISION_TIMEOUT_MIN_MS} to {JEV_DECISION_TIMEOUT_MAX_MS}"
        ));
    }
    Ok(ms as u64)
}

/// Validate HTTPS decision endpoint or local HTTP `/systemone` endpoint.
pub fn is_system_one_endpoint(base_url: &str) -> bool {
    let raw = base_url.trim();
    if raw.is_empty()
        || raw.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || raw.contains('?')
        || raw.contains('#')
    {
        return false;
    }
    let (is_https, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (false, r)
    } else {
        return false;
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let Some((host, is_ipv6)) = parse_strict_authority(authority) else {
        return false;
    };
    if is_https {
        return true;
    }
    let is_local = if is_ipv6 {
        host.parse::<std::net::Ipv6Addr>().is_ok_and(|ip| {
            ip.is_loopback()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private())
        })
    } else if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        v4.is_loopback() || v4.is_private()
    } else {
        host == "localhost"
    };
    is_local && path.trim_end_matches('/').ends_with("/systemone")
}

fn parse_strict_authority(authority: &str) -> Option<(String, bool)> {
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let ip_str = &rest[..end];
        let after = &rest[end + 1..];
        if !after.is_empty() {
            let port_str = after.strip_prefix(':')?;
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
        }
        ip_str.parse::<std::net::Ipv6Addr>().ok()?;
        return Some((ip_str.to_ascii_lowercase(), true));
    }
    let mut parts = authority.split(':');
    let host_raw = parts.next()?;
    if let Some(port_str) = parts.next() {
        if parts.next().is_some() || port_str.is_empty() {
            return None;
        }
        let port: u16 = port_str.parse().ok()?;
        if port == 0 {
            return None;
        }
    }
    if host_raw.is_empty()
        || host_raw.starts_with('.')
        || host_raw.ends_with('.')
        || host_raw.contains("..")
        || !host_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    Some((host_raw.to_ascii_lowercase(), false))
}

/// Reject TypeSafe env references or cross-provider keychain references on self-hosted JEV rows.
pub fn validate_self_hosted_api_key(
    provider_id: &str,
    raw_key: Option<&str>,
) -> Result<Option<String>, &'static str> {
    let Some(raw) = raw_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if provider_id != CANONICAL_JEV_PROVIDER_ID {
        let env_name = raw
            .strip_prefix("${")
            .and_then(|s| s.strip_suffix('}'))
            .or_else(|| raw.strip_prefix('$'));
        if env_name.is_some_and(|name| TYPESAFE_ENV_KEYS.contains(&name)) {
            return Err("self-hosted JEV provider cannot reference TypeSafe env credentials");
        }
        if let Some(owner) = raw.strip_prefix("keychain:")
            && !owner.starts_with(&format!("{provider_id}/"))
            && owner != provider_id
        {
            return Err(
                "self-hosted JEV provider cannot reference another provider keychain entry",
            );
        }
    }
    Ok(Some(raw.to_owned()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JevCandidate {
    pub key: String,
    pub provider: String,
    pub model: String,
    pub reasoning_efforts: Vec<String>,
    pub model_profile: Option<String>,
    pub cost_tier: Option<JevCostTier>,
    pub quota_tier: Option<JevQuotaTier>,
    pub metered: bool,
}

impl JevCandidate {
    pub fn options(&self) -> Vec<(String, Option<String>)> {
        let mut seen = BTreeSet::new();
        let valid: Vec<String> = self
            .reasoning_efforts
            .iter()
            .filter(|e| VALID_EFFORTS.contains(&e.as_str()) && seen.insert((*e).clone()))
            .cloned()
            .collect();
        if valid.is_empty() {
            vec![(format!("{}:none", self.key), None)]
        } else {
            valid
                .into_iter()
                .map(|e| (format!("{}:{e}", self.key), Some(e)))
                .collect()
        }
    }
}

pub fn candidates_fit_request_bounds(candidates: &[JevCandidate]) -> bool {
    !candidates.is_empty()
        && candidates.len() <= JEV_MAX_CANDIDATES
        && candidates.iter().all(|c| {
            !c.key.is_empty()
                && c.key.len() <= JEV_MAX_CANDIDATE_FIELD_CHARS
                && !c.provider.is_empty()
                && c.provider.len() <= JEV_MAX_CANDIDATE_FIELD_CHARS
                && !c.model.is_empty()
                && c.model.len() <= JEV_MAX_CANDIDATE_FIELD_CHARS
                && c.model_profile
                    .as_ref()
                    .is_none_or(|p| p.len() <= JEV_MAX_CANDIDATE_FIELD_CHARS)
        })
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedJevChoice {
    pub target_key: String,
    pub effort: Option<String>,
    pub confidence: Option<f64>,
    pub chosen_probability: Option<f64>,
}

/// Validate a JEV decision response against the allowlisted candidate options.
pub fn parse_jev_decision(
    payload: &Value,
    candidates: &[JevCandidate],
) -> Result<ParsedJevChoice, &'static str> {
    let answer = if let Some(route) = payload
        .get("answers")
        .and_then(|a| a.get("route"))
        .and_then(Value::as_object)
    {
        route
    } else if let Some(arr) = payload.get("answers").and_then(Value::as_array) {
        let mut matches = arr
            .iter()
            .filter_map(Value::as_object)
            .filter(|o| o.get("name").and_then(Value::as_str) == Some("route"));
        let first = matches.next().ok_or("missing JEV route decision")?;
        if matches.next().is_some() {
            return Err("duplicate JEV route decision");
        }
        first
    } else {
        return Err("missing JEV route decision");
    };

    let mut allowed: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for c in candidates {
        for (choice_key, effort) in c.options() {
            if allowed
                .insert(choice_key, (c.key.clone(), effort))
                .is_some()
            {
                return Err("duplicate JEV route choice");
            }
        }
    }
    let choice_val = answer
        .get("choice")
        .and_then(Value::as_str)
        .or_else(|| answer.get("value").and_then(Value::as_str))
        .ok_or("unknown JEV route choice")?;
    let (target_key, effort) = allowed.get(choice_val).ok_or("unknown JEV route choice")?;

    let mut chosen_probability = None;
    if let Some(probs) = answer.get("probabilities") {
        let mut parsed_probs: BTreeMap<String, f64> = BTreeMap::new();
        if let Some(prob_map) = probs.as_object() {
            for (k, val) in prob_map {
                let p = val.as_f64().ok_or("invalid JEV route probabilities")?;
                if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                    return Err("invalid JEV route probabilities");
                }
                parsed_probs.insert(k.clone(), p);
            }
        } else if let Some(prob_arr) = probs.as_array() {
            for entry in prob_arr {
                let obj = entry.as_object().ok_or("invalid JEV route probabilities")?;
                let key = obj
                    .get("choice")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("value").and_then(Value::as_str))
                    .ok_or("invalid JEV route probabilities")?;
                let p = obj
                    .get("probability")
                    .and_then(Value::as_f64)
                    .ok_or("invalid JEV route probabilities")?;
                if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                    return Err("invalid JEV route probabilities");
                }
                if parsed_probs.insert(key.to_owned(), p).is_some() {
                    return Err("duplicate JEV route probability");
                }
            }
        } else {
            return Err("invalid JEV route probabilities");
        }
        if parsed_probs.len() != allowed.len()
            || !allowed.keys().all(|k| parsed_probs.contains_key(k))
        {
            return Err("incomplete JEV route distribution");
        }
        let (mut sum, mut max_p) = (0.0f64, 0.0f64);
        for &p in parsed_probs.values() {
            sum += p;
            max_p = max_p.max(p);
        }
        let selected = parsed_probs
            .get(choice_val)
            .copied()
            .ok_or("invalid JEV route probabilities")?;
        if (sum - 1.0).abs() > 0.02 || selected < max_p - 1e-6 {
            return Err("inconsistent JEV route distribution");
        }
        chosen_probability = Some(selected);
    }

    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && (0.0..=1.0).contains(c));
    Ok(ParsedJevChoice {
        target_key: target_key.clone(),
        effort: effort.clone(),
        confidence,
        chosen_probability,
    })
}

/// Resolve fallback effort matching TS `resolveEffortAtOrBelow("medium", reasoningEfforts)`:
/// highest supported rung at or below `medium`, else lowest supported rung above `medium`.
pub fn fallback_effort_at_or_below_medium(efforts: &[String]) -> Option<String> {
    for preferred in ["medium", "low", "minimal"] {
        if efforts.iter().any(|e| e == preferred) {
            return Some(preferred.to_owned());
        }
    }
    for higher in ["high", "xhigh", "max", "ultra"] {
        if efforts.iter().any(|e| e == higher) {
            return Some(higher.to_owned());
        }
    }
    None
}
