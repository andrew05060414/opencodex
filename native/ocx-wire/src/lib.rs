//! Layer-1 wire helpers with ECMAScript-exact JSON document editing,
//! canonical data-plane IR, pure route-lane classification,
//! canonical envelope codecs (`ocxr1:`, `ocx1:`, `ocx2:`), and ordered Responses passthrough stages.
//!
//! No network, filesystem, or `serde_json/preserve_order` feature pollution.
#![forbid(unsafe_code)]

pub mod codecs;
pub mod edit_plan;
pub mod envelopes;
pub mod ir;
pub mod json_doc;
pub mod recovery;
pub mod responses;
pub mod route_classify;
pub mod vendor_streams;

pub use codecs::{
    COMPACT_PROMPT, COMPACT_V1_RETAINED_CHAR_BUDGET, COMPACTION_IMAGE_NOTE,
    COMPACTION_PROGRESS_REQUESTS, ChatEncodeOptions, ChatFoldedOutcome, ChatProjectionOptions,
    ChatStreamEncodeOptions, CodecError, CodecLimits, CompactionAcceptToken, CompactionLoopCheck,
    CompactionLoopDecision, CompactionLoopGuard, CompactionOverflowShrinkDecision,
    CompactionRecoveryConfig, CompactionRecoveryDecision, CompactionRecoveryEvidence,
    CompactionRequestKind, CompactionResponseStatus, CompactionSummaryPolicy, CompactionV2Output,
    EncodedWireRequest, GeminiClientStreamState, GeminiDecodeOptions, GeminiEncodeOptions,
    GeminiMode, HISTORICAL_REQUEST_END, HISTORICAL_REQUEST_END_SHORT, HISTORICAL_REQUEST_START,
    HISTORICAL_REQUEST_START_SHORT, HISTORY_BUDGET_NOTICE, INVALID_RETAINED_COMPACTION_MESSAGE,
    IdGenerator, InteractionAnswer, InteractionCall, InteractionMeta, InteractionsRequestPlan,
    InteractionsSseEvent, InteractionsStreamState, MAX_GEMINI_SCHEMA_DEPTH, MAX_GEMINI_TOOL_CALLS,
    MAX_OLLAMA_TOOL_CALLS, MAX_SSE_EVENT_BYTES, MAX_TOOL_CALL_ARGS_BYTES, MAX_TURN_BYTES,
    MessagesEncodeOptions, MessagesFoldedOutcome, MessagesProjectionOptions,
    MessagesStreamEncodeOptions, OllamaKind, OllamaStreamState, ParsedCompactRequest,
    ParsedResponsesRequest, ProjectedResponses, RAPID_COMPACTION_WINDOW_MS, SequentialIdGenerator,
    SseFrame, StopReasonClass, UsageWireKind, anthropic_usage_json, budgetable_request_text,
    build_compact_v1_output, build_compaction_v2_item, build_routed_compaction_v2_request,
    canonical_incomplete_reason, chain_interaction_input, chat_completion_answer,
    chat_to_gemini_response, classify_gemini_finish_reason, classify_stop_reason,
    consume_gemini_chat_chunk, consume_interactions_chat_chunk, consume_ollama_chat_chunk,
    decide_compaction_overflow_shrink, decide_compaction_recovery, decode_chat_json,
    decode_chat_sse, decode_gemini_json, decode_gemini_sse, decode_messages_json,
    decode_messages_sse, encode_chat_request, encode_chat_sse, encode_gemini_request,
    encode_interactions_sse_events, encode_messages_request, encode_messages_sse,
    exclusive_input_tokens, external_task_input_output, extract_compact_user_messages,
    find_invalid_retained_compaction_envelope, fold_chat_json, fold_messages_json,
    frame_compaction_history, gemini_stream_terminal, gemini_to_chat, gemini_to_responses,
    guard_compaction_summary_events, inclusive_input_tokens, interaction_assistant_message,
    interaction_resource, interaction_usage, interactions_stream_answer,
    interactions_stream_failure, interactions_stream_terminal, interactions_to_chat,
    interactions_to_responses, is_checkpoint, is_local_compaction_checkpoint,
    normalize_anthropic_usage, normalize_chat_usage, normalize_gemini_schema,
    normalize_gemini_usage, normalize_ollama_usage, normalize_responses_json,
    normalize_responses_sse, normalize_responses_usage, normalize_usage, obj_usage_u64,
    ollama_buffered_response, ollama_stream_terminal, ollama_to_chat, ollama_to_responses,
    omit_earlier_compaction_images, parse_compact_request, parse_responses_request,
    parse_responses_usage, parse_sse_frames, parse_usage_u64, pending_interaction_call_ids,
    preserve_or_generate_id, project_chat_to_responses, project_messages_to_responses,
    read_compaction_recovery_config, responses_usage_json, retained_request_text,
    routed_compaction_prompt, scan_chat_features, scan_messages_features, scan_responses_features,
    terminal_event_for_stop_reason, usage_from_anthropic, usage_from_gemini,
    validate_compaction_v2_output,
};
pub use recovery::{
    ENCRYPTED_FUNCTION_OUTPUT_REJECTION, OutboundOpaqueFacts, RecoveryClass,
    RecoveryClassificationInput, adapter_speaks_responses_wire, classify_recovery,
    is_anthropic_thinking_signature_binding_rejection, is_definite_context_overflow,
    is_encrypted_function_output_rejection, is_lite_llm_wrapped_ciphertext_rejection,
    is_reasoning_blob_caller_mismatch_message, is_self_identified_opaque_blob_rejection,
    is_throughput_limit_text, is_xai_reasoning_decrypt_rejection, messages_carry_thinking_replay,
    outbound_opaque_facts, outbound_opaque_facts_from_str, should_attempt_opaque_blob_recovery,
    strip_encrypted_parts_for_recovery, strip_single_trailing_relay_tag, upstream_error_code,
    upstream_error_message_from_payload,
};

pub use edit_plan::{
    Edit, EditError, EditKind, EditOutcome, EditPlan, EditStep, EditTrace, EditTraceEntry, Pointer,
    PointerSegment, StageId,
};
pub use envelopes::{
    CHECKPOINT_CONTINUATION_NOTE, EnvelopeError, NativeReasoning, OCX_COMPACTION_PREFIX,
    OCX_REASONING_PREFIX, OPAQUE_COMPACTION_NOTE, RETAINED_COMPACTION_PREFIX, ReasoningEnvelope,
    RetainedCompaction, SUMMARY_PREFIX, append_checkpoint_continuation_note,
    append_checkpoint_continuation_note_js, base64_decode_bun_tolerant,
    base64_decode_bun_tolerant_js, base64_encode, compaction_item_to_text,
    compaction_item_to_text_js, decode_compaction_summary, decode_compaction_summary_js,
    decode_reasoning_envelope, decode_reasoning_envelope_js, decode_retained_compaction,
    decode_retained_compaction_js, encode_compaction_summary, encode_reasoning_envelope,
    encode_retained_compaction, encode_retained_compaction_js, expand_retained_compaction_input,
    is_compaction_item_type, is_future_reasoning_envelope, is_future_retained_compaction,
    is_future_retained_compaction_js, is_reasoning_display_copy,
    is_retained_compaction_envelope_item,
};
pub use ir::{
    AdapterEvent, AssistantPart, AuthMode, CompactionFacts, ContentPart, Context, DestinationFacts,
    IngressFacts, LossReport, Message, MessageContent, MessagePhase, NativePassthroughMode, Opaque,
    ParsedRequest, ProtocolFeature, ProtocolReasonCode, ReplayFacts, RequestOptions, RoutePlan,
    SidecarFacts, Tool, ToolCall, ToolChoice, TurnFacts, UpstreamWire, Usage, Wire,
};
pub use json_doc::{
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES, JsString, JsonDoc, JsonError, JsonObject, JsonValue,
    ParseLimits,
};
pub use responses::{
    EffortAction, PipelineConfig, PipelineError, PipelineOutcome, PipelineResult,
    ReasoningWireFormat, STAGES, StageBlocked, StageGroup, StageSpec, TierDecision,
    run_passthrough_pipeline,
};
pub use route_classify::{
    AnthropicAccountPoolInput, AnthropicSecondaryRowInput, ChatRouteInput, ForcedToolChoicePolicy,
    MessagesRouteInput, MessagesSelectorInput, ProtocolPolicyInput, ProtocolRolloutInput,
    ProtocolRolloutSettings, ProtocolSettings, RouteClassifyInput, UnrepresentablePolicy,
    classify_route_plan, configured_anthropic_instance, messages_caller_passthrough_possible,
    native_chat_decline_reason, native_messages_decline_reason, resolve_protocol_settings,
};
