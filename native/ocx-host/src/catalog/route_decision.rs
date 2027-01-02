//! Handler for `GET /api/combos/decision-discovery`
//! (`src/server/management/decision-discovery.ts`, `src/server/management/decision-routes.ts`).

use std::collections::{BTreeMap, HashSet};

use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::catalog::routes::CatalogRouteRuntime;
use crate::management::{RespBody, json_response};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionConfiguredRow {
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub usable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionDiscoveredRow {
    pub provider: String,
    pub model: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionDiscoveryResponse {
    pub configured: Vec<DecisionConfiguredRow>,
    pub discovered: Vec<DecisionDiscoveredRow>,
}

/// Derives the System One endpoint (`src/server/management/decision-discovery.ts`).
pub fn system_one_endpoint(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return None;
    }
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let host = after_scheme.split(['/', '?', ':']).next().unwrap_or("");
    if host.eq_ignore_ascii_case("ai-gateway.vercel.sh") {
        if trimmed.ends_with("/decisions") {
            return Some(trimmed.to_owned());
        }
        let stripped = trimmed
            .strip_suffix("/systemone")
            .unwrap_or(trimmed)
            .trim_end_matches('/');
        return Some(format!("{stripped}/decisions"));
    }
    if trimmed.ends_with("/systemone") || trimmed.ends_with("/decisions") {
        return Some(trimmed.to_owned());
    }
    Some(format!("{trimmed}/systemone"))
}

fn has_decision_token(text: &str, match_laya: bool) -> bool {
    let lower = text.to_ascii_lowercase();
    if match_laya && lower.contains("laya") {
        return true;
    }
    let bytes = lower.as_bytes();
    for needle in ["jev", "systemone", "system-one", "decision"] {
        let mut start = 0;
        while let Some(pos) = lower[start..].find(needle) {
            let abs = start + pos;
            let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
            let after_idx = abs + needle.len();
            let after_ok = after_idx == bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
            start = abs + 1;
        }
    }
    false
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).chars().take(128).collect()
}

fn extract_query_param(query: Option<&str>, key: &str) -> String {
    let Some(q) = query else {
        return String::new();
    };
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return percent_decode_query_value(v);
        }
    }
    String::new()
}

pub(crate) async fn handle_get_decision_discovery(
    runtime: &CatalogRouteRuntime,
    query: Option<&str>,
    cancel: &CancellationToken,
) -> Response<RespBody> {
    let term = extract_query_param(query, "q").trim().to_ascii_lowercase();
    let (configured, provider_urls) = {
        let cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        let mut configured = Vec::new();
        let mut urls = BTreeMap::new();
        for (id, entry) in &cfg.providers {
            if entry.gather.adapter == "jev-decision" {
                let url = entry
                    .gather
                    .base_url
                    .trim()
                    .trim_end_matches('/')
                    .to_owned();
                let model = entry
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| entry.gather.configured_models.first().map(String::as_str))
                    .unwrap_or("")
                    .to_owned();
                let scheme_ok = url.starts_with("http://") || url.starts_with("https://");
                let issue = if entry.gather.disabled {
                    Some("disabled".to_owned())
                } else if !scheme_ok {
                    Some("endpoint".to_owned())
                } else if id == "jev" {
                    None
                } else if !(url.ends_with("/systemone") || url.ends_with("/decisions")) {
                    Some("endpoint".to_owned())
                } else if model.is_empty() {
                    Some("model".to_owned())
                } else {
                    None
                };
                configured.push(DecisionConfiguredRow {
                    id: id.clone(),
                    url,
                    model: (!model.is_empty()).then_some(model),
                    usable: issue.is_none(),
                    issue,
                });
            } else if !entry.gather.disabled {
                urls.insert(id.clone(), entry.gather.base_url.clone());
            }
        }
        (configured, urls)
    };

    let inputs = runtime.snapshot_gather_inputs();
    let models = runtime
        .gatherer
        .gather_routed_models(&inputs, cancel)
        .await
        .map(|g| g.models)
        .unwrap_or_default();

    let mut seen = HashSet::new();
    let mut discovered = Vec::new();
    for m in models {
        if discovered.len() >= 50 {
            break;
        }
        let matches = if !term.is_empty() {
            let hay = format!(
                "{} {} {}",
                m.id,
                m.owned_by.as_deref().unwrap_or(""),
                m.display_name.as_deref().unwrap_or("")
            )
            .to_ascii_lowercase();
            hay.contains(&term)
        } else {
            has_decision_token(&m.id, true)
                || m.owned_by
                    .as_deref()
                    .is_some_and(|owner| has_decision_token(owner, false))
        };
        if !matches {
            continue;
        }
        if !seen.insert(format!("{}/{}", m.provider, m.id)) {
            continue;
        }
        if let Some(base_url) = provider_urls.get(&m.provider)
            && let Some(endpoint) = system_one_endpoint(base_url)
        {
            discovered.push(DecisionDiscoveredRow {
                provider: m.provider,
                model: m.id,
                endpoint,
            });
        }
    }

    json_response(
        StatusCode::OK,
        &DecisionDiscoveryResponse {
            configured,
            discovered,
        },
    )
}
