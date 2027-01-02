//! Handlers for injection-model suggestion and Codex role auto-assign:
//! - `POST /api/injection-model/suggest`
//! - `POST /api/codex-agent-roles/auto-assign`

use std::fs;
use std::io::Read;
use std::path::Path;

use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::auth::session::open_readonly_nofollow;
use crate::catalog::CatalogModel;
use crate::catalog::routes::{CatalogRouteRuntime, parse_json_object};
use crate::management::{RespBody, json_response};

pub const ROLE_INSTRUCTIONS_EXCERPT_CHARS: usize = 4_000;
const MAX_ROLE_TOML_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleProposalRow {
    pub role: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub status: String,
    pub tier: String,
    pub effort_intent: String,
    pub domain: String,
    pub proposed_model: Option<String>,
    pub proposed_effort: Option<String>,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InjectionSuggestResponse {
    pub sizing_model: String,
    pub sizing_error: Option<String>,
    pub proposal: RoleProposalRow,
    pub candidates: Vec<Value>,
    pub capability: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleAutoAssignResponse {
    pub sizing_model: String,
    pub sizing_error: Option<String>,
    pub proposals: Vec<RoleProposalRow>,
    pub candidates: Vec<Value>,
    pub capability: Value,
}

fn heuristic_tier_for_work(work: &str) -> (&'static str, &'static str, &'static str) {
    let lower = work.to_ascii_lowercase();
    if lower.contains("security")
        || lower.contains("architecture")
        || lower.contains("migration")
        || lower.contains("release")
    {
        ("frontier", "thorough", "reasoning")
    } else if lower.contains("format")
        || lower.contains("rename")
        || lower.contains("lint")
        || lower.contains("typo")
    {
        ("fast", "glance", "coding")
    } else {
        ("standard", "measured", "coding")
    }
}

fn pick_candidate_for_tier(models: &[CatalogModel], tier: &str) -> Option<String> {
    let pick = match tier {
        "fast" => models.iter().find(|m| {
            let l = m.id.to_ascii_lowercase();
            l.contains("mini") || l.contains("flash") || l.contains("haiku")
        }),
        "frontier" => models.iter().find(|m| {
            let l = m.id.to_ascii_lowercase();
            l.contains("opus") || l.contains("pro") || l.contains("gpt-5")
        }),
        _ => models.iter().find(|m| {
            let l = m.id.to_ascii_lowercase();
            l.contains("sonnet") || l.contains("gpt-5") || l.contains("gemini")
        }),
    };
    pick.or_else(|| models.first())
        .map(CatalogModel::catalog_slug)
}

fn classify_candidate_tier(id: &str) -> &'static str {
    let l = id.to_ascii_lowercase();
    if l.contains("mini")
        || l.contains("flash")
        || l.contains("haiku")
        || l.contains("nano")
        || l.contains("lite")
    {
        "fast"
    } else if l.contains("opus")
        || l.contains("pro")
        || l.contains("gpt-5")
        || l.contains("gpt-6")
        || l.contains("o3")
        || l.contains("r1")
        || l.contains("r2")
    {
        "frontier"
    } else {
        "standard"
    }
}

fn empty_capability_report() -> Value {
    json!({
        "name": Value::Null,
        "url": Value::Null,
        "license": Value::Null,
        "publishedAt": Value::Null,
        "error": Value::Null,
        "domains": {},
    })
}

fn build_classified_candidates(models: &[CatalogModel]) -> Vec<Value> {
    models
        .iter()
        .map(|m| {
            json!({
                "model": m.catalog_slug(),
                "tier": classify_candidate_tier(&m.id),
                "tierSource": "family",
                "unitPrice": Value::Null,
            })
        })
        .collect()
}

fn map_effort(intent: &str) -> String {
    match intent {
        "glance" => "low".to_owned(),
        "thorough" => "high".to_owned(),
        _ => "medium".to_owned(),
    }
}

pub(crate) async fn handle_post_injection_suggest(
    runtime: &CatalogRouteRuntime,
    body: &[u8],
    cancel: &CancellationToken,
) -> Response<RespBody> {
    let obj = match parse_json_object(body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(work) = obj.get("work").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "error": format!("work must be a nonblank string of at most {ROLE_INSTRUCTIONS_EXCERPT_CHARS} characters"),
                "code": "invalid_work",
            }),
        );
    };
    if work.trim().is_empty() || work.chars().count() > ROLE_INSTRUCTIONS_EXCERPT_CHARS {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "error": format!("work must be a nonblank string of at most {ROLE_INSTRUCTIONS_EXCERPT_CHARS} characters"),
                "code": "invalid_work",
            }),
        );
    }
    let explicit_model = match obj.get("model") {
        None => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "model must be a string", "code": "invalid_model" }),
            );
        }
    };

    let (sizing_model, current_model, current_effort) = {
        let cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        let resolved = explicit_model
            .filter(|s| !s.is_empty())
            .or_else(|| cfg.default_codex_model.clone());
        let Some(model) = resolved else {
            return json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "no default model is set in Codex config.toml; pass a sizing model",
                    "code": "no_sizing_model",
                }),
            );
        };
        (
            model,
            cfg.injection_model.clone(),
            cfg.injection_effort.clone(),
        )
    };

    let inputs = runtime.snapshot_gather_inputs();
    let models = runtime
        .gatherer
        .gather_routed_models(&inputs, cancel)
        .await
        .map(|g| g.models)
        .unwrap_or_default();
    let (tier, effort_intent, domain) = heuristic_tier_for_work(work.trim());
    let proposed_model = pick_candidate_for_tier(&models, tier);
    let proposed_effort = proposed_model.as_ref().map(|_| map_effort(effort_intent));
    let candidates = build_classified_candidates(&models);

    json_response(
        StatusCode::OK,
        &InjectionSuggestResponse {
            sizing_model,
            sizing_error: None,
            proposal: RoleProposalRow {
                role: "delegated-work".to_owned(),
                model: current_model,
                effort: current_effort,
                status: if proposed_model.is_some() {
                    "proposed".to_owned()
                } else {
                    "unassigned".to_owned()
                },
                tier: tier.to_owned(),
                effort_intent: effort_intent.to_owned(),
                domain: domain.to_owned(),
                proposed_model,
                proposed_effort,
                rationale: "Sized from delegated work scope and risk.".to_owned(),
            },
            candidates,
            capability: empty_capability_report(),
        },
    )
}

pub(crate) async fn handle_post_role_auto_assign(
    runtime: &CatalogRouteRuntime,
    body: &[u8],
    cancel: &CancellationToken,
) -> Response<RespBody> {
    let parsed_obj = if body.iter().all(|b| b.is_ascii_whitespace()) {
        serde_json::Map::new()
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Null) => serde_json::Map::new(),
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "body must be an object" }),
                );
            }
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "invalid JSON body" }),
                );
            }
        }
    };
    let explicit_model = match parsed_obj.get("model") {
        None => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "model must be a string", "code": "invalid_model" }),
            );
        }
    };

    let (codex_home, sizing_model) = {
        let cfg = runtime.config.lock().unwrap_or_else(|e| e.into_inner());
        if !cfg.lazycodex_detected {
            return json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "omo (Codex / LazyCodex) is not installed in this CODEX_HOME",
                    "code": "lazycodex_not_detected",
                }),
            );
        }
        let resolved = explicit_model
            .filter(|s| !s.is_empty())
            .or_else(|| cfg.default_codex_model.clone());
        let Some(model) = resolved else {
            return json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "no default model is set in Codex config.toml; pass a sizing model",
                    "code": "no_sizing_model",
                }),
            );
        };
        (cfg.codex_home.clone(), model)
    };

    let inputs = runtime.snapshot_gather_inputs();
    let models = runtime
        .gatherer
        .gather_routed_models(&inputs, cancel)
        .await
        .map(|g| g.models)
        .unwrap_or_default();

    let roles = codex_home
        .as_deref()
        .map(scan_agent_role_files)
        .unwrap_or_default();
    let proposals: Vec<RoleProposalRow> = roles
        .into_iter()
        .map(|parsed| {
            let Some(excerpt) = parsed.excerpt else {
                return RoleProposalRow {
                    role: parsed.role,
                    model: parsed.model,
                    effort: parsed.effort,
                    status: "unsized".to_owned(),
                    tier: "standard".to_owned(),
                    effort_intent: "measured".to_owned(),
                    domain: "coding".to_owned(),
                    proposed_model: None,
                    proposed_effort: None,
                    rationale:
                        "the role file has no description or developer_instructions to size from"
                            .to_owned(),
                };
            };
            let (tier, effort_intent, domain) = heuristic_tier_for_work(&excerpt);
            let proposed_model = pick_candidate_for_tier(&models, tier);
            let proposed_effort = proposed_model.as_ref().map(|_| map_effort(effort_intent));
            RoleProposalRow {
                role: parsed.role,
                model: parsed.model,
                effort: parsed.effort,
                status: if proposed_model.is_some() {
                    "proposed".to_owned()
                } else {
                    "unassigned".to_owned()
                },
                tier: tier.to_owned(),
                effort_intent: effort_intent.to_owned(),
                domain: domain.to_owned(),
                proposed_model,
                proposed_effort,
                rationale: "Sized from Codex agent role instructions.".to_owned(),
            }
        })
        .collect();
    let candidates = build_classified_candidates(&models);

    json_response(
        StatusCode::OK,
        &RoleAutoAssignResponse {
            sizing_model,
            sizing_error: None,
            proposals,
            candidates,
            capability: empty_capability_report(),
        },
    )
}

struct ParsedAgentRole {
    role: String,
    model: Option<String>,
    effort: Option<String>,
    excerpt: Option<String>,
}

fn read_bounded_role_toml(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.len() > MAX_ROLE_TOML_BYTES
    {
        return None;
    }
    let file = open_readonly_nofollow(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.file_type().is_file() || opened.len() > MAX_ROLE_TOML_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_ROLE_TOML_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > MAX_ROLE_TOML_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn extract_toml_string_field(raw: &str, key: &str) -> Option<String> {
    let lines: Vec<&str> = raw.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(val) = rest.strip_prefix('=').map(str::trim_start) else {
            continue;
        };
        for delim in ["\"\"\"", "'''"] {
            if let Some(after) = val.strip_prefix(delim) {
                if let Some(end) = after.find(delim) {
                    return Some(after[..end].trim().to_owned());
                }
                let mut acc = String::from(after);
                for next in &lines[idx + 1..] {
                    acc.push('\n');
                    if let Some(end) = next.find(delim) {
                        acc.push_str(&next[..end]);
                        return Some(acc.trim().to_owned());
                    }
                    acc.push_str(next);
                }
                return None;
            }
        }
        for quote in ['"', '\''] {
            if let Some(after) = val.strip_prefix(quote)
                && let Some(end) = after.find(quote)
            {
                return Some(after[..end].trim().to_owned());
            }
        }
    }
    None
}

fn scan_agent_role_files(codex_home: &Path) -> Vec<ParsedAgentRole> {
    let agents_dir = codex_home.join("agents");
    let Ok(entries) = fs::read_dir(&agents_dir) else {
        return Vec::new();
    };
    let mut roles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let raw = read_bounded_role_toml(&path).unwrap_or_default();
        let model = extract_toml_string_field(&raw, "model").filter(|s| !s.is_empty());
        let effort =
            extract_toml_string_field(&raw, "model_reasoning_effort").filter(|s| !s.is_empty());
        let desc = extract_toml_string_field(&raw, "description").filter(|s| !s.is_empty());
        let instr =
            extract_toml_string_field(&raw, "developer_instructions").filter(|s| !s.is_empty());
        let combined = match (desc, instr) {
            (Some(d), Some(i)) => Some(format!("{d}\n{i}")),
            (Some(d), None) => Some(d),
            (None, Some(i)) => Some(i),
            (None, None) => None,
        };
        let excerpt = combined.map(|s| s.chars().take(ROLE_INSTRUCTIONS_EXCERPT_CHARS).collect());
        roles.push(ParsedAgentRole {
            role: stem.to_owned(),
            model,
            effort,
            excerpt,
        });
    }
    roles.sort_by(|a, b| a.role.cmp(&b.role));
    roles
}
