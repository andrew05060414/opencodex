//! Model preset materialization and `PUT /api/model-presets` handler
//! (`src/providers/model-presets.ts`, `src/server/management/model-selection-routes.ts`).

use std::collections::HashSet;

use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::catalog::routes::{
    CatalogRefreshOutcome, CatalogRouteRuntime, ModelPresetState, format_utc_now_iso8601,
    parse_json_object,
};
use crate::management::{RespBody, json_response};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPresetsPutResponse {
    pub ok: bool,
    pub provider: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    pub selected: Vec<String>,
    pub catalog_refresh: CatalogRefreshOutcome,
    pub client_integrations: Value,
}

/// Returns `true` when a curated preset is shipped for `provider`.
pub fn has_model_preset(provider: &str) -> bool {
    matches!(provider, "openrouter" | "anthropic" | "anthropic-apikey")
}

/// Evaluates a provider's shipped preset rules against concrete catalog model ids.
pub fn materialize_model_preset(provider: &str, catalog_ids: &[String]) -> Vec<String> {
    if !has_model_preset(provider) {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in catalog_ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let matched = match provider {
            "openrouter" => {
                matches_claude_45(id.strip_prefix("anthropic/"))
                    || matches_prefix_digits(id, "google/gemini-3", &["-pro", "-flash"])
                    || id.starts_with("openai/gpt-5")
                    || id.starts_with("deepseek/deepseek-v4")
                    || id.starts_with("deepseek/deepseek-r2")
                    || id.starts_with("x-ai/grok-4")
                    || id.starts_with("moonshotai/kimi-k2")
                    || id.starts_with("moonshotai/kimi-k3")
                    || id.starts_with("z-ai/glm-4")
                    || id.starts_with("z-ai/glm-5")
            }
            "anthropic" | "anthropic-apikey" => {
                matches_claude_45(Some(id.as_str())) || id.starts_with("claude-fable-5")
            }
            _ => false,
        };
        if matched {
            out.push(id.clone());
        }
    }
    out
}

fn matches_claude_45(rest: Option<&str>) -> bool {
    let Some(s) = rest else {
        return false;
    };
    ["claude-opus-", "claude-sonnet-", "claude-haiku-"]
        .iter()
        .any(|prefix| {
            s.strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with('4') || tail.starts_with('5'))
        })
}

fn matches_prefix_digits(id: &str, base: &str, suffixes: &[&str]) -> bool {
    let Some(rest) = id.strip_prefix(base) else {
        return false;
    };
    let after_minor = if let Some(dot_rest) = rest.strip_prefix('.') {
        let trimmed = dot_rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if trimmed.len() == dot_rest.len() {
            return false;
        }
        trimmed
    } else {
        rest
    };
    suffixes.iter().any(|sfx| after_minor.starts_with(sfx))
}

pub(crate) async fn handle_put_model_presets(
    runtime: &CatalogRouteRuntime,
    body: &[u8],
    cancel: &CancellationToken,
) -> Response<RespBody> {
    let obj = match parse_json_object(body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if provider.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "unknown provider" }),
        );
    }
    let mode = match obj.get("mode").and_then(Value::as_str) {
        Some(m @ ("preset" | "all" | "custom")) => m.to_owned(),
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "mode must be preset, all, or custom" }),
            );
        }
    };

    {
        let cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = cfg.providers.get(&provider) else {
            return json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": "unknown provider" }),
            );
        };
        if mode == "preset" && !has_model_preset(&provider) {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": format!("no model preset is shipped for provider '{provider}'") }),
            );
        }
        if entry.initial_model_selection_pending {
            return json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "Initial model discovery is pending. Refresh the model list and retry.",
                    "code": "initial_model_selection_pending",
                }),
            );
        }
    }

    if mode == "all" {
        {
            let mut cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
            let Some(target) = cfg.providers.get_mut(&provider) else {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "unknown provider" }),
                );
            };
            target.gather.selected_models.clear();
            target.model_preset = None;
        }
        let catalog_refresh = runtime.run_catalog_sync();
        return json_response(
            StatusCode::OK,
            &ModelPresetsPutResponse {
                ok: true,
                provider,
                mode,
                applied_version: None,
                fallback: None,
                selected: Vec::new(),
                catalog_refresh,
                client_integrations: json!({ "synced": false }),
            },
        );
    }

    if mode == "custom" {
        let selected = {
            let mut cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
            let Some(target) = cfg.providers.get_mut(&provider) else {
                return json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "unknown provider" }),
                );
            };
            target.model_preset = Some(ModelPresetState {
                mode: "custom".to_owned(),
                applied_version: target.model_preset.as_ref().and_then(|p| p.applied_version),
                applied_at: target
                    .model_preset
                    .as_ref()
                    .and_then(|p| p.applied_at.clone()),
                fallback: None,
            });
            target.gather.selected_models.clone()
        };
        let catalog_refresh = runtime.run_catalog_sync();
        return json_response(
            StatusCode::OK,
            &ModelPresetsPutResponse {
                ok: true,
                provider,
                mode,
                applied_version: None,
                fallback: None,
                selected,
                catalog_refresh,
                client_integrations: json!({ "synced": false }),
            },
        );
    }

    let inputs = runtime.snapshot_gather_inputs();
    let catalog_ids: Vec<String> =
        match runtime.gatherer.gather_routed_models(&inputs, cancel).await {
            Ok(gathered) => gathered
                .models
                .into_iter()
                .filter(|m| m.provider == provider)
                .map(|m| m.id)
                .collect(),
            Err(_) => Vec::new(),
        };
    let preset_ids = materialize_model_preset(&provider, &catalog_ids);
    let now_iso = format_utc_now_iso8601();
    let preset_result = {
        let mut cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        let Some(target) = cfg.providers.get_mut(&provider) else {
            return json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": "unknown provider" }),
            );
        };
        if preset_ids.is_empty() {
            let prev = target.gather.selected_models.clone();
            target.model_preset = Some(ModelPresetState {
                mode: "all".to_owned(),
                applied_version: Some(1),
                applied_at: Some(now_iso),
                fallback: Some("preset-empty".to_owned()),
            });
            Err(prev)
        } else {
            target.gather.selected_models = preset_ids.clone();
            target.model_preset = Some(ModelPresetState {
                mode: "preset".to_owned(),
                applied_version: Some(1),
                applied_at: Some(now_iso),
                fallback: None,
            });
            Ok(preset_ids)
        }
    };
    let catalog_refresh = runtime.run_catalog_sync();
    match preset_result {
        Err(prev) => json_response(
            StatusCode::OK,
            &ModelPresetsPutResponse {
                ok: true,
                provider,
                mode: "all".to_owned(),
                applied_version: None,
                fallback: Some("preset-empty".to_owned()),
                selected: prev,
                catalog_refresh,
                client_integrations: json!({ "synced": false }),
            },
        ),
        Ok(selected) => json_response(
            StatusCode::OK,
            &ModelPresetsPutResponse {
                ok: true,
                provider,
                mode: "preset".to_owned(),
                applied_version: Some(1),
                fallback: None,
                selected,
                catalog_refresh,
                client_integrations: json!({ "synced": false }),
            },
        ),
    }
}
