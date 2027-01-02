//! Routed Codex catalog entry derivation, template inheritance, reasoning-level
//! normalization, and OpenCodex authorship detection
//! (`src/codex/catalog/derive-entry.ts`, `src/codex/catalog/ownership.ts`,
//! `src/codex/catalog/native-instructions.ts`, `src/codex/catalog/effort.ts`).

use std::collections::{HashMap, HashSet};

use crate::catalog::CatalogModel;
use crate::catalog::multi_agent::{
    CODEX_NATIVE_ALIAS_CATALOG_KIND, is_supported_native_openai_slug,
    normalize_routed_catalog_entry, trusted_account_bound_native_catalog_slug,
};
use crate::catalog::ordered_json::{OrderedJson, OrderedObject};

pub const ROUTED_DESCRIPTION_PREFIX: &str = "Routed via opencodex → ";
pub const ROUTED_ORIGIN_FIELD: &str = "opencodex_routed_origin";
pub const COMBO_ROUTED_ORIGIN: &str = "combo-v1";
pub const COMBO_NAMESPACE: &str = "combo";
pub const NATIVE_INHERITANCE_TEMPLATE_FIELD: &str = "opencodex_native_inheritance_template";
pub const DEFAULT_FALLBACK_BASE_INSTRUCTIONS: &str = "You are a helpful coding assistant.";
pub const NEUTRAL_IDENTITY_LINE: &str =
    "You are a coding agent. Do not claim to be GPT-5 or to be made by OpenAI.";

const CODEX_REASONING_LEVELS: &[(&str, &str)] = &[
    ("low", "Fast responses with lighter reasoning"),
    (
        "medium",
        "Balances speed and reasoning depth for everyday tasks",
    ),
    ("high", "Greater reasoning depth for complex problems"),
    ("xhigh", "Extra high reasoning depth for complex problems"),
    ("max", "Maximum reasoning depth for the hardest problems"),
    ("ultra", "Maximum reasoning with automatic task delegation"),
];

/// True when the row carries OpenCodex's routed authorship marker or legacy generated description
/// (`hasOcxRoutedAuthorship` in `src/codex/catalog/ownership.ts`).
pub fn has_ocx_routed_authorship(entry: &OrderedObject) -> bool {
    entry.get_str(ROUTED_ORIGIN_FIELD) == Some(COMBO_ROUTED_ORIGIN)
        || entry
            .get_str("description")
            .is_some_and(|desc| desc.starts_with(ROUTED_DESCRIPTION_PREFIX))
}

/// True when an existing catalog row was authored by OpenCodex routing
/// (`isOcxAuthoredRoutedEntry` in `src/codex/catalog/build-entries.ts`).
pub fn is_ocx_authored_routed_entry(entry: &OrderedObject) -> bool {
    if entry.get_str("opencodex_catalog_kind") == Some(CODEX_NATIVE_ALIAS_CATALOG_KIND) {
        return true;
    }
    entry.get_str("slug").is_some_and(|slug| slug.contains('/')) && has_ocx_routed_authorship(entry)
}

/// True when an existing catalog row counts as an OpenCodex-owned routed row for
/// unbacked-removal guards and pristine backup checks (`routedNamespace` in `routed-removal.ts`).
pub fn is_ocx_counted_routed_entry(entry: &OrderedObject) -> bool {
    if entry.get_str("slug").is_none() {
        return false;
    }
    if trusted_account_bound_native_catalog_slug(entry).is_some() {
        return false;
    }
    if entry.get_str("opencodex_catalog_kind") == Some(CODEX_NATIVE_ALIAS_CATALOG_KIND) {
        return true;
    }
    if entry.get_str("owned_by") == Some(COMBO_NAMESPACE) && has_ocx_routed_authorship(entry) {
        return true;
    }
    is_ocx_authored_routed_entry(entry)
}

/// Returns `base_instructions` or falls back to `model_messages.instructions_template`
/// (`withDerivedBaseInstructions` in `src/codex/catalog/native-instructions.ts`).
pub fn derived_base_instructions(entry: &OrderedObject) -> Option<String> {
    if let Some(base) = entry.get_str("base_instructions").filter(|s| !s.is_empty()) {
        return Some(base.to_owned());
    }
    entry
        .get_object("model_messages")
        .and_then(|msgs| msgs.get_str("instructions_template"))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn is_supported_native_template(entry: &OrderedObject) -> bool {
    let Some(slug) = entry.get_str("slug") else {
        return false;
    };
    !slug.contains('/')
        && is_supported_native_openai_slug(slug)
        && derived_base_instructions(entry).is_some()
        && entry.get_str("opencodex_catalog_kind") != Some(CODEX_NATIVE_ALIAS_CATALOG_KIND)
        && entry.get_str("owned_by") != Some(COMBO_NAMESPACE)
        && !has_ocx_routed_authorship(entry)
}

/// Selects a valid supported native template from the retained template root field or
/// existing catalog entries (`findSupportedNativeTemplate` in `native-template.ts`).
pub fn find_supported_native_template<'a>(
    root: &'a OrderedObject,
    existing_models: &'a [OrderedObject],
) -> Option<&'a OrderedObject> {
    if let Some(retained) = root.get_object(NATIVE_INHERITANCE_TEMPLATE_FIELD)
        && is_supported_native_template(retained)
    {
        return Some(retained);
    }
    existing_models
        .iter()
        .find(|row| is_supported_native_template(row))
}

/// Replaces Codex's hardcoded GPT identity sentences with the proxy-neutral identity line
/// (`neutralizeIdentity` in `src/adapters/identity.ts`).
pub fn neutralize_identity(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    while cursor < bytes.len() {
        let rest = &text[cursor..];
        let prefix_len = if rest.starts_with("You are Codex, a coding agent based on GPT-") {
            Some("You are Codex, a coding agent based on GPT-".len())
        } else if rest.starts_with("You are Codex, an agent based on GPT-") {
            Some("You are Codex, an agent based on GPT-".len())
        } else {
            None
        };
        if let Some(plen) = prefix_len
            && let Some(ver_end) = match_gpt_version_period(&rest[plen..])
        {
            out.push_str(NEUTRAL_IDENTITY_LINE);
            cursor += plen + ver_end;
            continue;
        }
        let ch = rest.chars().next().expect("cursor within bounds");
        out.push(ch);
        cursor += ch.len_utf8();
    }
    out
}

fn match_gpt_version_period(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    let mut i = 0usize;
    let mut saw_digit = false;
    while i < b.len() && b[i].is_ascii_digit() {
        saw_digit = true;
        i += 1;
    }
    if !saw_digit {
        return None;
    }
    loop {
        if i >= b.len() || b[i] != b'.' {
            return None;
        }
        let next = i + 1;
        if next < b.len() && b[next].is_ascii_digit() {
            i = next;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        return Some(next);
    }
}

fn canonical_reasoning_description(effort: &str) -> Option<&'static str> {
    CODEX_REASONING_LEVELS
        .iter()
        .find(|(e, _)| *e == effort)
        .map(|(_, desc)| *desc)
}

fn canonicalize_reasoning_efforts(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for sentinel in ["none", "minimal"] {
        if values.iter().any(|v| v == sentinel) && seen.insert(sentinel.to_owned()) {
            out.push(sentinel.to_owned());
        }
    }
    for (known, _) in CODEX_REASONING_LEVELS {
        if values.iter().any(|v| v == known) && seen.insert((*known).to_owned()) {
            out.push((*known).to_owned());
        }
    }
    for raw in values {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Populates `supported_reasoning_levels` and `default_reasoning_level` matching
/// `applyReasoningLevels` in `src/codex/catalog/effort.ts`.
pub fn apply_reasoning_levels(
    entry: &mut OrderedObject,
    efforts_override: Option<&[String]>,
    default_override: Option<&str>,
    preserve_exact: bool,
) {
    let mut efforts = match efforts_override {
        Some(list) => canonicalize_reasoning_efforts(list),
        None => CODEX_REASONING_LEVELS
            .iter()
            .map(|(effort, _)| (*effort).to_owned())
            .collect(),
    };
    if !preserve_exact
        && !efforts.is_empty()
        && efforts.iter().any(|e| e != "none" && e != "minimal")
    {
        let mut expanded = efforts.clone();
        if !expanded.iter().any(|e| e == "max") {
            expanded.push("max".to_owned());
        }
        if !expanded.iter().any(|e| e == "ultra") {
            expanded.push("ultra".to_owned());
        }
        efforts = canonicalize_reasoning_efforts(&expanded);
    }

    let existing_by_effort: HashMap<String, OrderedObject> = entry
        .get_array("supported_reasoning_levels")
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let obj = v.as_object()?;
                    let effort = obj.get_str("effort")?.to_owned();
                    Some((effort, obj.clone()))
                })
                .collect()
        })
        .unwrap_or_default();

    let level_rows: Vec<OrderedJson> = efforts
        .iter()
        .map(|effort| {
            if let Some(native) = existing_by_effort.get(effort) {
                return OrderedJson::Object(native.clone());
            }
            let mut row = OrderedObject::new();
            row.insert("effort", OrderedJson::string(effort));
            let desc = canonical_reasoning_description(effort)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{effort} reasoning"));
            row.insert("description", OrderedJson::string(desc));
            OrderedJson::Object(row)
        })
        .collect();
    entry.insert("supported_reasoning_levels", OrderedJson::Array(level_rows));

    if efforts.is_empty() {
        entry.remove("default_reasoning_level");
        return;
    }
    let default_effort = default_override
        .filter(|d| efforts.iter().any(|e| e == d))
        .map(ToOwned::to_owned)
        .or_else(|| {
            efforts
                .iter()
                .find(|e| e.as_str() == "medium")
                .or_else(|| efforts.iter().find(|e| e.as_str() == "high"))
                .or_else(|| {
                    efforts
                        .iter()
                        .find(|e| e.as_str() != "none" && e.as_str() != "minimal")
                })
                .or_else(|| efforts.first())
                .cloned()
        });
    if let Some(default_effort) = default_effort {
        entry.insert(
            "default_reasoning_level",
            OrderedJson::string(default_effort),
        );
    }
}

fn apply_routed_description(entry: &mut OrderedObject, model: &CatalogModel) {
    let generated = format!(
        "{ROUTED_DESCRIPTION_PREFIX}{} ({}).",
        model.provider,
        model.owned_by.as_deref().unwrap_or(&model.provider)
    );
    let combo_override = if model.provider == COMBO_NAMESPACE {
        model
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    if let Some(override_desc) = combo_override {
        entry.insert("description", OrderedJson::string(override_desc));
        entry.insert(
            ROUTED_ORIGIN_FIELD,
            OrderedJson::string(COMBO_ROUTED_ORIGIN),
        );
    } else {
        entry.insert("description", OrderedJson::string(generated));
        entry.remove(ROUTED_ORIGIN_FIELD);
    }
}

/// Derives a complete Codex catalog entry for a routed model from a valid native template
/// or the complete fallback shape (`deriveEntry` in `src/codex/catalog/derive-entry.ts`),
/// guaranteeing `shell_type`, `base_instructions`, and `supported_reasoning_levels` are
/// populated before normalization.
pub fn derive_routed_catalog_entry(
    template: Option<&OrderedObject>,
    model: &CatalogModel,
) -> OrderedObject {
    let slug = model.catalog_slug();
    let display_name = model
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&slug);

    let mut entry = if let Some(tpl) = template {
        let mut cloned = tpl.clone();
        let instructions = derived_base_instructions(&cloned)
            .map(|s| neutralize_identity(&s))
            .unwrap_or_else(|| DEFAULT_FALLBACK_BASE_INSTRUCTIONS.to_owned());
        for key in [
            "opencodex_native_display_name",
            "opencodex_native_compaction",
            "opencodex_spawn_priority",
            "opencodex_native_source_priority",
            "context_window",
            "max_context_window",
            "auto_compact_token_limit",
            "comp_hash",
            "availability_nux",
        ] {
            cloned.remove(key);
        }
        cloned.insert("slug", OrderedJson::string(&slug));
        cloned.insert("display_name", OrderedJson::string(display_name));
        apply_routed_description(&mut cloned, model);
        if cloned.get_str("shell_type").is_none_or(str::is_empty) {
            cloned.insert("shell_type", OrderedJson::string("unified_exec"));
        }
        cloned.insert("visibility", OrderedJson::string("list"));
        cloned.insert("priority", OrderedJson::u64(10));
        cloned.insert("base_instructions", OrderedJson::string(instructions));
        cloned
    } else {
        let mut fallback = OrderedObject::new();
        fallback.insert("slug", OrderedJson::string(&slug));
        fallback.insert("display_name", OrderedJson::string(display_name));
        apply_routed_description(&mut fallback, model);
        fallback.insert("shell_type", OrderedJson::string("unified_exec"));
        fallback.insert("visibility", OrderedJson::string("list"));
        fallback.insert("supported_in_api", OrderedJson::Bool(true));
        fallback.insert("priority", OrderedJson::u64(10));
        fallback.insert(
            "base_instructions",
            OrderedJson::string(DEFAULT_FALLBACK_BASE_INSTRUCTIONS),
        );
        fallback
    };

    entry.insert(
        "owned_by",
        OrderedJson::string(model.owned_by.as_deref().unwrap_or(&model.provider)),
    );
    apply_reasoning_levels(
        &mut entry,
        model.reasoning_efforts.as_deref(),
        model.default_reasoning_effort.as_deref(),
        model.provider == "opencode-go",
    );
    if let Some(ctx) = model.context_window.filter(|&v| v > 0) {
        entry.insert("context_window", OrderedJson::u64(ctx));
        entry.insert("max_context_window", OrderedJson::u64(ctx));
    }
    if let Some(limit) = model.auto_compact_token_limit.filter(|&v| v > 0) {
        entry.insert("auto_compact_token_limit", OrderedJson::u64(limit));
    }
    if let Some(modalities) = &model.input_modalities
        && !modalities.is_empty()
    {
        entry.insert(
            "input_modalities",
            OrderedJson::Array(modalities.iter().map(OrderedJson::string).collect()),
        );
    }

    normalize_routed_catalog_entry(&mut entry, model.parallel_tool_calls.unwrap_or(false));
    if let Some(summaries) = model.supports_reasoning_summaries {
        entry.insert("supports_reasoning_summaries", OrderedJson::Bool(summaries));
    }
    entry
}
