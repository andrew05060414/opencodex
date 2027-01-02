//! Zero-secret-leakage JEV judgment state extraction and envelope stripping
//! matching `buildJevState` in `src/combos/jev.ts`.

use serde_json::{Map, Value, json};

use super::jev_pure::JevCandidate;

const TASK_CHARS: usize = 500;
const TASK_HEAD_CHARS: usize = 320;
const TASK_CLIP_MARK: &str = "\n[...]\n";
const TASK_TAIL_CHARS: usize = TASK_CHARS - TASK_HEAD_CHARS - TASK_CLIP_MARK.len();
const ASSISTANT_TAIL_CHARS: usize = 240;
const TOOL_OUTPUT_TAIL_CHARS: usize = 520;
const TOOL_NAME_CHARS: usize = 160;

const ENVELOPE_TAGS: &[&str] = &[
    "system-reminder",
    "codex_internal_context",
    "recommended_plugins",
    "environment_context",
    "skills_instructions",
    "plugins_instructions",
    "apps_instructions",
    "app-context",
    "collaboration_mode",
    "model_switch",
    "multi_agent_mode",
    "permissions instructions",
    "memory_instructions",
];

/// Strip all 13 protected prompt envelopes (`<system-reminder>`, `<environment_context>`, etc.).
pub fn strip_protected_envelopes(text: &str) -> String {
    strip_protected_envelopes_inner(text, true)
}

fn strip_protected_envelopes_no_fallback(text: &str) -> String {
    strip_protected_envelopes_inner(text, false)
}

fn strip_protected_envelopes_inner(text: &str, allow_goal_fallback: bool) -> String {
    if !text.contains('<') {
        return text.trim().to_owned();
    }
    let bytes = text.as_bytes();
    let mut visible = String::new();
    let mut goal = String::new();
    let mut completed_goal: Option<String> = None;
    let mut goal_depth: Option<usize> = None;
    let mut stack: Vec<&'static str> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some((closing, tag, end_idx)) = parse_envelope_tag(&text[i..])
        {
            if closing {
                if let Some(pos) = stack.iter().rposition(|&t| t == tag) {
                    if goal_depth == Some(pos) && tag == "codex_internal_context" {
                        completed_goal = Some(std::mem::take(&mut goal));
                        goal_depth = None;
                    }
                    stack.truncate(pos);
                }
            } else {
                if stack.is_empty() && !visible.is_empty() {
                    visible.push('\n');
                }
                if allow_goal_fallback
                    && completed_goal.is_none()
                    && goal_depth.is_none()
                    && tag == "codex_internal_context"
                    && !stack.contains(&"system-reminder")
                {
                    goal.clear();
                    goal_depth = Some(stack.len());
                }
                stack.push(tag);
            }
            i += end_idx;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        if stack.is_empty() {
            visible.push(ch);
        }
        if let Some(gd) = goal_depth
            && stack.len() == gd + 1
        {
            goal.push(ch);
        }
        i += ch.len_utf8();
    }

    let trimmed = visible.trim();
    if !trimmed.is_empty() {
        trimmed.to_owned()
    } else if allow_goal_fallback {
        completed_goal.unwrap_or_default().trim().to_owned()
    } else {
        String::new()
    }
}

fn parse_envelope_tag(slice: &str) -> Option<(bool, &'static str, usize)> {
    let rest = slice.strip_prefix('<')?;
    let (closing, after_slash) = match rest.strip_prefix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let close_bracket = after_slash.find('>')?;
    let inner = &after_slash[..close_bracket];
    if inner.contains('<') {
        return None;
    }
    for &tag in ENVELOPE_TAGS {
        if let Some(tail) = inner.strip_prefix(tag)
            && (tail.is_empty() || tail.starts_with(char::is_whitespace))
        {
            let total = 1 + usize::from(closing) + close_bracket + 1;
            return Some((closing, tag, total));
        }
    }
    None
}

/// Defense-in-depth secret redaction for judgment prompts.
pub fn redact_judgment_secrets(input: &str) -> String {
    let base = crate::secret::redact_text(input);
    let mut out = String::with_capacity(base.len());
    for (idx, line) in base.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut redact_next = false;
        for (w_idx, word) in line.split(' ').enumerate() {
            if w_idx > 0 {
                out.push(' ');
            }
            if redact_next {
                out.push_str("[REDACTED]");
                redact_next = false;
                continue;
            }
            let lower = word.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "bearer" | "authorization:" | "x-api-key:" | "api-key:" | "x-goog-api-key:"
            ) {
                out.push_str(word);
                redact_next = true;
                continue;
            }
            if looks_like_inline_secret(word) {
                out.push_str("[REDACTED]");
                continue;
            }
            if let Some((k, _)) = word.split_once('=') {
                let kl = k.to_ascii_lowercase();
                if kl.contains("api_key")
                    || kl.contains("apikey")
                    || kl.contains("secret")
                    || kl.contains("token")
                    || kl.contains("password")
                {
                    out.push_str(k);
                    out.push_str("=[REDACTED]");
                    continue;
                }
            }
            out.push_str(word);
        }
    }
    out
}

fn looks_like_inline_secret(word: &str) -> bool {
    let trimmed = word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
    [
        "sk-", "sk-ant-", "AIza", "ghp_", "gho_", "ghu_", "ghs_", "xoxb-", "xoxp-", "ocx_",
    ]
    .iter()
    .any(|p| trimmed.starts_with(p) && trimmed.len() >= p.len() + 8)
}

fn clip_task(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    if chars.len() <= TASK_CHARS {
        return chars.into_iter().collect();
    }
    let head: String = chars[..TASK_HEAD_CHARS].iter().collect();
    let tail: String = chars[chars.len() - TASK_TAIL_CHARS..].iter().collect();
    format!("{head}{TASK_CLIP_MARK}{tail}")
}

fn clip_tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    if chars.len() <= max_chars {
        chars.into_iter().collect()
    } else {
        chars[chars.len() - max_chars..].iter().collect()
    }
}

fn content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    arr.iter()
        .filter_map(Value::as_object)
        .filter(|o| {
            matches!(
                o.get("type").and_then(Value::as_str),
                Some("input_text" | "output_text" | "text")
            )
        })
        .filter_map(|o| o.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_output_text(output: &Value) -> String {
    match output {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| match item {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| o.get("output").and_then(Value::as_str))
                        .or_else(|| o.get("content").and_then(Value::as_str))
                        .map(ToOwned::to_owned),
                    _ => None,
                })
                .filter(|s| !s.trim().is_empty())
                .collect();
            if parts.is_empty() {
                output.to_string()
            } else {
                parts.join("\n")
            }
        }
        Value::Object(o) => o
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| o.get("output").and_then(Value::as_str))
            .or_else(|| o.get("content").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| output.to_string()),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Extract bounded, envelope-stripped, secret-redacted judgment state from `body.input` ONLY.
pub fn build_jev_state(body: &Value, candidates: &[JevCandidate]) -> Value {
    let input = body.as_object().and_then(|o| o.get("input"));
    let mut task = String::new();
    let mut previous_assistant = String::new();
    let mut has_image = false;
    let mut tool_history = false;
    let mut step = Map::new();
    step.insert("type".to_owned(), json!("other"));

    if let Some(s) = input.and_then(Value::as_str) {
        task = clip_task(&redact_judgment_secrets(&strip_protected_envelopes(s)));
        step.insert("type".to_owned(), json!("user_turn"));
    } else if let Some(items) = input.and_then(Value::as_array) {
        for raw in items.iter().rev().take(6) {
            if matches!(
                raw.get("type").and_then(Value::as_str),
                Some("function_call_output" | "custom_tool_call_output")
            ) {
                tool_history = true;
            }
            if raw
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|p| {
                        matches!(
                            p.get("type").and_then(Value::as_str),
                            Some("input_image" | "image_url")
                        )
                    })
                })
            {
                has_image = true;
            }
        }
        for raw in items.iter().rev() {
            if task.is_empty() && raw.get("role").and_then(Value::as_str) == Some("user") {
                let cleaned = redact_judgment_secrets(&strip_protected_envelopes(
                    &raw.get("content").map(content_text).unwrap_or_default(),
                ));
                if !cleaned.is_empty() {
                    task = clip_task(&cleaned);
                }
            }
            if previous_assistant.is_empty()
                && raw.get("role").and_then(Value::as_str) == Some("assistant")
            {
                let cleaned = redact_judgment_secrets(&strip_protected_envelopes_no_fallback(
                    &raw.get("content").map(content_text).unwrap_or_default(),
                ));
                if !cleaned.is_empty() {
                    previous_assistant = clip_tail(&cleaned, ASSISTANT_TAIL_CHARS);
                }
            }
            if !task.is_empty() && !previous_assistant.is_empty() {
                break;
            }
        }
        if let Some(last) = items.last() {
            if matches!(
                last.get("type").and_then(Value::as_str),
                Some("function_call_output" | "custom_tool_call_output")
            ) {
                step.insert("type".to_owned(), json!("tool_step"));
                let raw_out = last.get("output").map(tool_output_text).unwrap_or_default();
                let out_clean =
                    redact_judgment_secrets(&strip_protected_envelopes_no_fallback(&raw_out));
                step.insert(
                    "last_tool_output_tail".to_owned(),
                    json!(clip_tail(&out_clean, TOOL_OUTPUT_TAIL_CHARS)),
                );
                if let Some(call_id) = last.get("call_id").and_then(Value::as_str)
                    && let Some(call) = items.iter().rev().skip(1).find(|c| {
                        c.get("call_id").and_then(Value::as_str) == Some(call_id)
                            && matches!(
                                c.get("type").and_then(Value::as_str),
                                Some("function_call" | "custom_tool_call")
                            )
                    })
                {
                    let name: String = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(TOOL_NAME_CHARS)
                        .collect();
                    step.insert("tool_call".to_owned(), json!({ "name": name }));
                }
            } else if last.get("role").and_then(Value::as_str) == Some("user") {
                step.insert("type".to_owned(), json!("user_turn"));
            }
        }
    }

    let mut operator_notes = Map::new();
    for c in candidates {
        if let Some(note) = c
            .model_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            operator_notes.insert(c.key.clone(), json!(redact_judgment_secrets(note)));
        }
    }
    let mut root = Map::new();
    root.insert("task".to_owned(), json!(task));
    root.insert(
        "signals".to_owned(),
        json!({ "has_image": has_image, "tool_history": tool_history }),
    );
    root.insert("step".to_owned(), Value::Object(step));
    if !previous_assistant.is_empty() {
        root.insert("previous_assistant".to_owned(), json!(previous_assistant));
    }
    if !operator_notes.is_empty() {
        root.insert("operator_notes".to_owned(), Value::Object(operator_notes));
    }
    Value::Object(root)
}

pub fn has_jev_decision_state(state: &Value) -> bool {
    state
        .get("task")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || state
            .get("signals")
            .and_then(|s| s.get("has_image"))
            .and_then(Value::as_bool)
            == Some(true)
        || state
            .get("step")
            .and_then(|s| s.get("last_tool_output_tail"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
}
