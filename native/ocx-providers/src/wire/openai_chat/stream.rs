//! OpenAI-Chat SSE streaming decoder into canonical `ocx_wire::AdapterEvent`.
//! Mirrors `src/adapters/openai-chat.ts` and `response-events.ts`.

use std::collections::HashMap;

use ocx_wire::{AdapterEvent, JsonDoc, JsonValue, Usage};

use crate::definition::ProviderConfig;
use crate::quirks::destination::mistral::is_canonical_mistral_chat;
use crate::quirks::destination::{
    StreamTerminationInput, StreamTerminationOutcome, StreamTerminationPolicy,
    evaluate_stream_termination,
};
use crate::resolve_merge::model_in_list;
use crate::wire::openai_chat::response_decode::{
    InlineThinkSplitter, reasoning_text_from, stop_reason_for, upstream_error_event,
    usage_from_openai_chat,
};
use crate::wire::{MAX_TOOL_ARGS_BYTES, SseLineParser};

const MAX_REASONING_DETAIL_KEY_BYTES: usize = 1024;
const MAX_REASONING_DETAIL_SEGMENTS: usize = 1024;
const MAX_REASONING_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_TOOL_CALLS: usize = 256;
const MAX_TOOL_META_BYTES: usize = 1024;

#[derive(Debug, Default)]
struct PendingStreamToolCall {
    index: usize,
    id: String,
    name: String,
    args: String,
    started: bool,
}

/// Pure, bounded-memory streaming decoder for OpenAI-Chat SSE streams.
pub struct OpenAiChatStreamDecoder {
    sse: SseLineParser,
    is_mistral: bool,
    emit_reasoning_details: bool,
    termination: StreamTerminationPolicy,
    splitter: InlineThinkSplitter,
    reasoning_snapshots: HashMap<String, String>,
    reasoning_snapshot_bytes: usize,
    pending_calls: Vec<PendingStreamToolCall>,
    pending_tool_bytes: usize,
    tool_call_seq: u64,
    finish_reason: Option<String>,
    saw_done_sentinel: bool,
    saw_user_facing_output: bool,
    last_usage: Option<Usage>,
    terminated: bool,
}

impl OpenAiChatStreamDecoder {
    pub fn new(provider: &ProviderConfig, model_id: &str) -> Self {
        let termination = if provider.openai_chat_eof_tolerance == Some(true) {
            StreamTerminationPolicy::OpenAiChatEofTolerant
        } else {
            StreamTerminationPolicy::StrictOpenAiChat
        };
        let inline_think = model_in_list(provider.inline_think_tag_models.as_deref(), model_id);
        let emit_reasoning_details =
            model_in_list(provider.reasoning_details_models.as_deref(), model_id);
        Self {
            sse: SseLineParser::new(),
            is_mistral: is_canonical_mistral_chat(provider),
            emit_reasoning_details,
            termination,
            splitter: InlineThinkSplitter::new(inline_think),
            reasoning_snapshots: HashMap::new(),
            reasoning_snapshot_bytes: 0,
            pending_calls: Vec::new(),
            pending_tool_bytes: 0,
            tool_call_seq: 0,
            finish_reason: None,
            saw_done_sentinel: false,
            saw_user_facing_output: false,
            last_usage: None,
            terminated: false,
        }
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
                    usage: self.last_usage.clone(),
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

    pub fn finish(&mut self) -> Vec<AdapterEvent> {
        if self.terminated {
            return Vec::new();
        }
        let mut events = Vec::new();
        match self.sse.finish() {
            Ok(frames) => {
                for frame in frames {
                    if self.terminated {
                        break;
                    }
                    self.handle_frame(&frame.data, &mut events);
                }
            }
            Err(err) => {
                self.terminated = true;
                events.push(AdapterEvent::Error {
                    message: err.message,
                    usage: self.last_usage.clone(),
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: Some("translation_buffer_limit".to_owned()),
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                });
                return events;
            }
        }
        if self.terminated {
            return events;
        }
        events.extend(self.splitter.flush());

        let pending_args: Vec<&str> = self.pending_calls.iter().map(|c| c.args.as_str()).collect();
        let outcome = evaluate_stream_termination(
            self.termination,
            &StreamTerminationInput {
                saw_done_sentinel: self.saw_done_sentinel,
                finish_reason: self.finish_reason.as_deref(),
                saw_user_facing_output: self.saw_user_facing_output,
                pending_tool_call_arguments: &pending_args,
                ..StreamTerminationInput::default()
            },
        );
        self.terminated = true;
        match outcome {
            StreamTerminationOutcome::Complete | StreamTerminationOutcome::SynthesizeCompleted => {
                if !self.flush_pending_tool_calls(&mut events) {
                    return events;
                }
                let stop_reason = stop_reason_for(self.finish_reason.as_deref());
                events.push(AdapterEvent::Done {
                    usage: self.last_usage.clone(),
                    compaction_encrypted_content: None,
                    stop_reason,
                    end_turn: None,
                    provider_state: None,
                });
            }
            StreamTerminationOutcome::Error(msg)
            | StreamTerminationOutcome::Incomplete { reason: msg } => {
                events.push(AdapterEvent::Error {
                    message: msg.to_owned(),
                    usage: self.last_usage.clone(),
                    status: None,
                    error_type: None,
                    code: None,
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                });
            }
            StreamTerminationOutcome::Pending => {
                events.push(AdapterEvent::Error {
                    message: "upstream stream ended without a terminal signal".to_owned(),
                    usage: self.last_usage.clone(),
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
        events
    }

    fn flush_pending_tool_calls(&mut self, events: &mut Vec<AdapterEvent>) -> bool {
        let calls = std::mem::take(&mut self.pending_calls);
        for call in calls {
            if call.name.trim().is_empty() {
                events.push(AdapterEvent::Error {
                    message:
                        "upstream streamed a tool call without a function name — cannot dispatch"
                            .to_owned(),
                    usage: self.last_usage.clone(),
                    status: None,
                    error_type: None,
                    code: None,
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                });
                return false;
            }
            if !call.started {
                events.push(AdapterEvent::ToolCallStart {
                    id: call.id,
                    name: call.name,
                    provider_metadata: None,
                });
                if !call.args.is_empty() {
                    events.push(AdapterEvent::ToolCallDelta {
                        arguments: call.args,
                    });
                }
            }
            events.push(AdapterEvent::ToolCallEnd { incomplete: false });
        }
        true
    }

    fn fail_closed(
        &mut self,
        events: &mut Vec<AdapterEvent>,
        message: &str,
        status: Option<u16>,
        code: Option<&str>,
    ) {
        self.terminated = true;
        events.push(AdapterEvent::Error {
            message: message.to_owned(),
            usage: self.last_usage.clone(),
            status,
            error_type: status.map(|_| "upstream_error".to_owned()),
            code: code.map(str::to_owned),
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        });
    }

    fn handle_frame(&mut self, data: &str, events: &mut Vec<AdapterEvent>) {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.saw_done_sentinel = true;
            return;
        }
        let Ok(doc) = JsonDoc::parse_str(trimmed) else {
            self.fail_closed(events, "malformed upstream SSE data frame", Some(502), None);
            return;
        };
        let Some(root) = doc.root().as_object() else {
            self.fail_closed(events, "malformed upstream SSE data frame", Some(502), None);
            return;
        };
        if let Some(usage_obj) = root.get("usage").and_then(JsonValue::as_object) {
            self.last_usage = Some(usage_from_openai_chat(usage_obj));
        }
        if let Some(err) = root.get("error").or_else(|| root.get("last_error"))
            && !matches!(err, JsonValue::Null)
        {
            self.terminated = true;
            events.push(upstream_error_event(err, self.last_usage.clone()));
            return;
        }
        if root.get("success").and_then(JsonValue::as_bool) == Some(false) {
            let err_val = root
                .get("message")
                .or_else(|| root.get("msg"))
                .cloned()
                .unwrap_or_else(|| JsonValue::from("upstream reported success=false"));
            self.terminated = true;
            events.push(upstream_error_event(&err_val, self.last_usage.clone()));
            return;
        }
        let Some(choices) = root.get("choices") else {
            return;
        };
        let Some(choices_arr) = choices.as_array() else {
            self.fail_closed(
                events,
                "upstream response contained invalid choices",
                None,
                None,
            );
            return;
        };
        let Some(choice) = choices_arr.first().and_then(JsonValue::as_object) else {
            return;
        };
        if let Some(fr) = choice
            .get("finish_reason")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
        {
            if fr == "error" {
                let err_val = choice.get("error").cloned().unwrap_or_else(|| {
                    JsonValue::from("upstream ended turn with finish_reason \"error\"")
                });
                self.terminated = true;
                events.push(upstream_error_event(&err_val, self.last_usage.clone()));
                return;
            }
            self.finish_reason = Some(fr.to_owned());
        }
        let Some(delta) = choice.get("delta").and_then(JsonValue::as_object) else {
            return;
        };

        if let Some(reasoning) = reasoning_text_from(delta) {
            events.push(AdapterEvent::ReasoningRawDelta {
                text: reasoning.to_owned(),
            });
        }
        if self.emit_reasoning_details
            && let Some(details) = delta.get("reasoning_details").and_then(JsonValue::as_array)
        {
            for (i, item) in details.iter().enumerate() {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(text) = obj
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let key = if let Some(id) = obj
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                {
                    format!("id:{id}")
                } else if let Some(idx) = obj.get("index").and_then(JsonValue::as_f64) {
                    format!("i:{idx}")
                } else {
                    format!("n:{i}")
                };
                let is_new = !self.reasoning_snapshots.contains_key(&key);
                if is_new
                    && (key.len() > MAX_REASONING_DETAIL_KEY_BYTES
                        || self.reasoning_snapshots.len() >= MAX_REASONING_DETAIL_SEGMENTS)
                {
                    self.fail_closed(
                        events,
                        "upstream reasoning_details exceeded safe segment budget",
                        Some(502),
                        Some("translation_buffer_limit"),
                    );
                    return;
                }
                let (delta_text, added_bytes) =
                    if let Some(prev) = self.reasoning_snapshots.get(&key) {
                        if text == prev.as_str() {
                            continue;
                        }
                        if let Some(suffix) = text.strip_prefix(prev.as_str()) {
                            (suffix.to_owned(), suffix.len())
                        } else {
                            (text.to_owned(), text.len())
                        }
                    } else {
                        (text.to_owned(), key.len().saturating_add(text.len()))
                    };
                if self.reasoning_snapshot_bytes.saturating_add(added_bytes)
                    > MAX_REASONING_SNAPSHOT_BYTES
                {
                    self.fail_closed(
                        events,
                        "upstream reasoning_details exceeded safe byte budget",
                        Some(502),
                        Some("translation_buffer_limit"),
                    );
                    return;
                }
                self.reasoning_snapshot_bytes =
                    self.reasoning_snapshot_bytes.saturating_add(added_bytes);
                if let Some(entry) = self.reasoning_snapshots.get_mut(&key) {
                    entry.push_str(&delta_text);
                } else {
                    self.reasoning_snapshots.insert(key, delta_text.clone());
                }
                if !delta_text.is_empty() {
                    events.push(AdapterEvent::ReasoningRawDelta { text: delta_text });
                }
            }
        }

        if let Some(content) = delta.get("content") {
            self.emit_content(content, events);
            if self.terminated {
                return;
            }
        }
        if let Some(tc_field) = delta.get("tool_calls")
            && !matches!(tc_field, JsonValue::Null)
        {
            let Some(tool_calls) = tc_field.as_array() else {
                self.fail_closed(
                    events,
                    "upstream streamed invalid delta.tool_calls",
                    Some(502),
                    None,
                );
                return;
            };
            for tc_val in tool_calls {
                let Some(tc_obj) = tc_val.as_object() else {
                    self.fail_closed(
                        events,
                        "upstream streamed malformed tool_calls entry",
                        Some(502),
                        None,
                    );
                    return;
                };
                let idx = match tc_obj.get("index") {
                    None | Some(JsonValue::Null) => self.pending_calls.len(),
                    Some(v) => match v.as_f64() {
                        Some(n)
                            if n.is_finite()
                                && n >= 0.0
                                && n.fract() == 0.0
                                && n <= (MAX_PENDING_TOOL_CALLS as f64) =>
                        {
                            n as usize
                        }
                        _ => {
                            self.fail_closed(
                                events,
                                "upstream streamed invalid tool call index",
                                Some(502),
                                None,
                            );
                            return;
                        }
                    },
                };
                let pos = match self.pending_calls.iter().position(|c| c.index == idx) {
                    Some(p) => p,
                    None => {
                        if self.pending_calls.len() >= MAX_PENDING_TOOL_CALLS {
                            self.fail_closed(
                                events,
                                "upstream streamed too many concurrent tool calls",
                                Some(502),
                                Some("translation_buffer_limit"),
                            );
                            return;
                        }
                        self.tool_call_seq += 1;
                        let id = tc_obj
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("call_ocx_{}", self.tool_call_seq));
                        if id.len() > MAX_TOOL_META_BYTES {
                            self.fail_closed(
                                events,
                                "upstream tool call id exceeded safe size limit",
                                Some(502),
                                Some("translation_buffer_limit"),
                            );
                            return;
                        }
                        self.pending_tool_bytes = self.pending_tool_bytes.saturating_add(id.len());
                        self.pending_calls.push(PendingStreamToolCall {
                            index: idx,
                            id,
                            name: String::new(),
                            args: String::new(),
                            started: false,
                        });
                        self.pending_calls.len() - 1
                    }
                };
                if self.pending_calls[pos].id.starts_with("call_ocx_")
                    && let Some(id) = tc_obj
                        .get("id")
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.is_empty())
                {
                    if id.len() > MAX_TOOL_META_BYTES {
                        self.fail_closed(
                            events,
                            "upstream tool call id exceeded safe size limit",
                            Some(502),
                            Some("translation_buffer_limit"),
                        );
                        return;
                    }
                    self.pending_calls[pos].id = id.to_owned();
                }
                if let Some(func) = tc_obj.get("function").and_then(JsonValue::as_object) {
                    if self.pending_calls[pos].name.is_empty()
                        && let Some(name) = func
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .filter(|s| !s.is_empty())
                    {
                        if name.len() > MAX_TOOL_META_BYTES {
                            self.fail_closed(
                                events,
                                "upstream tool call name exceeded safe size limit",
                                Some(502),
                                Some("translation_buffer_limit"),
                            );
                            return;
                        }
                        self.pending_tool_bytes =
                            self.pending_tool_bytes.saturating_add(name.len());
                        self.pending_calls[pos].name = name.to_owned();
                    }
                    if let Some(args) = func.get("arguments").and_then(JsonValue::as_str) {
                        if self.pending_calls[pos]
                            .args
                            .len()
                            .saturating_add(args.len())
                            > MAX_TOOL_ARGS_BYTES
                            || self.pending_tool_bytes.saturating_add(args.len())
                                > MAX_TOOL_ARGS_BYTES
                        {
                            self.fail_closed(
                                events,
                                "upstream tool call arguments exceeded safe size limit",
                                Some(502),
                                Some("translation_buffer_limit"),
                            );
                            return;
                        }
                        self.pending_tool_bytes =
                            self.pending_tool_bytes.saturating_add(args.len());
                        self.pending_calls[pos].args.push_str(args);
                    }
                }
            }
        }
    }

    fn emit_content(&mut self, content: &JsonValue, events: &mut Vec<AdapterEvent>) {
        match content {
            JsonValue::String(s) => {
                let text = s.to_string_lossy();
                if !text.is_empty() {
                    let split = self.splitter.feed(&text);
                    if split.iter().any(
                        |ev| matches!(ev, AdapterEvent::TextDelta { text, .. } if !text.is_empty()),
                    ) {
                        self.saw_user_facing_output = true;
                    }
                    events.extend(split);
                }
            }
            JsonValue::Array(blocks) if self.is_mistral => {
                for block in blocks {
                    let Some(obj) = block.as_object() else {
                        self.fail_closed(
                            events,
                            "unsupported Mistral content block",
                            Some(502),
                            None,
                        );
                        return;
                    };
                    match obj.get("type").and_then(JsonValue::as_str) {
                        Some("text") => {
                            if let Some(t) = obj.get("text").and_then(JsonValue::as_str)
                                && !t.is_empty()
                            {
                                self.saw_user_facing_output = true;
                                events.extend(self.splitter.feed(t));
                            }
                        }
                        Some("thinking") => {
                            if let Some(parts) = obj.get("thinking").and_then(JsonValue::as_array) {
                                for inner in parts {
                                    if let Some(t) = inner
                                        .as_object()
                                        .and_then(|o| o.get("text"))
                                        .and_then(JsonValue::as_str)
                                        && !t.is_empty()
                                    {
                                        events.push(AdapterEvent::ReasoningRawDelta {
                                            text: t.to_owned(),
                                        });
                                    }
                                }
                            }
                        }
                        _ => {
                            self.fail_closed(
                                events,
                                "unsupported Mistral content block",
                                Some(502),
                                None,
                            );
                            return;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}
