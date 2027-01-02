//! P15-34: Pure Layer-2 Anthropic Messages wire adapter covering all 4 Group F1 key rows
//! (`anthropic-apikey`, `umans`, `xiaomi`, `cloudflare-ai-gateway`).
//! Mirrors `src/adapters/anthropic.ts`, `anthropic-wire.ts`, `anthropic-model-contract.ts`,
//! `anthropic-image-guard.ts`, and `src/adapters/anthropic/cache-retention.ts`.

pub mod cache;
pub mod contract;
pub mod images;
pub mod messages;
pub mod schema;
pub mod stream;
pub mod usage;

use ocx_wire::ir::request::{AllowedToolsMode, TextFormatType, TierDecision};
use ocx_wire::{JsonDoc, JsonObject, JsonValue, ParsedRequest, ToolChoice};
use url::Url;

use crate::definition::{ProviderConfig, ProviderRegistryEntry};
use crate::ordered_map::OrderedMap;
use crate::quirks::destination::StreamTerminationPolicy;
use crate::quirks::reasoning::REASONING_EFFORT_OMIT_SENTINEL;
use crate::resolve_merge::{legacy_model_value, model_in_list};
use crate::resolve_reasoning::reasoning_capabilities_from_config;
use crate::transport::compression::CompressionDecision;
use crate::wire::{
    Auth401RetryPolicy, WireError, WireRequestMetadata, WireRequestPlan,
    find_unresolved_placeholder, merge_headers_case_insensitive,
};

pub use cache::{
    AnthropicCacheRetention, CacheControl, MAX_CACHE_BREAKPOINTS, apply_anthropic_prompt_caching,
    count_explicit_breakpoints, enforce_cache_control_limit, is_first_party_anthropic,
    normalize_ttl_ordering, resolve_cache_control, uses_native_anthropic_endpoint,
};
pub use contract::{
    ClaudeFamily, ClaudeFamilyVersion, adaptive_effort, claude_family_version,
    defaults_to_progress_updates, maps_reasoning_none_to_low_effort, reasoning_budget_for_effort,
    rejects_combined_sampling, rejects_forced_tool_choice, rejects_sampling_parameters,
    supports_explicit_thinking_disable, uses_adaptive_thinking, uses_between_tools_floor,
};
pub use images::{
    ABSOLUTE_MAX_DIMENSION, ImageConstraintViolation, ImageFormat, ImageMetadata,
    MANY_IMAGE_MAX_DIMENSION, MANY_IMAGE_THRESHOLD, MAX_IMAGE_BASE64_LENGTH,
    MAX_IMAGES_PER_REQUEST, STABLE_IMAGE_EVICTION_BLOCK, TOTAL_IMAGE_BASE64_BUDGET,
    enforce_anthropic_image_limits, sniff_image_base64, sniff_image_bytes,
    validate_anthropic_image,
};
pub use messages::{
    COMPAT_TOOL_PREFIX, from_wire_tool_name, is_likely_real_anthropic_thinking_signature,
    messages_to_anthropic_format, to_wire_tool_name,
};
pub use schema::{normalize_anthropic_input_schema, tools_to_anthropic_format};
pub use stream::{AnthropicStreamDecoder, decode_anthropic_response};
pub use usage::{PendingAnthropicUsage, usage_from_anthropic};

pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";
pub const ANTHROPIC_SDK_USER_AGENT: &str = "@anthropic-ai/sdk/0.128.0";
pub const ANTHROPIC_FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
pub const ANTHROPIC_PROGRESS_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";

pub const DEFAULT_MAX_TOKENS: u64 = 8192;
pub const REASONING_MAX_TOKENS_CEILING: u64 = 32_000;
pub const ADAPTIVE_THINKING_CEILING: u64 = 40_192;
pub const MIN_THINKING_BUDGET: u64 = 1024;
pub const OUTPUT_HEADROOM: u64 = 8192;
pub const OUTPUT_FLOOR: u64 = 4096;

#[derive(Debug, Default)]
pub struct AnthropicWireOptions<'a> {
    pub provider_name: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub registry_entry: Option<&'a ProviderRegistryEntry>,
    pub cache_retention: Option<AnthropicCacheRetention>,
    pub stable_image_history: bool,
    pub anthropic_eof_tolerance: bool,
    pub extra_betas: &'a [&'a str],
}

fn strip_trailing_ci<'a>(s: &'a str, suffix: &str) -> &'a str {
    let Some(start) = s.len().checked_sub(suffix.len()) else {
        return s;
    };
    // `suffix` is ASCII, so an ASCII case-insensitive match guarantees `start` is a UTF-8 boundary.
    if s.as_bytes()[start..].eq_ignore_ascii_case(suffix.as_bytes()) {
        &s[..start]
    } else {
        s
    }
}

/// Normalizes an Anthropic baseUrl to `{root}/v1/messages`, preserving mid-path `/v1/` segments
/// (e.g. `cloudflare-ai-gateway`) and `/anthropic` prefixes (`xiaomi`), while failing closed on
/// malformed URLs or unresolved `{placeholder}` segments.
pub fn resolve_anthropic_messages_url(base_url: &str) -> Result<String, WireError> {
    let trimmed = base_url.trim();
    if let Some(p) = find_unresolved_placeholder(trimmed) {
        return Err(WireError::unresolved_placeholder(format!(
            "anthropic baseUrl contains unresolved {p}"
        )));
    }
    Url::parse(trimmed).map_err(|_| {
        WireError::invalid_base_url(format!(
            "anthropic provider has malformed baseUrl: {base_url}"
        ))
    })?;
    let no_slash = trimmed.trim_end_matches('/');
    let without_messages = strip_trailing_ci(no_slash, "/v1/messages").trim_end_matches('/');
    let without_v1 = strip_trailing_ci(without_messages, "/v1").trim_end_matches('/');
    let url = format!("{without_v1}/v1/messages");
    if let Some(p) = find_unresolved_placeholder(&url) {
        return Err(WireError::unresolved_placeholder(format!(
            "anthropic baseUrl contains unresolved {p}"
        )));
    }
    Ok(url)
}

fn merge_anthropic_betas(existing: Option<&str>, additions: &[&str]) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut push_token = |raw: &str| {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !tokens.iter().any(|t| t.eq_ignore_ascii_case(trimmed)) {
                tokens.push(trimmed.to_owned());
            }
        }
    };
    if let Some(cur) = existing {
        push_token(cur);
    }
    for &extra in additions {
        push_token(extra);
    }
    (!tokens.is_empty()).then(|| tokens.join(","))
}

fn default_reasoning_effort<'a>(provider: &'a ProviderConfig, model_id: &str) -> Option<&'a str> {
    let raw =
        legacy_model_value(provider.model_default_reasoning_efforts.as_ref(), model_id)?.trim();
    if raw.is_empty() || raw == REASONING_EFFORT_OMIT_SENTINEL {
        None
    } else {
        Some(raw)
    }
}

/// Builds a pure Anthropic Messages `WireRequestPlan` covering all 4 Group F1 key rows
/// (`anthropic-apikey`, `umans`, `xiaomi`, `cloudflare-ai-gateway`).
pub fn build_anthropic_request(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    opts: &AnthropicWireOptions<'_>,
) -> Result<WireRequestPlan, WireError> {
    let api_key = opts
        .api_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            WireError::missing_credential(
                "anthropic provider requires a non-empty apiKey (authMode: key)",
            )
        })?;

    let url = resolve_anthropic_messages_url(&provider.base_url)?;
    let native_endpoint = uses_native_anthropic_endpoint(&provider.base_url)?;

    let mut converted = messages_to_anthropic_format(parsed, provider);
    enforce_anthropic_image_limits(&mut converted.messages, opts.stable_image_history);
    let tools = tools_to_anthropic_format(parsed, provider)?;

    let configured_max_out =
        legacy_model_value(provider.model_max_output_tokens.as_ref(), &parsed.model_id)
            .copied()
            .or(provider.default_max_output_tokens)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64);
    let omitted_max_tokens = configured_max_out.unwrap_or(DEFAULT_MAX_TOKENS);

    let mut root = JsonObject::new();
    root.set("model", JsonValue::from(parsed.model_id.as_str()));
    root.set("messages", JsonValue::Array(converted.messages));
    root.set("stream", JsonValue::Bool(parsed.stream));
    root.set(
        "max_tokens",
        JsonValue::from(
            parsed
                .options
                .max_output_tokens
                .unwrap_or(omitted_max_tokens),
        ),
    );

    let uncached_system_tail = converted.system.len() > 1
        && parsed
            .facts()
            .ingress
            .anthropic_system_cache_prefix
            .is_some();
    if !converted.system.is_empty() {
        let sys_blocks: Vec<JsonValue> = converted
            .system
            .iter()
            .map(|text| {
                let mut b = JsonObject::new();
                b.set("type", JsonValue::from("text"));
                b.set("text", JsonValue::from(text.as_str()));
                JsonValue::Object(b)
            })
            .collect();
        root.set("system", JsonValue::Array(sys_blocks));
    }
    if let Some(ref tool_list) = tools {
        root.set("tools", JsonValue::Array(tool_list.clone()));
    }
    if let Some(temp) = parsed.options.temperature {
        root.set("temperature", JsonValue::Number(temp));
    }
    if let Some(top_p) = parsed.options.top_p {
        root.set("top_p", JsonValue::Number(top_p));
    }
    if !parsed.options.stop_sequences.is_empty() {
        root.set(
            "stop_sequences",
            JsonValue::Array(
                parsed
                    .options
                    .stop_sequences
                    .iter()
                    .map(|s| JsonValue::from(s.as_str()))
                    .collect(),
            ),
        );
    }

    let progress_updates = apply_thinking_and_sampling(
        &mut root,
        parsed,
        provider,
        native_endpoint,
        configured_max_out,
        omitted_max_tokens,
    );

    if let Some(ref fmt) = parsed.options.text_format
        && fmt.format_type == TextFormatType::JsonSchema
        && let Some(ref schema) = fmt.schema
    {
        let mut format_obj = JsonObject::new();
        format_obj.set("type", JsonValue::from("json_schema"));
        format_obj.set("schema", JsonValue::Object(schema.clone()));
        let mut oc = root
            .get("output_config")
            .and_then(JsonValue::as_object)
            .cloned()
            .unwrap_or_default();
        oc.set("format", JsonValue::Object(format_obj));
        root.set("output_config", JsonValue::Object(oc));
    }

    apply_anthropic_tool_choice(&mut root, parsed, provider, tools.is_some());

    let mut beta_tokens: Vec<&str> = opts.extra_betas.to_vec();
    let mut outbound_service_tier: Option<String> = None;
    if let Some(TierDecision::Set(ref val)) = parsed.options.tier_decision
        && let Some(fw) = provider.fast_wire.as_ref().and_then(JsonValue::as_object)
        && fw.get("kind").and_then(JsonValue::as_str) == Some("anthropic-speed")
        && fw
            .get("canonicalToWire")
            .and_then(JsonValue::as_object)
            .and_then(|m| m.get("priority"))
            .and_then(JsonValue::as_str)
            == Some(val.as_str())
    {
        root.set("speed", JsonValue::from(val.as_str()));
        outbound_service_tier = Some(val.clone());
        beta_tokens.push(ANTHROPIC_FAST_MODE_BETA);
    }
    if progress_updates {
        beta_tokens.push(ANTHROPIC_PROGRESS_UPDATES_BETA);
    }

    let mut doc = JsonDoc::from_value(JsonValue::Object(root));
    let anthropic_cache_breakpoints =
        if let Some(cc) = resolve_cache_control(opts.cache_retention, &provider.base_url) {
            apply_anthropic_prompt_caching(&mut doc, cc, native_endpoint, uncached_system_tail)
        } else {
            0
        };

    let mut headers = OrderedMap::new();
    headers.insert("Content-Type", "application/json".to_owned());
    headers.insert("anthropic-version", ANTHROPIC_API_VERSION.to_owned());
    headers.insert(
        "Accept",
        if parsed.stream {
            "text/event-stream".to_owned()
        } else {
            "application/json".to_owned()
        },
    );
    headers.insert("User-Agent", ANTHROPIC_SDK_USER_AGENT.to_owned());
    if provider.api_key_transport.as_deref() == Some("bearer") {
        headers.insert("Authorization", format!("Bearer {api_key}"));
    } else {
        headers.insert("x-api-key", api_key.to_owned());
    }

    let mut operator_beta: Option<String> = None;
    if let Some(ref prov_headers) = provider.headers {
        for (k, v) in prov_headers.iter() {
            if k.eq_ignore_ascii_case("anthropic-beta") {
                operator_beta = Some(v.clone());
            }
        }
        merge_headers_case_insensitive(&mut headers, prov_headers, Some("anthropic-beta"));
    }
    if let Some(merged_betas) = merge_anthropic_betas(operator_beta.as_deref(), &beta_tokens) {
        headers.insert("anthropic-beta", merged_betas);
    }

    let body_json = doc.to_json_string();
    Ok(WireRequestPlan {
        url,
        method: "POST",
        headers,
        body: doc,
        body_json,
        compression: CompressionDecision::None,
        auth_retry_401: Auth401RetryPolicy::None,
        termination: if opts.anthropic_eof_tolerance {
            StreamTerminationPolicy::OpenAiChatEofTolerant
        } else {
            StreamTerminationPolicy::StrictOpenAiChat
        },
        metadata: WireRequestMetadata {
            outbound_model_id: Some(parsed.model_id.clone()),
            outbound_service_tier,
            progress_updates,
            anthropic_cache_breakpoints,
            ..WireRequestMetadata::default()
        },
    })
}

fn apply_thinking_and_sampling(
    root: &mut JsonObject,
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    native_endpoint: bool,
    configured_max_out: Option<u64>,
    omitted_max_tokens: u64,
) -> bool {
    let caps = reasoning_capabilities_from_config(provider, &parsed.model_id, None);
    let reasoning_unsupported =
        model_in_list(provider.no_reasoning_models.as_deref(), &parsed.model_id)
            || caps.supports_reasoning == Some(false)
            || (caps.supports_thinking_toggle == Some(false)
                && caps.supports_reasoning_effort == Some(false));
    let toggle_wire = model_in_list(provider.thinking_toggle_models.as_deref(), &parsed.model_id);
    let family = claude_family_version(&parsed.model_id);
    let native_thinking_contract = uses_adaptive_thinking(&parsed.model_id)
        || family.is_some_and(|v| {
            matches!(
                v.family,
                ClaudeFamily::Haiku | ClaudeFamily::Sonnet | ClaudeFamily::Opus
            )
        });

    let thinking_enabled = if toggle_wire {
        parsed
            .options
            .thinking_enabled
            .or(match parsed.options.reasoning.as_deref() {
                Some("none" | "disabled") => Some(false),
                Some(_) => Some(true),
                None => caps.default_thinking_enabled,
            })
    } else {
        None
    };

    let requested_reasoning = parsed
        .options
        .reasoning
        .as_deref()
        .or_else(|| default_reasoning_effort(provider, &parsed.model_id));
    let effective_reasoning: Option<&str> =
        if native_thinking_contract && let Some(en) = thinking_enabled {
            if en {
                Some(
                    requested_reasoning
                        .filter(|&r| r != "none")
                        .unwrap_or("high"),
                )
            } else {
                Some("none")
            }
        } else {
            requested_reasoning
        };

    let mut thinking_active = false;
    if !reasoning_unsupported {
        if let Some(en) = thinking_enabled
            && !native_thinking_contract
        {
            let mut t = JsonObject::new();
            t.set(
                "type",
                JsonValue::from(if en { "enabled" } else { "disabled" }),
            );
            root.set("thinking", JsonValue::Object(t));
            thinking_active = en;
        } else if (thinking_enabled.is_none() || native_thinking_contract)
            && effective_reasoning == Some("none")
        {
            if supports_explicit_thinking_disable(&parsed.model_id) {
                let mut t = JsonObject::new();
                t.set("type", JsonValue::from("disabled"));
                root.set("thinking", JsonValue::Object(t));
            } else if uses_between_tools_floor(&parsed.model_id) {
                let mut t = JsonObject::new();
                t.set("type", JsonValue::from("between_tools"));
                root.set("thinking", JsonValue::Object(t));
                root.remove("temperature");
                root.remove("top_p");
            } else if maps_reasoning_none_to_low_effort(&parsed.model_id) {
                let mut oc = JsonObject::new();
                oc.set("effort", JsonValue::from("low"));
                root.set("output_config", JsonValue::Object(oc));
            }
        } else if thinking_enabled != Some(false)
            && (thinking_enabled.is_none()
                || caps.supports_reasoning_effort == Some(true)
                || native_thinking_contract)
            && let Some(eff) = effective_reasoning
            && eff != "none"
        {
            thinking_active = true;
            if uses_adaptive_thinking(&parsed.model_id) {
                let mut t = JsonObject::new();
                t.set("type", JsonValue::from("adaptive"));
                if !parsed.options.hide_thinking_summary {
                    t.set("display", JsonValue::from("summarized"));
                }
                root.set("thinking", JsonValue::Object(t));
                let ae = adaptive_effort(eff);
                let mut oc = JsonObject::new();
                oc.set("effort", JsonValue::from(ae));
                root.set("output_config", JsonValue::Object(oc));
                if parsed.options.max_output_tokens.is_none() {
                    let floor = reasoning_budget_for_effort(ae) + OUTPUT_HEADROOM;
                    let adaptive_max = omitted_max_tokens
                        .max(ADAPTIVE_THINKING_CEILING.min(DEFAULT_MAX_TOKENS.max(floor)));
                    root.set("max_tokens", JsonValue::from(adaptive_max));
                }
            } else {
                let max_out = parsed
                    .options
                    .max_output_tokens
                    .unwrap_or(omitted_max_tokens);
                let want = reasoning_budget_for_effort(eff);
                let ceiling = configured_max_out
                    .map(|c| c.max(REASONING_MAX_TOKENS_CEILING))
                    .unwrap_or(REASONING_MAX_TOKENS_CEILING);
                let max_tokens = ceiling.min(max_out.max(want + OUTPUT_HEADROOM));
                let budget =
                    MIN_THINKING_BUDGET.max(want.min(max_tokens.saturating_sub(OUTPUT_FLOOR)));
                root.set("max_tokens", JsonValue::from(max_tokens));
                let mut t = JsonObject::new();
                t.set("type", JsonValue::from("enabled"));
                t.set("budget_tokens", JsonValue::from(budget));
                root.set("thinking", JsonValue::Object(t));
            }
        }
    }

    let native_progress_updates = native_endpoint && defaults_to_progress_updates(&parsed.model_id);
    if native_progress_updates
        && !reasoning_unsupported
        && thinking_enabled != Some(false)
        && !parsed.facts().compaction.anthropic_image_summary
    {
        let mut t = JsonObject::new();
        t.set("type", JsonValue::from("adaptive"));
        let policy = legacy_model_value(provider.model_thinking_display.as_ref(), &parsed.model_id)
            .map(String::as_str)
            .or(provider.thinking_display.as_deref())
            .unwrap_or("auto");
        match policy {
            "summarized" => {
                t.set("display", JsonValue::from("summarized"));
            }
            "omitted" => {}
            _ => {
                t.set("display", JsonValue::from("updates"));
            }
        }
        root.set("thinking", JsonValue::Object(t));
    }

    if thinking_active || rejects_sampling_parameters(&parsed.model_id) {
        root.remove("temperature");
        root.remove("top_p");
    } else if root.contains_key("temperature")
        && root.contains_key("top_p")
        && rejects_combined_sampling(&parsed.model_id)
    {
        root.remove("top_p");
    }

    root.get("thinking")
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("display"))
        .and_then(JsonValue::as_str)
        == Some("updates")
}

fn apply_anthropic_tool_choice(
    root: &mut JsonObject,
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    has_tools: bool,
) {
    if let Some(ref tc) = parsed.options.tool_choice
        && (has_tools || matches!(tc, ToolChoice::None))
    {
        let mut tc_obj = JsonObject::new();
        match tc {
            ToolChoice::Auto => {
                tc_obj.set("type", JsonValue::from("auto"));
            }
            ToolChoice::None => {
                tc_obj.set("type", JsonValue::from("none"));
            }
            ToolChoice::Required => {
                tc_obj.set("type", JsonValue::from("any"));
            }
            ToolChoice::AllowedTools { mode, .. } => {
                tc_obj.set(
                    "type",
                    JsonValue::from(match mode {
                        AllowedToolsMode::Required => "any",
                        AllowedToolsMode::Auto => "auto",
                    }),
                );
            }
            ToolChoice::Named {
                name,
                qualified_tool_names,
            } => {
                let raw = qualified_tool_names
                    .first()
                    .map(String::as_str)
                    .unwrap_or(name.as_str());
                tc_obj.set("type", JsonValue::from("tool"));
                tc_obj.set("name", JsonValue::from(to_wire_tool_name(provider, raw)));
            }
        }
        root.set("tool_choice", JsonValue::Object(tc_obj));
    } else if has_tools && parsed.options.parallel_tool_calls == Some(false) {
        let mut tc_obj = JsonObject::new();
        tc_obj.set("type", JsonValue::from("auto"));
        root.set("tool_choice", JsonValue::Object(tc_obj));
    }

    if rejects_forced_tool_choice(&parsed.model_id)
        && let Some(tc_obj) = root.get("tool_choice").and_then(JsonValue::as_object)
        && matches!(
            tc_obj.get("type").and_then(JsonValue::as_str),
            Some("any" | "tool")
        )
    {
        let forced_name = tc_obj
            .get("name")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        if let Some(target_name) = forced_name
            && let Some(arr) = root.get("tools").and_then(JsonValue::as_array)
        {
            let narrowed: Vec<JsonValue> = arr
                .iter()
                .filter(|t| {
                    t.as_object()
                        .and_then(|o| o.get("name"))
                        .and_then(JsonValue::as_str)
                        == Some(target_name.as_str())
                })
                .cloned()
                .collect();
            root.set("tools", JsonValue::Array(narrowed));
        }
        let mut downgraded = JsonObject::new();
        downgraded.set("type", JsonValue::from("auto"));
        root.set("tool_choice", JsonValue::Object(downgraded));
    }

    if parsed.options.parallel_tool_calls == Some(false)
        && let Some(tc_obj) = root
            .get_mut("tool_choice")
            .and_then(JsonValue::as_object_mut)
        && tc_obj.get("type").and_then(JsonValue::as_str) != Some("none")
    {
        tc_obj.set("disable_parallel_tool_use", JsonValue::Bool(true));
    }
}
