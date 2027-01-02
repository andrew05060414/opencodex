//! P15-33: Pure Layer-2 OpenAI-Responses & Azure OpenAI wire adapter covering all 8 Group C1
//! key/local rows (`openai-apikey`, `meta-model`, `omlx`, `zai`, `zhipu-bigmodel-responses`,
//! `volcengine-coding-plan`, `volcengine-agent-plan`, `subq`) + Group E `azure-openai`.
//! Mirrors `src/adapters/openai-responses/` and `src/adapters/azure.ts`.

pub mod adjacency;
pub mod input;
pub mod reasoning;
pub mod stream;
pub mod synthesize;

use ocx_wire::ir::request::TierDecision;
use ocx_wire::{JsonDoc, JsonValue, ParsedRequest};
use url::Url;

use crate::definition::{
    ProviderAuthKind, ProviderConfig, ProviderRegistryEntry, ResponsesTerminalRepairPolicy,
};
use crate::ordered_map::OrderedMap;
use crate::quirks::destination::StreamTerminationPolicy;
use crate::quirks::destination::azure::is_canonical_azure_destination;
use crate::quirks::tools::apply_model_suffix_strip;
use crate::resolve_merge::model_in_list;
use crate::transport::compression::{UpstreamRequestCompression, decide_request_compression};
use crate::wire::{
    Auth401RetryPolicy, WireError, WireRequestMetadata, WireRequestPlan,
    find_unresolved_placeholder, find_unresolved_placeholder_or_brace, has_header_case_insensitive,
    merge_headers_case_insensitive, remove_header_case_insensitive,
};

pub use adjacency::{
    merge_repeated_responses_tool_outputs, normalize_responses_tool_result_adjacency,
};
pub use input::{
    annotate_empty_responses_tool_outputs, normalize_zai_responses_input,
    repair_orphaned_input_items, strip_item_ids_when_unstored, strip_previous_response_id,
    strip_stateful_responses_params,
};
pub use reasoning::{
    OMLX_STEPPED_EFFORTS, SanitizeReasoningOptions, drop_responses_reasoning_input_items,
    map_routed_responses_reasoning_effort, map_stepped_reasoning_effort,
    sanitize_reasoning_input_content, strip_disabled_reasoning_summaries, strip_disabled_verbosity,
    strip_internal_reasoning_enabled, strip_none_reasoning_summary,
    strip_unsupported_output_include,
};
pub use stream::{
    OpenAiResponsesStreamDecoder, decode_openai_responses_body, usage_from_responses_payload,
};
pub use synthesize::synthesize_responses_body_from_ir;

#[derive(Debug, Default)]
pub struct OpenAiResponsesWireOptions<'a> {
    pub provider_name: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub registry_entry: Option<&'a ProviderRegistryEntry>,
    pub incoming_user_agent: Option<&'a str>,
    pub min_max_output_tokens: Option<u64>,
    pub message_phase_inference: bool,
    pub stepped_reasoning_efforts: Option<&'a [&'a str]>,
    pub terminal_repair: Option<ResponsesTerminalRepairPolicy>,
    pub azure_deployment: Option<&'a str>,
    pub azure_api_version: Option<&'a str>,
    pub preserve_responses_input_item_ids: bool,
    pub compression_config: Option<UpstreamRequestCompression>,
    pub has_content_encoding: bool,
}

/// Builds the default key-auth OpenAI Responses URL matching `openaiResponsesUrl`
/// (`src/adapters/openai-responses-url.ts`) and `buildResponsesTransport` (`transport.ts`).
pub fn openai_responses_url(
    base_url: &str,
    responses_path: Option<&str>,
) -> Result<String, WireError> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(WireError::invalid_base_url(
            "openai-responses provider requires a non-empty baseUrl",
        ));
    }
    if let Some(p) = find_unresolved_placeholder(trimmed) {
        return Err(WireError::unresolved_placeholder(format!(
            "openai-responses baseUrl contains unresolved {p}"
        )));
    }
    if let Some(path) = responses_path {
        let base = trimmed.strip_suffix('/').unwrap_or(trimmed);
        let url = format!("{base}{path}");
        if let Some(p) = find_unresolved_placeholder(&url) {
            return Err(WireError::unresolved_placeholder(format!(
                "openai-responses url contains unresolved {p}"
            )));
        }
        return Ok(url);
    }
    let mut parsed = Url::parse(trimmed).map_err(|_| {
        WireError::invalid_base_url(format!("malformed openai-responses baseUrl: {trimmed}"))
    })?;
    let trimmed_path = parsed.path().trim_end_matches('/');
    let without_endpoint = trimmed_path
        .strip_suffix("/responses")
        .unwrap_or(trimmed_path);
    let without_v1 = without_endpoint
        .strip_suffix("/v1")
        .unwrap_or(without_endpoint);
    parsed.set_path(&format!("{without_v1}/v1/responses"));
    Ok(parsed.to_string())
}

/// Builds an Azure OpenAI Responses URL:
/// - Default v1 API (no `deployment`/`api_version`, matching `src/adapters/azure.ts`):
///   `https://{resource}.openai.azure.com/openai` -> `.../openai/v1/responses`.
/// - Deployment + optional `api-version` query:
///   `.../openai/deployments/{deployment}/responses?api-version={version}`.
///
/// Always rejects unresolved `{...}` placeholders or stray `{` / `}` braces.
pub fn build_azure_responses_url(
    base_url: &str,
    responses_path: Option<&str>,
    deployment: Option<&str>,
    api_version: Option<&str>,
) -> Result<String, WireError> {
    let trimmed = base_url.trim();
    if let Some(p) = find_unresolved_placeholder_or_brace(trimmed) {
        return Err(WireError::unresolved_placeholder(format!(
            "azure-openai baseUrl contains unresolved {p} — set your real resource URL"
        )));
    }
    let validated_ver = match api_version.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ver) => {
            if let Some(p) = find_unresolved_placeholder_or_brace(ver) {
                return Err(WireError::unresolved_placeholder(format!(
                    "azure-openai api-version contains unresolved {p}"
                )));
            }
            Some(ver)
        }
        None => None,
    };
    let url = if let Some(dep) = deployment.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(p) = find_unresolved_placeholder_or_brace(dep) {
            return Err(WireError::unresolved_placeholder(format!(
                "azure-openai deployment contains unresolved {p}"
            )));
        }
        if dep == "." || dep == ".." || dep.contains(['/', '\\', '?', '#']) || dep.contains("..") {
            return Err(WireError::invalid_base_url(format!(
                "azure-openai deployment contains invalid path characters: {dep}"
            )));
        }
        let mut parsed = Url::parse(trimmed).map_err(|_| {
            WireError::invalid_base_url(format!("malformed azure-openai baseUrl: {trimmed}"))
        })?;
        let base_path = parsed.path().trim_end_matches('/');
        let without_responses = base_path.strip_suffix("/responses").unwrap_or(base_path);
        let root = without_responses
            .strip_suffix("/v1")
            .unwrap_or(without_responses)
            .to_owned();
        parsed.set_path(&root);
        {
            let Ok(mut segs) = parsed.path_segments_mut() else {
                return Err(WireError::invalid_base_url(format!(
                    "azure-openai baseUrl cannot carry deployment path segments: {trimmed}"
                )));
            };
            segs.pop_if_empty();
            segs.push("deployments");
            segs.push(dep);
            segs.push("responses");
        }
        if let Some(ver) = validated_ver {
            parsed.query_pairs_mut().append_pair("api-version", ver);
        }
        parsed.to_string()
    } else {
        let base_url_built = openai_responses_url(trimmed, responses_path)?;
        if let Some(ver) = validated_ver {
            let mut parsed = Url::parse(&base_url_built).map_err(|_| {
                WireError::invalid_base_url("malformed azure-openai URL".to_owned())
            })?;
            parsed.query_pairs_mut().append_pair("api-version", ver);
            parsed.to_string()
        } else {
            base_url_built
        }
    };
    if let Some(p) = find_unresolved_placeholder_or_brace(&url) {
        return Err(WireError::unresolved_placeholder(format!(
            "azure-openai baseUrl contains unresolved {p} — set your real resource URL"
        )));
    }
    Ok(url)
}

/// Applies Azure's optional `minMaxOutputTokens` floor mirroring `effectiveAzureOutputBudget`
/// (`src/adapters/azure.ts:8-14`).
pub fn effective_azure_output_budget(
    provider: &ProviderConfig,
    min_max_output_tokens: Option<u64>,
    budget: Option<u64>,
) -> Option<u64> {
    let is_azure = provider.adapter == "azure" || provider.adapter == "azure-openai";
    match (is_azure, min_max_output_tokens, budget) {
        (true, Some(floor), Some(b)) if floor > 0 && b > 0 && b < floor => Some(floor),
        _ => budget,
    }
}

fn is_openai_operated_responses_host(base_url: &str) -> bool {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| {
                h.eq_ignore_ascii_case("api.openai.com") || h.eq_ignore_ascii_case("chatgpt.com")
            })
        })
        .unwrap_or(false)
}

fn is_meta_ai_responses_url(url: &str) -> bool {
    Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case("api.meta.ai")))
        .unwrap_or(false)
}

fn is_xai_responses_host(base_url: &str) -> bool {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case("api.x.ai")))
        .unwrap_or(false)
}

fn requires_plaintext_reasoning_replay(provider: &ProviderConfig) -> bool {
    provider.preserve_responses_reasoning_content == Some(true)
        && provider.requires_adjacent_responses_tool_results == Some(true)
}

fn apply_tier_decision_to_responses_body(doc: &mut JsonDoc, decision: Option<&TierDecision>) {
    match decision {
        Some(TierDecision::Set(val)) => {
            let _ = doc.set("service_tier", JsonValue::from(val.as_str()));
        }
        Some(TierDecision::Drop) => {
            let _ = doc.remove("service_tier");
        }
        Some(TierDecision::ForwardCaller) | None => {}
    }
}

fn strip_rejected_responses_sampling(doc: &mut JsonDoc, provider: &ProviderConfig, model_id: &str) {
    if model_in_list(provider.no_stop_models.as_deref(), model_id) {
        let _ = doc.remove("stop");
    }
    if model_in_list(provider.no_penalty_models.as_deref(), model_id) {
        let _ = doc.remove("presence_penalty");
        let _ = doc.remove("frequency_penalty");
    }
}

/// Builds a pure OpenAI-Responses (or Azure OpenAI when `adapter == "azure-openai"` / `"azure"`)
/// `WireRequestPlan`.
pub fn build_openai_responses_request(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    opts: &OpenAiResponsesWireOptions<'_>,
) -> Result<WireRequestPlan, WireError> {
    let is_azure = provider.adapter == "azure-openai" || provider.adapter == "azure";
    if is_azure {
        return build_azure_openai_request(parsed, provider, opts);
    }
    build_responses_plan_inner(parsed, provider, opts, false)
}

/// Builds a pure Azure OpenAI Responses `WireRequestPlan` matching `src/adapters/azure.ts`.
pub fn build_azure_openai_request(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    opts: &OpenAiResponsesWireOptions<'_>,
) -> Result<WireRequestPlan, WireError> {
    if provider.auth_mode == Some(ProviderAuthKind::Forward) {
        return Err(WireError::unsupported_auth_mode(
            "azure-openai does not support forward auth mode",
        ));
    }
    let api_key = opts
        .api_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| WireError::missing_credential("azure-openai requires a non-empty apiKey"))?;
    let mut plan = build_responses_plan_inner(parsed, provider, opts, true)?;
    remove_header_case_insensitive(&mut plan.headers, "authorization");
    if !has_header_case_insensitive(&plan.headers, "api-key") {
        plan.headers.insert("api-key", api_key.to_owned());
    }
    Ok(plan)
}

fn build_responses_plan_inner(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    opts: &OpenAiResponsesWireOptions<'_>,
    is_azure: bool,
) -> Result<WireRequestPlan, WireError> {
    let has_credential = opts.api_key.is_some_and(|k| !k.trim().is_empty());
    let auth_requires_key = matches!(
        provider.auth_mode,
        Some(ProviderAuthKind::Key | ProviderAuthKind::Oauth)
    );
    if !is_azure && auth_requires_key && provider.key_optional != Some(true) && !has_credential {
        return Err(WireError::missing_credential(format!(
            "{} requires a non-empty apiKey",
            provider.adapter
        )));
    }

    let url = if is_azure {
        build_azure_responses_url(
            &provider.base_url,
            provider.responses_path.as_deref(),
            opts.azure_deployment,
            opts.azure_api_version,
        )?
    } else {
        openai_responses_url(&provider.base_url, provider.responses_path.as_deref())?
    };

    let mut headers = OrderedMap::new();
    headers.insert("Content-Type", "application/json".to_owned());
    if !is_azure
        && has_credential
        && let Some(key) = opts.api_key
    {
        headers.insert("Authorization", format!("Bearer {key}"));
    }
    if let Some(ref prov_headers) = provider.headers {
        merge_headers_case_insensitive(&mut headers, prov_headers, None);
    }
    if !has_header_case_insensitive(&headers, "user-agent")
        && let Some(ua) = opts.incoming_user_agent.filter(|s| !s.is_empty())
    {
        headers.insert("User-Agent", ua.to_owned());
    }

    let mut doc = match parsed.facts().ingress.raw_body {
        Some(ref raw) => raw.clone(),
        None => synthesize_responses_body_from_ir(parsed),
    };

    // Apply Azure output floor before transport serialization.
    if is_azure
        && let Some(cur_budget) = doc
            .get("max_output_tokens")
            .and_then(JsonValue::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0 && n.fract() == 0.0)
            .map(|n| n as u64)
        && let Some(eff) =
            effective_azure_output_budget(provider, opts.min_max_output_tokens, Some(cur_budget))
        && eff != cur_budget
    {
        let _ = doc.set("max_output_tokens", JsonValue::from(eff));
    }

    let forward = provider.auth_mode == Some(ProviderAuthKind::Forward);
    let stateless = provider.stateless_responses == Some(true);
    let adjacent_tool_results = provider.requires_adjacent_responses_tool_results == Some(true);
    let paired_tool_results = provider.requires_paired_responses_tool_results == Some(true);
    let unexpanded_miss = parsed.previous_response_id.is_some()
        && !parsed.facts().replay.previous_response_input_expanded;

    strip_previous_response_id(
        &mut doc,
        forward || parsed.facts().replay.previous_response_input_expanded,
    );

    let stepped = opts.stepped_reasoning_efforts.or_else(|| {
        opts.provider_name
            .is_some_and(|n| n.eq_ignore_ascii_case("omlx"))
            .then_some(OMLX_STEPPED_EFFORTS)
    });
    map_routed_responses_reasoning_effort(&mut doc, provider, &parsed.model_id, stepped);
    apply_tier_decision_to_responses_body(&mut doc, parsed.options.tier_decision.as_ref());

    if provider.supports_service_tier == Some(false) && parsed.options.tier_decision.is_none() {
        let _ = doc.remove("service_tier");
    }

    if stateless {
        strip_stateful_responses_params(&mut doc);
    }
    if provider.annotate_empty_tool_outputs == Some(true) {
        annotate_empty_responses_tool_outputs(&mut doc, true);
    }
    let synthesize_missing = !forward && (stateless || paired_tool_results);
    if forward || stateless || paired_tool_results {
        let repair_orphans = forward || stateless || !unexpanded_miss;
        repair_orphaned_input_items(
            &mut doc,
            unexpanded_miss,
            synthesize_missing,
            repair_orphans,
        );
    }
    if provider.drop_responses_reasoning_items == Some(true) {
        drop_responses_reasoning_input_items(&mut doc);
    }
    if adjacent_tool_results {
        normalize_responses_tool_result_adjacency(&mut doc);
    }
    if !forward {
        strip_rejected_responses_sampling(&mut doc, provider, &parsed.model_id);
    }

    strip_none_reasoning_summary(&mut doc);
    let is_openai_operated = is_openai_operated_responses_host(&provider.base_url);
    let strip_enc_include = is_azure
        || is_canonical_azure_destination(&provider.base_url)
        || is_meta_ai_responses_url(&url)
        || is_xai_responses_host(&provider.base_url)
        || provider
            .model_capabilities
            .as_ref()
            .and_then(|m| m.get(&parsed.model_id))
            .and_then(|c| c.responses_output_encrypted_content)
            == Some(false);
    if strip_enc_include {
        strip_unsupported_output_include(&mut doc);
    }

    let plaintext_required = requires_plaintext_reasoning_replay(provider);
    let strip_enc = parsed.facts().replay.strip_reasoning_encrypted_content || plaintext_required;
    sanitize_reasoning_input_content(
        &mut doc,
        &SanitizeReasoningOptions {
            preserve_raw_reasoning_content: provider.preserve_responses_reasoning_content
                == Some(true),
            drop_null_content_channel: !is_openai_operated,
            strip_encrypted_content: strip_enc,
            drop_foreign_item_id: parsed.facts().replay.drop_foreign_reasoning_item_ids,
            require_plaintext_reasoning: plaintext_required,
        },
    );
    strip_item_ids_when_unstored(&mut doc, opts.preserve_responses_input_item_ids);
    strip_disabled_reasoning_summaries(&mut doc, provider, &parsed.model_id);
    strip_disabled_verbosity(&mut doc, provider, &parsed.model_id);
    apply_model_suffix_strip(&mut doc, provider);
    normalize_zai_responses_input(&mut doc, &url);
    if is_openai_operated || provider.reasoning_wire_format.as_deref() != Some("gateway-object") {
        strip_internal_reasoning_enabled(&mut doc);
    }

    let outbound_model_id = doc
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let outbound_service_tier = doc
        .get("service_tier")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let outbound_previous_response_id = doc
        .get("previous_response_id")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let body_json = doc.to_json_string();
    let compression = decide_request_compression(
        &url,
        body_json.len(),
        opts.has_content_encoding,
        opts.compression_config,
    );
    let termination = match opts.terminal_repair {
        Some(ref policy) => StreamTerminationPolicy::ResponsesTerminalRepair {
            grace_ms: policy.grace_ms,
        },
        None => StreamTerminationPolicy::StrictOpenAiChat,
    };

    Ok(WireRequestPlan {
        url,
        method: "POST",
        headers,
        body: doc,
        body_json,
        compression,
        auth_retry_401: Auth401RetryPolicy::None,
        termination,
        metadata: WireRequestMetadata {
            outbound_model_id,
            outbound_service_tier,
            outbound_previous_response_id,
            message_phase_inference: opts.message_phase_inference,
            ..WireRequestMetadata::default()
        },
    })
}
