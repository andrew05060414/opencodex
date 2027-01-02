//! P15-29: Pure Layer-2 OpenAI-Chat wire adapter covering all 43 Group A data-only rows,
//! `vercel-ai-gateway` (Group A' optional routing block), `orcarouter-oauth` 401 single-retry
//! policy metadata, `nanogpt` >4 MiB gzip policy hook, and any synthetic plain OpenAI-Chat row.
//! Mirrors `src/adapters/openai-chat.ts` and `src/adapters/openai-chat/wire.ts`.

pub mod messages;
pub mod parts;
pub mod response_decode;
pub mod stream;
pub mod tools;

use std::collections::HashMap;

use ocx_wire::ir::request::TierDecision;
use ocx_wire::{JsonDoc, JsonObject, JsonValue, ParsedRequest};

use crate::definition::{ProviderAuthKind, ProviderConfig, ProviderRegistryEntry};
use crate::ordered_map::OrderedMap;
use crate::quirks::cache::apply_prompt_cache_key;
use crate::quirks::destination::StreamTerminationPolicy;
use crate::quirks::destination::agentrouter::agentrouter_default_headers;
use crate::quirks::destination::mistral::apply_mistral_chat_policy;
use crate::quirks::destination::z_ai::protect_glm_summary_budget;
use crate::quirks::reasoning::{
    apply_chat_reasoning_replay, apply_chat_reasoning_wire_policy, apply_reasoning_split,
};
use crate::quirks::roles::apply_explicit_chat_developer_role;
use crate::quirks::sampling::apply_sampling_quirks;
use crate::quirks::schema::sanitize_chat_tools_in_doc;
use crate::quirks::tools::{
    apply_auto_tool_choice_only, apply_model_suffix_strip, apply_parallel_tool_calls,
    apply_structured_output_policy,
};
use crate::state::ProviderCatalog;
use crate::transport::compression::{UpstreamRequestCompression, decide_request_compression};
use crate::transport::opencode_go::resolve_opencode_go_session_headers;
use crate::transport::openrouter::{OpenRouterProviderRouting, apply_openrouter_routing_block};
use crate::transport::vercel_gateway::{VercelGatewayRouting, apply_vercel_gateway_routing_block};
use crate::wire::{
    Auth401RetryPolicy, WireError, WireRequestMetadata, WireRequestPlan,
    find_unresolved_placeholder, merge_headers_case_insensitive, remove_header_case_insensitive,
};

pub use messages::{EMPTY_TOOL_OUTPUT_ANNOTATION, messages_to_chat_array};
pub use response_decode::{decode_openai_chat_response, usage_from_openai_chat};
pub use stream::OpenAiChatStreamDecoder;
pub use tools::{
    resolve_chat_max_tokens, response_format_to_chat_value, tool_choice_to_chat_value,
    tools_to_chat_array,
};

/// Options passed into `build_openai_chat_request` (all pure data; zero I/O).
#[derive(Debug, Default)]
pub struct OpenAiChatWireOptions<'a> {
    pub provider_name: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub registry_entry: Option<&'a ProviderRegistryEntry>,
    pub catalog: Option<&'a ProviderCatalog>,
    pub session_lane: Option<&'a str>,
    pub completed_tool_blocks: bool,
    pub openrouter_routing: Option<&'a OpenRouterProviderRouting>,
    pub model_openrouter_routing: Option<&'a OrderedMap<OpenRouterProviderRouting>>,
    pub vercel_routing: Option<&'a VercelGatewayRouting>,
    pub model_vercel_routing: Option<&'a OrderedMap<VercelGatewayRouting>>,
    pub cached_reasoning_by_call_id: Option<&'a HashMap<String, String>>,
    pub compression_config: Option<UpstreamRequestCompression>,
    pub has_content_encoding: bool,
}

/// Builds the OpenAI-Chat `/chat/completions` URL matching `openaiChatCompletionsUrl` and
/// `openAIChatTransport` (`src/adapters/openai-chat-url.ts`, `src/adapters/openai-chat/wire.ts`).
pub fn openai_chat_completions_url(
    base_url: &str,
    chat_completions_path: Option<&str>,
) -> Result<String, WireError> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(WireError::invalid_base_url(
            "openai-chat provider requires a non-empty baseUrl",
        ));
    }
    if let Some(placeholder) = find_unresolved_placeholder(trimmed) {
        return Err(WireError::unresolved_placeholder(format!(
            "openai-chat baseUrl contains unresolved {placeholder}"
        )));
    }
    let url = match chat_completions_path {
        Some(path) => {
            let stripped = trimmed.strip_suffix('/').unwrap_or(trimmed);
            format!("{stripped}{path}")
        }
        None => {
            let no_trailing = trimmed.trim_end_matches('/');
            let without_endpoint = no_trailing
                .strip_suffix("/chat/completions")
                .unwrap_or(no_trailing);
            format!("{without_endpoint}/chat/completions")
        }
    };
    if let Some(placeholder) = find_unresolved_placeholder(&url) {
        return Err(WireError::unresolved_placeholder(format!(
            "openai-chat url contains unresolved {placeholder}"
        )));
    }
    Ok(url)
}

/// Pure 401 retry/refresh policy metadata for `orcarouter-oauth` (and other OAuth 401 replay rows).
/// Mirrors `OAUTH_401_REPLAY_PROVIDERS` (`request-transport.ts`) and `refreshOrcaRouterKey`
/// (`src/oauth/orcarouter.ts`): allows 1 retry/refresh classification pass, flagging OrcaRouter's
/// durable API key as non-refreshable (requires `ocx login orcarouter-oauth`).
pub fn orcarouter_oauth_401_retry_policy(
    provider_name: Option<&str>,
    provider: &ProviderConfig,
    registry_entry: Option<&ProviderRegistryEntry>,
) -> Auth401RetryPolicy {
    let is_orcarouter_oauth = provider_name
        .is_some_and(|n| n.eq_ignore_ascii_case("orcarouter-oauth"))
        || registry_entry.is_some_and(|e| {
            e.id == "orcarouter-oauth" || e.oauth_id.as_deref() == Some("orcarouter-oauth")
        });
    if is_orcarouter_oauth && provider.auth_mode == Some(ProviderAuthKind::Oauth) {
        Auth401RetryPolicy::SingleRetry {
            provider_id: "orcarouter-oauth".to_owned(),
            max_retries: 1,
            durable_key_terminal: true,
            reconnect_command: Some("ocx login orcarouter-oauth".to_owned()),
        }
    } else {
        Auth401RetryPolicy::None
    }
}

fn can_serialize_chat_service_tier(provider: &ProviderConfig, parsed: &ParsedRequest) -> bool {
    if parsed.options.service_tier.is_none() {
        return false;
    }
    match parsed.options.tier_decision {
        Some(TierDecision::Set(_)) | Some(TierDecision::ForwardCaller) => true,
        Some(TierDecision::Drop) => false,
        None => provider.chat_service_tier == Some(true),
    }
}

/// Builds a pure OpenAI-Chat `WireRequestPlan` from canonical IR + resolved `ProviderConfig`.
/// Works purely from data for every Group A row and any synthetic plain OpenAI-Chat row with
/// zero Rust code changes.
pub fn build_openai_chat_request(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    opts: &OpenAiChatWireOptions<'_>,
) -> Result<WireRequestPlan, WireError> {
    let has_credential = opts.api_key.is_some_and(|k| !k.trim().is_empty());
    let auth_requires_key = matches!(
        provider.auth_mode,
        Some(ProviderAuthKind::Key | ProviderAuthKind::Oauth)
    );
    if auth_requires_key && provider.key_optional != Some(true) && !has_credential {
        let mode = provider
            .auth_mode
            .map(ProviderAuthKind::as_str)
            .unwrap_or("key");
        return Err(WireError::missing_credential(format!(
            "{} requires a non-empty credential (authMode: {mode})",
            provider.adapter
        )));
    }

    let url = openai_chat_completions_url(
        &provider.base_url,
        provider.chat_completions_path.as_deref(),
    )?;

    let mut headers = OrderedMap::new();
    headers.insert("Content-Type", "application/json".to_owned());
    let ar_headers = agentrouter_default_headers(&provider.base_url, provider.headers.as_ref());
    merge_headers_case_insensitive(&mut headers, &ar_headers, None);
    if has_credential && let Some(key) = opts.api_key {
        headers.insert("Authorization", format!("Bearer {key}"));
    }
    if let Some(ref prov_headers) = provider.headers {
        merge_headers_case_insensitive(&mut headers, prov_headers, None);
    }
    if let Some(catalog) = opts.catalog
        && let Some(go_headers) =
            resolve_opencode_go_session_headers(catalog, provider, provider, opts.session_lane)
    {
        merge_headers_case_insensitive(&mut headers, &go_headers, None);
    }
    if !opts.completed_tool_blocks {
        remove_header_case_insensitive(&mut headers, "x-opencodex-tool-completion");
    }

    let empty_cache = HashMap::new();
    let reasoning_cache = opts.cached_reasoning_by_call_id.unwrap_or(&empty_cache);
    let messages = messages_to_chat_array(parsed, provider, opts.registry_entry, reasoning_cache)?;

    let initial_model = parsed
        .facts()
        .ingress
        .wire_model_override
        .as_deref()
        .unwrap_or(&parsed.model_id);
    let mut root = JsonObject::new();
    root.set("model", JsonValue::from(initial_model));
    root.set("messages", JsonValue::Array(messages));
    root.set("stream", JsonValue::Bool(parsed.stream));

    let mut outbound_service_tier: Option<String> = None;
    if can_serialize_chat_service_tier(provider, parsed) {
        let tier_val = match &parsed.options.tier_decision {
            Some(TierDecision::Set(v)) => Some(v.as_str()),
            _ => parsed.options.service_tier.as_deref(),
        };
        if let Some(t) = tier_val {
            root.set("service_tier", JsonValue::from(t));
            outbound_service_tier = Some(t.to_owned());
        }
    }

    let tools = tools_to_chat_array(parsed);
    let tool_choice = tool_choice_to_chat_value(parsed);
    let has_tools = tools.is_some();
    if let Some(t) = tools {
        root.set("tools", JsonValue::Array(t));
    }
    if has_tools && let Some(tc) = tool_choice {
        root.set("tool_choice", tc);
    }

    let max_tokens = resolve_chat_max_tokens(provider, parsed);
    if let Some(mt) = max_tokens {
        root.set("max_tokens", JsonValue::from(mt));
    }
    if let Some(temp) = parsed.options.temperature {
        root.set("temperature", JsonValue::Number(temp));
    }
    if let Some(top_p) = parsed.options.top_p {
        root.set("top_p", JsonValue::Number(top_p));
    }
    if !parsed.options.stop_sequences.is_empty() {
        root.set(
            "stop",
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
    if let Some(pp) = parsed.options.presence_penalty {
        root.set("presence_penalty", JsonValue::Number(pp));
    }
    if let Some(fp) = parsed.options.frequency_penalty {
        root.set("frequency_penalty", JsonValue::Number(fp));
    }
    if let Some(ref fmt) = parsed.options.text_format {
        root.set("response_format", response_format_to_chat_value(fmt));
    }
    if parsed.stream {
        let mut so = JsonObject::new();
        so.set("include_usage", JsonValue::Bool(true));
        root.set("stream_options", JsonValue::Object(so));
    }

    let mut doc = JsonDoc::from_value(JsonValue::Object(root));

    // Compose all existing Layer-2 OpenAI-Chat quirks & transport policies cleanly in TS order.
    if parsed.facts().ingress.wire_model_override.is_none() {
        apply_model_suffix_strip(&mut doc, provider);
    }
    apply_explicit_chat_developer_role(&mut doc, provider);
    apply_reasoning_split(&mut doc, provider, &parsed.model_id);
    let openrouter_routing_applied = apply_openrouter_routing_block(
        &mut doc,
        &provider.base_url,
        &parsed.model_id,
        opts.openrouter_routing,
        opts.model_openrouter_routing,
    );
    let vercel_gateway_routing_applied = apply_vercel_gateway_routing_block(
        &mut doc,
        &provider.base_url,
        &parsed.model_id,
        opts.vercel_routing,
        opts.model_vercel_routing,
    );
    sanitize_chat_tools_in_doc(&mut doc, provider, &parsed.model_id);
    apply_auto_tool_choice_only(&mut doc, provider, &parsed.model_id);

    let glm_summary_budget_protected = protect_glm_summary_budget(
        &mut doc,
        &provider.base_url,
        parsed.options.reasoning.as_deref(),
    );
    let effective_effort = if glm_summary_budget_protected {
        Some("low")
    } else {
        parsed.options.reasoning.as_deref()
    };
    apply_chat_reasoning_wire_policy(
        &mut doc,
        provider,
        opts.registry_entry,
        &parsed.model_id,
        effective_effort,
        max_tokens,
    );
    apply_sampling_quirks(&mut doc, provider, &parsed.model_id);
    apply_chat_reasoning_replay(&mut doc, provider, &parsed.model_id, reasoning_cache);
    apply_prompt_cache_key(
        &mut doc,
        provider,
        parsed.options.prompt_cache_key.as_deref(),
    );
    apply_structured_output_policy(&mut doc, provider, &parsed.model_id);
    apply_parallel_tool_calls(&mut doc, provider, parsed.options.parallel_tool_calls);
    apply_mistral_chat_policy(&mut doc, provider);

    let outbound_model_id = doc
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let body_json = doc.to_json_string();
    let compression = decide_request_compression(
        &url,
        body_json.len(),
        opts.has_content_encoding,
        opts.compression_config,
    );
    let auth_retry_401 =
        orcarouter_oauth_401_retry_policy(opts.provider_name, provider, opts.registry_entry);
    let termination = if provider.openai_chat_eof_tolerance == Some(true) {
        StreamTerminationPolicy::OpenAiChatEofTolerant
    } else {
        StreamTerminationPolicy::StrictOpenAiChat
    };

    Ok(WireRequestPlan {
        url,
        method: "POST",
        headers,
        body: doc,
        body_json,
        compression,
        auth_retry_401,
        termination,
        metadata: WireRequestMetadata {
            outbound_model_id,
            outbound_service_tier,
            openrouter_routing_applied,
            vercel_gateway_routing_applied,
            glm_summary_budget_protected,
            ..WireRequestMetadata::default()
        },
    })
}
