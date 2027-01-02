//! OpenAI-Responses SSE & non-streaming response decoding, usage normalization, terminal
//! normalization (`ResponsesTerminalRepairPolicy`), and `omlx` message phase inference.
//! Mirrors `src/adapters/openai-responses/passthrough.ts` and `usage.ts`.

use ocx_wire::{AdapterEvent, JsonDoc, JsonObject, JsonValue, MessagePhase, Opaque, Usage};

use crate::definition::ResponsesTerminalRepairPolicy;
use crate::quirks::destination::{
    StreamTerminationInput, StreamTerminationOutcome, StreamTerminationPolicy,
    evaluate_stream_termination,
};
use crate::wire::{SseLineParser, safe_error_detail};

const KNOWN_USAGE_KEYS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "input_tokens_details",
    "output_tokens_details",
];
const KNOWN_INPUT_DETAIL_KEYS: &[&str] = &[
    "cached_tokens",
    "cache_write_tokens",
    "cache_write_1h_tokens",
];
const KNOWN_OUTPUT_DETAIL_KEYS: &[&str] = &["reasoning_tokens"];

fn num_u64(v: Option<&JsonValue>) -> Option<u64> {
    let n = v?.as_f64()?;
    if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0 {
        Some(n as u64)
    } else {
        None
    }
}

/// Normalizes a Responses `usage` block mirroring `usageFromResponsesPayload` (`usage.ts`).
/// Preserves `raw_usage` whenever unknown top-level or detail keys are present (including
/// metadata-only usage with zero token counts).
pub fn usage_from_responses_payload(payload: &JsonObject) -> Option<Usage> {
    let usage = payload.get("usage")?.as_object()?;
    let input_tokens = num_u64(usage.get("input_tokens")).unwrap_or(0);
    let output_tokens = num_u64(usage.get("output_tokens")).unwrap_or(0);
    let input_details = usage
        .get("input_tokens_details")
        .and_then(JsonValue::as_object);
    let output_details = usage
        .get("output_tokens_details")
        .and_then(JsonValue::as_object);

    let has_extras = usage
        .iter()
        .any(|(k, _)| !KNOWN_USAGE_KEYS.contains(&k.to_string_lossy().as_ref()))
        || input_details.is_some_and(|d| {
            d.iter()
                .any(|(k, _)| !KNOWN_INPUT_DETAIL_KEYS.contains(&k.to_string_lossy().as_ref()))
        })
        || output_details.is_some_and(|d| {
            d.iter()
                .any(|(k, _)| !KNOWN_OUTPUT_DETAIL_KEYS.contains(&k.to_string_lossy().as_ref()))
        });

    if input_tokens == 0 && output_tokens == 0 && !has_extras {
        return None;
    }

    Some(Usage {
        input_tokens,
        output_tokens,
        total_tokens: num_u64(usage.get("total_tokens")),
        cached_input_tokens: input_details.and_then(|d| num_u64(d.get("cached_tokens"))),
        cache_creation_input_tokens: input_details
            .and_then(|d| num_u64(d.get("cache_write_tokens"))),
        cache_creation_1h_input_tokens: input_details
            .and_then(|d| num_u64(d.get("cache_write_1h_tokens"))),
        reasoning_output_tokens: output_details.and_then(|d| num_u64(d.get("reasoning_tokens"))),
        upstream_reported: true,
        raw_usage: has_extras.then(|| usage.clone()),
        ..Usage::default()
    })
}

fn responses_error_message(payload: &JsonObject) -> String {
    if let Some(err) = payload.get("error") {
        if let Some(s) = err.as_str() {
            let safe = safe_error_detail(s);
            if !safe.is_empty() {
                return safe;
            }
        }
        if let Some(msg) = err
            .as_object()
            .and_then(|o| o.get("message"))
            .and_then(JsonValue::as_str)
        {
            let safe = safe_error_detail(msg);
            if !safe.is_empty() {
                return safe;
            }
        }
    }
    if let Some(reason) = payload
        .get("incomplete_details")
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("reason"))
        .and_then(JsonValue::as_str)
    {
        return reason.to_owned();
    }
    "upstream responses failed".to_owned()
}

fn normalize_incomplete_reason(reason: &str) -> String {
    match reason {
        "max_output_tokens" | "length" => "max_output_tokens".to_owned(),
        "content_filter" => "content_filter".to_owned(),
        other => other.to_owned(),
    }
}

fn responses_payload_text(response: &JsonObject) -> String {
    let Some(output) = response.get("output").and_then(JsonValue::as_array) else {
        return String::new();
    };
    let mut text = String::new();
    for item in output {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(JsonValue::as_str) != Some("message") {
            continue;
        }
        if let Some(content) = obj.get("content").and_then(JsonValue::as_array) {
            for part in content {
                if let Some(po) = part.as_object()
                    && po.get("type").and_then(JsonValue::as_str) == Some("output_text")
                    && let Some(t) = po.get("text").and_then(JsonValue::as_str)
                {
                    text.push_str(t);
                }
            }
        }
    }
    text
}

fn responses_compaction_blob(response: &JsonObject) -> Option<Opaque> {
    let output = response.get("output")?.as_array()?;
    for item in output {
        if let Some(o) = item.as_object()
            && o.get("type").and_then(JsonValue::as_str) == Some("compaction")
            && let Some(enc) = o.get("encrypted_content").and_then(JsonValue::as_str)
        {
            return Some(Opaque::text(enc));
        }
    }
    None
}

/// Pure, bounded-memory SSE stream decoder for OpenAI Responses streams with terminal repair
/// normalization and optional `message_phase_inference` (for `omlx`).
pub struct OpenAiResponsesStreamDecoder {
    sse: SseLineParser,
    terminal_repair: Option<ResponsesTerminalRepairPolicy>,
    message_phase_inference: bool,
    saw_completed: bool,
    saw_any_output_item_done: bool,
    open_output_items: usize,
    saw_tool_call: bool,
    buffered_text_deltas: String,
    usage: Option<Usage>,
    compaction_encrypted_content: Option<Opaque>,
    terminated: bool,
}

impl OpenAiResponsesStreamDecoder {
    pub fn new(
        terminal_repair: Option<ResponsesTerminalRepairPolicy>,
        message_phase_inference: bool,
    ) -> Self {
        Self {
            sse: SseLineParser::new(),
            terminal_repair,
            message_phase_inference,
            saw_completed: false,
            saw_any_output_item_done: false,
            open_output_items: 0,
            saw_tool_call: false,
            buffered_text_deltas: String::new(),
            usage: None,
            compaction_encrypted_content: None,
            terminated: false,
        }
    }

    /// True when at least one output item finished and no output items remain open.
    pub fn is_output_graph_complete(&self) -> bool {
        self.saw_any_output_item_done && self.open_output_items == 0
    }

    pub fn push(&mut self, chunk: &str) -> Vec<AdapterEvent> {
        if self.terminated {
            return Vec::new();
        }
        let frames = match self.sse.push(chunk) {
            Ok(f) => f,
            Err(err) => {
                self.terminated = true;
                return vec![AdapterEvent::Error {
                    message: err.message,
                    usage: self.usage.clone(),
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: Some("translation_buffer_limit".to_owned()),
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                }];
            }
        };
        let mut events = Vec::new();
        for frame in frames {
            if self.terminated {
                break;
            }
            self.handle_frame(&frame.data, &mut events);
        }
        events
    }

    /// Finalizes the stream at EOF using a deterministic `quiet_elapsed_ms` clock for
    /// `ResponsesTerminalRepairPolicy`.
    pub fn finish(&mut self, quiet_elapsed_ms: u64) -> Vec<AdapterEvent> {
        if self.terminated {
            return Vec::new();
        }
        let mut events = Vec::new();
        let frames = match self.sse.finish() {
            Ok(f) => f,
            Err(err) => {
                self.terminated = true;
                return vec![AdapterEvent::Error {
                    message: err.message,
                    usage: self.usage.clone(),
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: Some("translation_buffer_limit".to_owned()),
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                }];
            }
        };
        for frame in frames {
            if self.terminated {
                break;
            }
            self.handle_frame(&frame.data, &mut events);
        }
        if self.terminated {
            return events;
        }
        self.terminated = true;

        if self.saw_completed {
            self.flush_inferred_text(MessagePhase::FinalAnswer, &mut events);
            events.push(AdapterEvent::Done {
                usage: self.usage.clone(),
                compaction_encrypted_content: self.compaction_encrypted_content.clone(),
                stop_reason: None,
                end_turn: Some(!self.saw_tool_call),
                provider_state: None,
            });
            return events;
        }

        if let Some(ref repair) = self.terminal_repair {
            let outcome = evaluate_stream_termination(
                StreamTerminationPolicy::ResponsesTerminalRepair {
                    grace_ms: repair.grace_ms,
                },
                &StreamTerminationInput {
                    saw_done_sentinel: self.saw_completed,
                    finish_reason: self.saw_completed.then_some("completed"),
                    responses_graph_complete: self.is_output_graph_complete(),
                    quiet_elapsed_ms,
                    ..StreamTerminationInput::default()
                },
            );
            match outcome {
                StreamTerminationOutcome::Complete
                | StreamTerminationOutcome::SynthesizeCompleted => {
                    self.flush_inferred_text(MessagePhase::FinalAnswer, &mut events);
                    events.push(AdapterEvent::Done {
                        usage: self.usage.clone(),
                        compaction_encrypted_content: self.compaction_encrypted_content.clone(),
                        stop_reason: None,
                        end_turn: Some(!self.saw_tool_call),
                        provider_state: None,
                    });
                }
                StreamTerminationOutcome::Pending => {
                    events.push(AdapterEvent::Error {
                        message:
                            "upstream responses stream ended before terminal repair grace elapsed"
                                .to_owned(),
                        usage: self.usage.clone(),
                        status: None,
                        error_type: None,
                        code: None,
                        api_key_recovery: false,
                        retryable: None,
                        retry_after_seconds: None,
                        replay_safe_before_output: None,
                    });
                }
                StreamTerminationOutcome::Error(msg)
                | StreamTerminationOutcome::Incomplete { reason: msg } => {
                    events.push(AdapterEvent::Error {
                        message: msg.to_owned(),
                        usage: self.usage.clone(),
                        status: None,
                        error_type: None,
                        code: None,
                        api_key_recovery: false,
                        retryable: None,
                        retry_after_seconds: None,
                        replay_safe_before_output: None,
                    });
                }
            }
            return events;
        }

        events.push(AdapterEvent::Error {
            message: "upstream responses stream ended without response.completed".to_owned(),
            usage: self.usage.clone(),
            status: None,
            error_type: None,
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        });
        events
    }

    fn flush_inferred_text(&mut self, phase: MessagePhase, events: &mut Vec<AdapterEvent>) {
        if self.buffered_text_deltas.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.buffered_text_deltas);
        events.push(AdapterEvent::TextDelta {
            text,
            phase: Some(phase),
            anthropic_thinking_signature: None,
        });
    }

    fn handle_frame(&mut self, data: &str, events: &mut Vec<AdapterEvent>) {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        let Ok(doc) = JsonDoc::parse_str(trimmed) else {
            return;
        };
        let Some(root) = doc.root().as_object() else {
            return;
        };
        let Some(ev_type) = root.get("type").and_then(JsonValue::as_str) else {
            return;
        };

        match ev_type {
            "response.output_item.added" => {
                self.open_output_items += 1;
                if let Some(item) = root.get("item").and_then(JsonValue::as_object)
                    && matches!(
                        item.get("type").and_then(JsonValue::as_str),
                        Some("function_call" | "custom_tool_call")
                    )
                {
                    if self.message_phase_inference {
                        self.flush_inferred_text(MessagePhase::Commentary, events);
                    }
                    self.saw_tool_call = true;
                    let id = item
                        .get("call_id")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let name = item
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_owned();
                    events.push(AdapterEvent::ToolCallStart {
                        id,
                        name,
                        provider_metadata: None,
                    });
                }
            }
            "response.output_item.done" => {
                self.open_output_items = self.open_output_items.saturating_sub(1);
                self.saw_any_output_item_done = true;
                if let Some(item) = root.get("item").and_then(JsonValue::as_object)
                    && matches!(
                        item.get("type").and_then(JsonValue::as_str),
                        Some("function_call" | "custom_tool_call")
                    )
                {
                    events.push(AdapterEvent::ToolCallEnd { incomplete: false });
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = root.get("delta").and_then(JsonValue::as_str)
                    && !delta.is_empty()
                {
                    if self.message_phase_inference {
                        if self.buffered_text_deltas.len().saturating_add(delta.len())
                            > crate::wire::MAX_SSE_BUFFER_BYTES
                        {
                            self.terminated = true;
                            events.push(AdapterEvent::Error {
                                message: "upstream phase-inferred text buffer exceeded safe limit"
                                    .to_owned(),
                                usage: self.usage.clone(),
                                status: Some(502),
                                error_type: Some("upstream_error".to_owned()),
                                code: Some("translation_buffer_limit".to_owned()),
                                api_key_recovery: false,
                                retryable: None,
                                retry_after_seconds: None,
                                replay_safe_before_output: None,
                            });
                            return;
                        }
                        self.buffered_text_deltas.push_str(delta);
                    } else {
                        events.push(AdapterEvent::TextDelta {
                            text: delta.to_owned(),
                            phase: None,
                            anthropic_thinking_signature: None,
                        });
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = root.get("delta").and_then(JsonValue::as_str)
                    && !delta.is_empty()
                {
                    events.push(AdapterEvent::ThinkingDelta {
                        thinking: delta.to_owned(),
                    });
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(delta) = root.get("delta").and_then(JsonValue::as_str)
                    && !delta.is_empty()
                {
                    events.push(AdapterEvent::ReasoningRawDelta {
                        text: delta.to_owned(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = root.get("delta").and_then(JsonValue::as_str)
                    && !delta.is_empty()
                {
                    events.push(AdapterEvent::ToolCallDelta {
                        arguments: delta.to_owned(),
                    });
                }
            }
            "response.failed" | "error" => {
                self.terminated = true;
                let target = root
                    .get("response")
                    .and_then(JsonValue::as_object)
                    .unwrap_or(root);
                events.push(AdapterEvent::Error {
                    message: responses_error_message(target),
                    usage: usage_from_responses_payload(target).or_else(|| self.usage.clone()),
                    status: None,
                    error_type: None,
                    code: None,
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                });
            }
            "response.incomplete" => {
                self.terminated = true;
                let target = root
                    .get("response")
                    .and_then(JsonValue::as_object)
                    .unwrap_or(root);
                let reason = normalize_incomplete_reason(&responses_error_message(target));
                events.push(AdapterEvent::Incomplete {
                    reason,
                    message: None,
                    usage: usage_from_responses_payload(target).or_else(|| self.usage.clone()),
                    retryable: None,
                    end_turn: None,
                    provider_state: None,
                });
            }
            "response.completed" => {
                self.saw_completed = true;
                if let Some(resp) = root.get("response").and_then(JsonValue::as_object) {
                    if let Some(u) = usage_from_responses_payload(resp) {
                        self.usage = Some(u);
                    }
                    if let Some(blob) = responses_compaction_blob(resp) {
                        self.compaction_encrypted_content = Some(blob);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Decodes a non-streaming OpenAI Responses JSON payload into canonical `AdapterEvent`s.
pub fn decode_openai_responses_body(body_json: &str) -> Vec<AdapterEvent> {
    let Ok(doc) = JsonDoc::parse_str(body_json) else {
        return vec![AdapterEvent::Error {
            message: "malformed upstream responses JSON body".to_owned(),
            usage: None,
            status: Some(502),
            error_type: Some("upstream_error".to_owned()),
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        }];
    };
    let Some(root) = doc.root().as_object() else {
        return vec![AdapterEvent::Error {
            message: "malformed upstream responses JSON body".to_owned(),
            usage: None,
            status: Some(502),
            error_type: Some("upstream_error".to_owned()),
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        }];
    };
    let usage = usage_from_responses_payload(root);
    if root
        .get("error")
        .is_some_and(|v| !matches!(v, JsonValue::Null))
        || root.get("status").and_then(JsonValue::as_str) == Some("failed")
    {
        return vec![AdapterEvent::Error {
            message: responses_error_message(root),
            usage,
            status: None,
            error_type: None,
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        }];
    }
    if root.get("status").and_then(JsonValue::as_str) == Some("incomplete") {
        let reason = normalize_incomplete_reason(&responses_error_message(root));
        return vec![AdapterEvent::Incomplete {
            reason,
            message: None,
            usage,
            retryable: None,
            end_turn: None,
            provider_state: None,
        }];
    }

    let mut events = Vec::new();
    let text = responses_payload_text(root);
    if !text.is_empty() {
        events.push(AdapterEvent::TextDelta {
            text,
            phase: None,
            anthropic_thinking_signature: None,
        });
    }
    if let Some(output) = root.get("output").and_then(JsonValue::as_array) {
        for item in output {
            if let Some(o) = item.as_object()
                && matches!(
                    o.get("type").and_then(JsonValue::as_str),
                    Some("function_call" | "custom_tool_call")
                )
            {
                let id = o
                    .get("call_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = o
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned();
                let args = o
                    .get("arguments")
                    .or_else(|| o.get("input"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("{}")
                    .to_owned();
                events.push(AdapterEvent::ToolCallStart {
                    id,
                    name,
                    provider_metadata: None,
                });
                events.push(AdapterEvent::ToolCallDelta { arguments: args });
                events.push(AdapterEvent::ToolCallEnd { incomplete: false });
            }
        }
    }
    events.push(AdapterEvent::Done {
        usage,
        compaction_encrypted_content: responses_compaction_blob(root),
        stop_reason: None,
        end_turn: None,
        provider_state: None,
    });
    events
}
