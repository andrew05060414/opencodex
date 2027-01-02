//! Payload parsing and URL helpers for provider `/models` discovery
//! (`src/providers/model-discovery.ts`).

use std::collections::HashSet;
use std::net::IpAddr;

use serde_json::Value;

use crate::catalog::CatalogModel;
use crate::catalog::provider_fetch::{
    MAX_DISCOVERY_MODELS, MAX_MODEL_ID_LEN, MAX_OWNED_BY_LEN, ProviderFetchError,
    ProviderFetchResult,
};
use crate::security::is_restricted_ip;

pub(crate) fn is_unconditionally_blocked_hostname(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let norm = unbracketed.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "metadata"
            | "metadata.goog"
            | "metadata.google.internal"
            | "instance-data"
            | "instance-data.ec2.internal"
            | "metadata.azure.internal"
            | "metadata.tencentyun.com"
            | "metadata.aliyun.internal"
    ) || norm.ends_with(".metadata.google.internal")
        || norm.ends_with(".ec2.internal")
    {
        return true;
    }
    if let Ok(ip) = norm.parse::<IpAddr>() {
        return is_blocked_resolved_ip(ip, true);
    }
    false
}

/// Admits only loopback or RFC 1918 / ULA private addresses when `allow_private_network` is true.
/// Cloud metadata (`169.254.169.254`, `169.254.170.2`, `100.100.100.200`, `fd00:ec2::254`),
/// link-local (`169.254.0.0/16`, `fe80::/10`), unspecified (`0.0.0.0/8`, `::`), CGNAT, and
/// translated/NAT64 ranges remain unconditionally blocked.
pub(crate) fn is_blocked_resolved_ip(ip: IpAddr, allow_private_network: bool) -> bool {
    if !is_restricted_ip(ip) {
        return false;
    }
    if !allow_private_network {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_private()),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return !(mapped.is_loopback() || mapped.is_private());
            }
            if v6.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] {
                return true;
            }
            !(v6.is_loopback() || v6.is_unique_local())
        }
    }
}

/// Builds the default OpenAI-compatible `/models` discovery URL (`providerModelsUrl`).
pub fn provider_models_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let without_models = trimmed.strip_suffix("/models").unwrap_or(trimmed);
    format!("{without_models}/models")
}

/// Parses OpenAI (`data[]`), Codex (`models[].slug`), Google (`models[].name`), or top-level array.
pub fn parse_models_payload(
    provider_name: &str,
    body: &[u8],
    max_models: usize,
    skip_invalid_rows: bool,
) -> Result<ProviderFetchResult, ProviderFetchError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| ProviderFetchError::InvalidResponse("invalid JSON in /models".to_owned()))?;
    let rows = match &value {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(obj) => {
            if let Some(Value::Array(arr)) = obj.get("data") {
                arr.as_slice()
            } else if let Some(Value::Array(arr)) = obj.get("models") {
                arr.as_slice()
            } else {
                return Err(ProviderFetchError::InvalidResponse(
                    "expected data[] or models[] array".to_owned(),
                ));
            }
        }
        _ => {
            return Err(ProviderFetchError::InvalidResponse(
                "unexpected JSON root shape".to_owned(),
            ));
        }
    };
    let cap = max_models.min(MAX_DISCOVERY_MODELS);
    if rows.len() > cap {
        return Err(ProviderFetchError::InvalidResponse(format!(
            "exceeded {cap}-row model limit"
        )));
    }
    let mut models = Vec::with_capacity(rows.len());
    let mut seen_ids = HashSet::with_capacity(rows.len());
    let mut skipped = 0usize;
    for row in rows {
        match parse_single_model_row(provider_name, row) {
            Some(model) => {
                if seen_ids.insert(model.id.clone()) {
                    models.push(model);
                }
            }
            None if skip_invalid_rows => skipped += 1,
            None => {
                return Err(ProviderFetchError::InvalidResponse(
                    "malformed model row in discovery response".to_owned(),
                ));
            }
        }
    }
    if skipped > 0 && models.is_empty() {
        return Err(ProviderFetchError::InvalidResponse(
            "all model rows in discovery response were invalid".to_owned(),
        ));
    }
    Ok(ProviderFetchResult {
        models,
        raw_count: rows.len(),
        skipped_invalid_rows: skipped,
    })
}

fn parse_single_model_row(provider_name: &str, row: &Value) -> Option<CatalogModel> {
    let obj = row.as_object()?;
    let raw_id = obj
        .get("id")
        .or_else(|| obj.get("slug"))
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)?
        .trim();
    let id = raw_id.strip_prefix("models/").unwrap_or(raw_id).trim();
    if id.is_empty() || id.len() > MAX_MODEL_ID_LEN || id.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut model = CatalogModel::minimal(provider_name, id);
    if let Some(owned) = obj.get("owned_by").and_then(Value::as_str) {
        let trimmed = owned.trim();
        if !trimmed.is_empty() && trimmed.len() <= MAX_OWNED_BY_LEN {
            model.owned_by = Some(trimmed.to_owned());
        }
    }
    if let Some(ctx) = obj
        .get("context_window")
        .or_else(|| obj.get("context_length"))
        .or_else(|| obj.get("inputTokenLimit"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
    {
        model.context_window = Some(ctx);
    }
    if let Some(max_out) = obj
        .get("max_output_tokens")
        .or_else(|| obj.get("outputTokenLimit"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
    {
        model.max_output_tokens = Some(max_out);
    }
    if let Some(display) = obj
        .get("display_name")
        .or_else(|| obj.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        model.display_name = Some(display.to_owned());
    }
    if let Some(modalities) = obj.get("input_modalities").and_then(Value::as_array) {
        let parsed: Vec<String> = modalities
            .iter()
            .filter_map(Value::as_str)
            .filter(|m| matches!(*m, "text" | "image" | "audio"))
            .map(ToOwned::to_owned)
            .collect();
        if !parsed.is_empty() {
            model.input_modalities = Some(parsed);
        }
    }
    Some(model)
}
