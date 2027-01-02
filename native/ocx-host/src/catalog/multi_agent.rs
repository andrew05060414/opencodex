//! Strict Codex catalog entry normalization and strict-LAST multi-agent version
//! marker stamping (`src/codex/catalog/parsing.ts`, `src/codex/catalog/catalog-read.ts`).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::catalog::ordered_json::{OrderedJson, OrderedObject};
use crate::catalog::{MULTI_AGENT_ORIGIN_FIELD, MultiAgentMode, MultiAgentModelMode};

pub const CODEX_NATIVE_ALIAS_CATALOG_KIND: &str = "combo-native-alias-v1";
pub const CODEX_CUSTOM_MODEL_CATALOG_KIND: &str = "custom-model-v1";
pub const CODEX_ACCOUNT_BOUND_CATALOG_KIND: &str = "account-selector-v1";
pub const OPENAI_CODEX_PROVIDER_ID: &str = "openai";

const CODEX_INTERNAL_OPENAI_MODELS: &[&str] = &["codex-auto-review"];
const SUPPORTED_NATIVE_OPENAI_SLUGS: &[&str] = &[
    "gpt-5.5",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-daybreak-blue-latest",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.3-astra",
    "gpt-6-astra-minor",
];
const NATIVE_OPENAI_CAPABILITY_METADATA_SLUGS: &[&str] = &[
    "gpt-daybreak-blue-latest",
    "gpt-6-astra-minor",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.3-astra",
];

pub fn trusted_account_bound_native_catalog_slug(entry: &OrderedObject) -> Option<&str> {
    if entry.get_str("opencodex_catalog_kind") != Some(CODEX_ACCOUNT_BOUND_CATALOG_KIND) {
        return None;
    }
    let slug = entry.get_str("slug")?;
    let slash = slug.find('/')?;
    if slash == 0 || slash != slug.rfind('/')? || slash == slug.len() - 1 {
        return None;
    }
    Some(&slug[slash + 1..])
}

fn is_codex_control_plane_model(slug: &str) -> bool {
    CODEX_INTERNAL_OPENAI_MODELS.contains(&slug)
}

pub fn is_supported_native_openai_slug(slug: &str) -> bool {
    SUPPORTED_NATIVE_OPENAI_SLUGS.contains(&slug)
}

fn has_native_openai_capability_metadata(slug: &str) -> bool {
    NATIVE_OPENAI_CAPABILITY_METADATA_SLUGS.contains(&slug)
}

fn default_upstream_native_pin(slug: &str) -> Option<&'static str> {
    match slug {
        "gpt-5.6-luna" => Some("v1"),
        "gpt-5.6-sol"
        | "gpt-5.6-terra"
        | "gpt-daybreak-blue-latest"
        | "gpt-6-astra"
        | "gpt-6-sol"
        | "gpt-6-luna"
        | "gpt-6.1-sol"
        | "gpt-6.1-terra"
        | "gpt-6.2-sol"
        | "gpt-6.2-astra"
        | "gpt-6.3-astra"
        | "gpt-6-astra-minor" => Some("v2"),
        _ => None,
    }
}

fn resolve_upstream_native_pin(options: &MultiAgentModeOptions, slug: &str) -> Option<String> {
    options
        .upstream_native_pins
        .get(slug)
        .cloned()
        .or_else(|| default_upstream_native_pin(slug).map(str::to_owned))
}

/// Options for `apply_multi_agent_mode`, mirroring `MultiAgentModeOptions` in `parsing.ts`.
#[derive(Debug, Clone, Default)]
pub struct MultiAgentModeOptions {
    pub keep_native_chatgpt_on_v1: bool,
    /// Per-slug pristine baseline pins (`Some(pin)` = pinned, `None` = explicitly unpinned).
    pub native_defaults: Option<HashMap<String, Option<String>>>,
    /// Known upstream native pins (used when `native_defaults` is `None` or for native aliases).
    pub upstream_native_pins: HashMap<String, String>,
    /// Slugs whose default `multi_agent_version` must be preserved (e.g. reserve projections).
    pub preserve_default_slugs: HashSet<String>,
    /// Per-model overrides applied after the global mode.
    pub model_modes: BTreeMap<String, MultiAgentModelMode>,
}

fn record_multi_agent_origin(entry: &mut OrderedObject) {
    if entry.contains_key(MULTI_AGENT_ORIGIN_FIELD) {
        return;
    }
    let val = match entry.get_str("multi_agent_version") {
        Some(pin) => OrderedJson::string(pin),
        None => OrderedJson::Null,
    };
    entry.insert(MULTI_AGENT_ORIGIN_FIELD, val);
}

fn take_multi_agent_origin(entry: &mut OrderedObject) -> Option<Option<String>> {
    let raw = entry.remove(MULTI_AGENT_ORIGIN_FIELD)?;
    match raw {
        OrderedJson::String(s) => Some(Some(s)),
        OrderedJson::Null => Some(None),
        _ => None,
    }
}

fn is_native_chatgpt_entry(
    entry: &OrderedObject,
    upstream_native_pins: &HashMap<String, String>,
) -> bool {
    let slug = entry.get_str("slug").unwrap_or("");
    let kind = entry.get_str("opencodex_catalog_kind");
    if kind == Some(CODEX_NATIVE_ALIAS_CATALOG_KIND) {
        return entry.get_bool("use_responses_lite") == Some(true);
    }
    if trusted_account_bound_native_catalog_slug(entry).is_some() {
        return true;
    }
    if kind == Some(CODEX_CUSTOM_MODEL_CATALOG_KIND)
        && entry.get_bool("use_responses_lite") == Some(true)
        && let Some(rest) = slug.strip_prefix(&format!("{OPENAI_CODEX_PROVIDER_ID}/"))
        && (has_native_openai_capability_metadata(rest) || upstream_native_pins.contains_key(rest))
    {
        return true;
    }
    is_codex_control_plane_model(slug)
        || upstream_native_pins.contains_key(slug)
        || is_supported_native_openai_slug(slug)
}

/// Mirrors `slugEquivalenceKey` in `src/providers/slug-codec.ts`:
/// preserves the provider segment before the first `/` and encodes `/` -> `-`
/// only within the model-id segment after the first `/`.
fn slug_equivalence_key(slug: &str) -> (bool, &str, String) {
    match slug.find('/') {
        Some(slash) if slash > 0 => (true, &slug[..slash], slug[slash + 1..].replace('/', "-")),
        _ => (false, "", slug.to_owned()),
    }
}

fn lookup_model_mode(
    model_modes: &BTreeMap<String, MultiAgentModelMode>,
    slug: &str,
) -> Option<MultiAgentModelMode> {
    if let Some(&mode) = model_modes.get(slug) {
        return Some(mode);
    }
    let target = slug_equivalence_key(slug);
    model_modes
        .iter()
        .find(|(k, _)| slug_equivalence_key(k) == target)
        .map(|(_, &mode)| mode)
}

/// Applies subagent / multi-agent version markers across all 4 modes (`default`,
/// `v1`, `v2`, `v2-plaintext`), matching `applyMultiAgentMode` in
/// `src/codex/catalog/parsing.ts`.
///
/// Must run strictly LAST after all filtering, normalization, visibility, and cleanup.
pub fn apply_multi_agent_mode(
    entries: &mut [OrderedObject],
    mode: MultiAgentMode,
    v2_feature_enabled: bool,
    options: &MultiAgentModeOptions,
) {
    apply_global_multi_agent_mode(entries, mode, v2_feature_enabled, options);
    if options.model_modes.is_empty() {
        return;
    }
    for entry in entries.iter_mut() {
        let Some(slug) = entry.get_str("slug").map(ToOwned::to_owned) else {
            continue;
        };
        let Some(model_mode) = lookup_model_mode(&options.model_modes, &slug) else {
            continue;
        };
        record_multi_agent_origin(entry);
        let version = match model_mode {
            MultiAgentModelMode::V1 => "v1",
            MultiAgentModelMode::V2 | MultiAgentModelMode::V2Plaintext => "v2",
        };
        entry.insert("multi_agent_version", OrderedJson::string(version));
    }
}

fn apply_global_multi_agent_mode(
    entries: &mut [OrderedObject],
    mode: MultiAgentMode,
    v2_feature_enabled: bool,
    options: &MultiAgentModeOptions,
) {
    if mode == MultiAgentMode::V2 && options.keep_native_chatgpt_on_v1 {
        for entry in entries.iter_mut() {
            record_multi_agent_origin(entry);
            let version = if is_native_chatgpt_entry(entry, &options.upstream_native_pins) {
                "v1"
            } else {
                "v2"
            };
            entry.insert("multi_agent_version", OrderedJson::string(version));
        }
        return;
    }

    if mode == MultiAgentMode::Default {
        for entry in entries.iter_mut() {
            apply_default_mode_entry(entry, v2_feature_enabled, options);
        }
        return;
    }

    let forced = match mode {
        MultiAgentMode::V1 => "v1",
        MultiAgentMode::V2 | MultiAgentMode::V2Plaintext => "v2",
        MultiAgentMode::Default => unreachable!(),
    };
    for entry in entries.iter_mut() {
        record_multi_agent_origin(entry);
        entry.insert("multi_agent_version", OrderedJson::string(forced));
    }
}

fn apply_default_mode_entry(
    entry: &mut OrderedObject,
    v2_feature_enabled: bool,
    options: &MultiAgentModeOptions,
) {
    let origin = take_multi_agent_origin(entry);
    let slug = entry.get_str("slug").unwrap_or("").to_owned();
    if options.preserve_default_slugs.contains(&slug) {
        match origin {
            Some(Some(pin)) => {
                entry.insert("multi_agent_version", OrderedJson::string(pin));
            }
            Some(None) => {
                entry.remove("multi_agent_version");
            }
            None => {}
        }
        return;
    }
    let kind = entry
        .get_str("opencodex_catalog_kind")
        .map(ToOwned::to_owned);
    let native_alias = kind.as_deref() == Some(CODEX_NATIVE_ALIAS_CATALOG_KIND);
    let routed_native_slug = slug
        .strip_prefix(&format!("{OPENAI_CODEX_PROVIDER_ID}/"))
        .unwrap_or("");
    let codex_forward_alias = kind.as_deref() == Some(CODEX_CUSTOM_MODEL_CATALOG_KIND)
        && entry.get_bool("use_responses_lite") == Some(true)
        && (has_native_openai_capability_metadata(routed_native_slug)
            || options
                .upstream_native_pins
                .contains_key(routed_native_slug));
    let account_bound_slug =
        trusted_account_bound_native_catalog_slug(entry).map(ToOwned::to_owned);
    let lookup_slug = account_bound_slug.as_deref().unwrap_or(slug.as_str());
    let is_native_entry = account_bound_slug.is_some() || !slug.contains('/');

    let has_native_default = !native_alias
        && !codex_forward_alias
        && options
            .native_defaults
            .as_ref()
            .is_some_and(|defs| defs.contains_key(lookup_slug));

    let upstream_pin: Option<String> = if native_alias {
        resolve_upstream_native_pin(options, &slug)
    } else if codex_forward_alias {
        resolve_upstream_native_pin(options, routed_native_slug)
    } else if has_native_default {
        options
            .native_defaults
            .as_ref()
            .and_then(|defs| defs.get(lookup_slug))
            .and_then(Clone::clone)
    } else if options.native_defaults.is_none() {
        resolve_upstream_native_pin(options, lookup_slug)
    } else {
        None
    };

    if let Some(pin) = upstream_pin {
        entry.insert("multi_agent_version", OrderedJson::string(pin));
    } else if options.native_defaults.is_some()
        && !native_alias
        && !codex_forward_alias
        && is_native_entry
        && !has_native_default
        && entry.get_str("multi_agent_version").is_some()
    {
        match origin {
            None => {}
            Some(Some(pin)) => {
                entry.insert("multi_agent_version", OrderedJson::string(pin));
            }
            Some(None) => {
                if v2_feature_enabled {
                    entry.insert("multi_agent_version", OrderedJson::string("v2"));
                } else {
                    entry.remove("multi_agent_version");
                }
            }
        }
    } else if v2_feature_enabled {
        entry.insert("multi_agent_version", OrderedJson::string("v2"));
    } else {
        entry.remove("multi_agent_version");
    }
}

/// Ensures strict Codex catalog fields (`ensureStrictCatalogFields` in `catalog-read.ts`).
pub fn ensure_strict_catalog_fields(entry: &mut OrderedObject, is_routed: bool) {
    if is_routed {
        entry.remove("opencodex_native_compaction");
        if entry.get_str("shell_type").is_none_or(str::is_empty) {
            entry.insert("shell_type", OrderedJson::string("unified_exec"));
        }
        if entry.get_str("base_instructions").is_none_or(str::is_empty) {
            entry.insert(
                "base_instructions",
                OrderedJson::string(
                    crate::catalog::entry_derive::DEFAULT_FALLBACK_BASE_INSTRUCTIONS,
                ),
            );
        }
        if entry.get_array("supported_reasoning_levels").is_none() {
            crate::catalog::entry_derive::apply_reasoning_levels(entry, None, None, false);
        }
    }
    if matches!(
        entry.get_str("shell_type"),
        Some("default" | "local" | "shell_command")
    ) {
        entry.insert("shell_type", OrderedJson::string("unified_exec"));
    }
    set_default_bool(entry, "node_repl_disabled", false);
    set_default_bool(entry, "node_repl_auto_review_required", false);
    set_default_bool(entry, "include_plugin_usage_instructions", false);
    set_default_bool(entry, "include_apps_usage_instructions", true);
    set_default_bool(entry, "supports_reasoning_summaries", false);
    set_default_str(entry, "default_reasoning_summary", "none");
    set_default_bool(entry, "support_verbosity", true);
    if entry.get_bool("support_verbosity") == Some(false) {
        entry.remove("default_verbosity");
    } else {
        set_default_str(entry, "default_verbosity", "low");
    }
    set_default_str(entry, "apply_patch_tool_type", "freeform");
    if entry.get_object("truncation_policy").is_none() {
        let mut policy = OrderedObject::new();
        policy.insert("mode", OrderedJson::string("tokens"));
        policy.insert("limit", OrderedJson::u64(10_000));
        entry.insert("truncation_policy", OrderedJson::Object(policy));
    }
    set_default_bool(entry, "supports_parallel_tool_calls", true);
    set_default_bool(entry, "supports_image_detail_original", false);
    if entry.get_array("experimental_supported_tools").is_none() {
        entry.insert(
            "experimental_supported_tools",
            OrderedJson::Array(Vec::new()),
        );
    }
    let sanitized_modalities: Vec<OrderedJson> = entry
        .get_array("input_modalities")
        .map(|arr| {
            arr.iter()
                .filter_map(OrderedJson::as_str)
                .filter(|m| matches!(*m, "text" | "image" | "audio"))
                .map(OrderedJson::string)
                .collect()
        })
        .unwrap_or_default();
    entry.insert(
        "input_modalities",
        OrderedJson::Array(if sanitized_modalities.is_empty() {
            vec![OrderedJson::string("text")]
        } else {
            sanitized_modalities
        }),
    );

    let ctx = entry
        .get_u64("context_window")
        .filter(|&v| v > 0)
        .unwrap_or(128_000);
    entry.insert("context_window", OrderedJson::u64(ctx));
    let is_non_native = entry.get_str("slug").is_some_and(|s| s.contains('/'))
        && trusted_account_bound_native_catalog_slug(entry).is_none();
    let existing_max = entry.get_u64("max_context_window").unwrap_or(0);
    if existing_max == 0 || ((is_routed || is_non_native) && existing_max > ctx) {
        entry.insert("max_context_window", OrderedJson::u64(ctx));
    }
    if entry.get_u64("effective_context_window_percent").is_none() {
        entry.insert("effective_context_window_percent", OrderedJson::u64(95));
    }
    if entry.get_str("comp_hash").is_none() {
        entry.insert("comp_hash", OrderedJson::Null);
    }
    if is_routed {
        entry.insert("supported_in_api", OrderedJson::Bool(true));
        entry.remove("available_access_programs");
        entry.remove("available_in_plans");
        entry.remove("minimal_client_version");
        entry.remove("availability_nux");
        entry.remove("upgrade");
    }
    if entry.get_u64("auto_compact_token_limit").is_none() {
        entry.insert(
            "auto_compact_token_limit",
            OrderedJson::u64(((ctx as f64) * 0.9).floor() as u64),
        );
    }
}

/// Normalizes a routed entry before multi-agent stamping (`normalizeRoutedCatalogEntry`).
pub fn normalize_routed_catalog_entry(entry: &mut OrderedObject, parallel_tool_calls: bool) {
    for key in [
        "model_messages",
        "tool_mode",
        "multi_agent_version",
        "multi_agent_reasoning_effort",
        "use_responses_lite",
        "supports_reasoning_effort_updates",
        "supports_websockets",
        "supports_experimental_context",
        "additional_speed_tiers",
        "service_tier",
        "service_tiers",
        "default_service_tier",
        "supports_reasoning_summaries",
    ] {
        entry.remove(key);
    }
    let is_cursor = entry
        .get_str("slug")
        .is_some_and(|s| s.starts_with("cursor/"));
    if is_cursor {
        entry.remove("web_search_tool_type");
    } else {
        entry.insert(
            "web_search_tool_type",
            OrderedJson::string("text_and_image"),
        );
    }
    entry.insert("supports_search_tool", OrderedJson::Bool(true));
    entry.insert(
        "supports_parallel_tool_calls",
        OrderedJson::Bool(is_cursor || parallel_tool_calls),
    );
    entry.insert("tool_mode", OrderedJson::string("code_mode_only"));
    ensure_strict_catalog_fields(entry, true);
}

fn set_default_bool(entry: &mut OrderedObject, key: &str, default: bool) {
    if entry.get_bool(key).is_none() {
        entry.insert(key, OrderedJson::Bool(default));
    }
}

fn set_default_str(entry: &mut OrderedObject, key: &str, default: &str) {
    if entry.get_str(key).is_none() {
        entry.insert(key, OrderedJson::string(default));
    }
}
