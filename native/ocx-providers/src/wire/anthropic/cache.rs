//! Anthropic prompt-caching breakpoint placement, limit enforcement, and TTL ordering.
//! Mirrors `src/adapters/anthropic-wire.ts` and `src/adapters/anthropic/cache-retention.ts`.

use ocx_wire::{JsonDoc, JsonObject, JsonValue};
use url::Url;

use crate::wire::WireError;

pub const MAX_CACHE_BREAKPOINTS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicCacheRetention {
    None,
    Short,
    Long,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheControl {
    pub ttl_1h: bool,
}

impl CacheControl {
    pub fn to_json(self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.set("type", JsonValue::from("ephemeral"));
        if self.ttl_1h {
            obj.set("ttl", JsonValue::from("1h"));
        }
        JsonValue::Object(obj)
    }
}

pub fn is_first_party_anthropic(base_url: &str) -> bool {
    let Ok(parsed) = Url::parse(base_url.trim()) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

pub fn uses_native_anthropic_endpoint(base_url: &str) -> Result<bool, WireError> {
    let parsed = Url::parse(base_url.trim()).map_err(|_| {
        WireError::invalid_base_url(format!(
            "anthropic provider has malformed baseUrl: {base_url}"
        ))
    })?;
    Ok(parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com")))
}

pub fn resolve_cache_control(
    retention: Option<AnthropicCacheRetention>,
    base_url: &str,
) -> Option<CacheControl> {
    let effective = retention.unwrap_or_else(|| {
        if is_first_party_anthropic(base_url) {
            AnthropicCacheRetention::Long
        } else {
            AnthropicCacheRetention::Short
        }
    });
    match effective {
        AnthropicCacheRetention::None => None,
        AnthropicCacheRetention::Short => Some(CacheControl { ttl_1h: false }),
        AnthropicCacheRetention::Long => Some(CacheControl { ttl_1h: true }),
    }
}

fn apply_cc_to_last_text_or_tail(blocks: &mut [JsonValue], cc: &JsonValue) {
    for block in blocks.iter_mut().rev() {
        if let Some(o) = block.as_object_mut()
            && o.get("type").and_then(JsonValue::as_str) == Some("text")
        {
            o.set("cache_control", cc.clone());
            return;
        }
    }
    if let Some(last) = blocks.last_mut().and_then(JsonValue::as_object_mut) {
        last.set("cache_control", cc.clone());
    }
}

fn apply_cc_to_user_msg(msg: &mut JsonObject, cc: &JsonValue) {
    match msg.get_mut("content") {
        Some(JsonValue::String(s)) => {
            let text = s.to_string_lossy().into_owned();
            let mut b = JsonObject::new();
            b.set("type", JsonValue::from("text"));
            b.set("text", JsonValue::from(text));
            b.set("cache_control", cc.clone());
            msg.set("content", JsonValue::Array(vec![JsonValue::Object(b)]));
        }
        Some(JsonValue::Array(arr)) if !arr.is_empty() => {
            apply_cc_to_last_text_or_tail(arr, cc);
        }
        _ => {}
    }
}

/// Applies Anthropic prompt caching breakpoints in strict priority order:
/// (1) last `tools` entry -> (2) `system` -> (3) penultimate `user` -> (4) last `user`.
pub fn apply_anthropic_prompt_caching(
    doc: &mut JsonDoc,
    cc: CacheControl,
    native_anthropic: bool,
    uncached_system_tail: bool,
) -> usize {
    let cc_val = cc.to_json();
    let explicit_limit = if native_anthropic {
        let _ = doc.set("cache_control", cc_val.clone());
        MAX_CACHE_BREAKPOINTS - 1
    } else {
        MAX_CACHE_BREAKPOINTS
    };
    let skip_last_user = native_anthropic;

    let caller_already_marked = doc
        .get("messages")
        .and_then(JsonValue::as_array)
        .is_some_and(|msgs| {
            msgs.iter().any(|m| {
                m.as_object()
                    .and_then(|o| o.get("content"))
                    .and_then(JsonValue::as_array)
                    .is_some_and(|blocks| {
                        blocks.iter().any(|b| {
                            b.as_object()
                                .and_then(|o| o.get("cache_control"))
                                .is_some_and(|v| !matches!(v, JsonValue::Null))
                        })
                    })
            })
        });

    if !caller_already_marked && explicit_limit > 0 {
        let mut used = 0usize;
        if let Some(tools) = doc.get_mut("tools").and_then(JsonValue::as_array_mut)
            && let Some(last) = tools.last_mut().and_then(JsonValue::as_object_mut)
        {
            last.set("cache_control", cc_val.clone());
            used += 1;
        }
        if used < explicit_limit
            && let Some(system) = doc.get_mut("system").and_then(JsonValue::as_array_mut)
            && !system.is_empty()
        {
            let idx = if uncached_system_tail && system.len() > 1 {
                system.len() - 2
            } else {
                system.len() - 1
            };
            if let Some(obj) = system[idx].as_object_mut() {
                obj.set("cache_control", cc_val.clone());
                used += 1;
            }
        }
        if used < explicit_limit
            && let Some(messages) = doc.get_mut("messages").and_then(JsonValue::as_array_mut)
        {
            let user_idxs: Vec<usize> = messages
                .iter()
                .enumerate()
                .filter_map(|(idx, m)| {
                    (m.as_object()
                        .and_then(|o| o.get("role"))
                        .and_then(JsonValue::as_str)
                        == Some("user"))
                    .then_some(idx)
                })
                .collect();
            if user_idxs.len() >= 2
                && let Some(msg) = messages[user_idxs[user_idxs.len() - 2]].as_object_mut()
            {
                apply_cc_to_user_msg(msg, &cc_val);
                used += 1;
            }
            if used < explicit_limit
                && !skip_last_user
                && let Some(&last_idx) = user_idxs.last()
                && let Some(msg) = messages[last_idx].as_object_mut()
            {
                apply_cc_to_user_msg(msg, &cc_val);
            }
        }
    }

    enforce_cache_control_limit(doc, explicit_limit);
    normalize_ttl_ordering(doc);
    count_explicit_breakpoints(doc) + usize::from(native_anthropic)
}

pub fn count_explicit_breakpoints(doc: &JsonDoc) -> usize {
    let mut total = 0usize;
    for section in ["tools", "system"] {
        if let Some(arr) = doc.get(section).and_then(JsonValue::as_array) {
            total += arr
                .iter()
                .filter(|b| {
                    b.as_object()
                        .is_some_and(|o| o.contains_key("cache_control"))
                })
                .count();
        }
    }
    if let Some(msgs) = doc.get("messages").and_then(JsonValue::as_array) {
        for m in msgs {
            if let Some(blocks) = m
                .as_object()
                .and_then(|o| o.get("content"))
                .and_then(JsonValue::as_array)
            {
                total += blocks
                    .iter()
                    .filter(|b| {
                        b.as_object()
                            .is_some_and(|o| o.contains_key("cache_control"))
                    })
                    .count();
            }
        }
    }
    total
}

/// Strips excess explicit breakpoints above `limit` in TS order: messages -> system -> tools.
pub fn enforce_cache_control_limit(doc: &mut JsonDoc, limit: usize) {
    let total = count_explicit_breakpoints(doc);
    if total <= limit {
        return;
    }
    let mut excess = total - limit;
    if let Some(msgs) = doc.get_mut("messages").and_then(JsonValue::as_array_mut) {
        for m in msgs.iter_mut() {
            if excess == 0 {
                break;
            }
            if let Some(blocks) = m
                .as_object_mut()
                .and_then(|o| o.get_mut("content"))
                .and_then(JsonValue::as_array_mut)
            {
                for b in blocks.iter_mut() {
                    if excess == 0 {
                        break;
                    }
                    if let Some(o) = b.as_object_mut()
                        && o.remove("cache_control").is_some()
                    {
                        excess -= 1;
                    }
                }
            }
        }
    }
    for section in ["system", "tools"] {
        if excess == 0 {
            break;
        }
        if let Some(arr) = doc.get_mut(section).and_then(JsonValue::as_array_mut) {
            for b in arr.iter_mut() {
                if excess == 0 {
                    break;
                }
                if let Some(o) = b.as_object_mut()
                    && o.remove("cache_control").is_some()
                {
                    excess -= 1;
                }
            }
        }
    }
}

/// Demotes any `ttl: "1h"` breakpoint that appears after a 5-minute (no-ttl / `"5m"`) breakpoint.
pub fn normalize_ttl_ordering(doc: &mut JsonDoc) {
    let mut seen_short = false;
    let mut visit = |obj: &mut JsonObject| {
        if let Some(cc) = obj
            .get_mut("cache_control")
            .and_then(JsonValue::as_object_mut)
        {
            if cc.get("ttl").and_then(JsonValue::as_str) != Some("1h") {
                seen_short = true;
            } else if seen_short {
                cc.remove("ttl");
            }
        }
    };
    for section in ["tools", "system"] {
        if let Some(arr) = doc.get_mut(section).and_then(JsonValue::as_array_mut) {
            for b in arr.iter_mut() {
                if let Some(o) = b.as_object_mut() {
                    visit(o);
                }
            }
        }
    }
    if let Some(msgs) = doc.get_mut("messages").and_then(JsonValue::as_array_mut) {
        for m in msgs.iter_mut() {
            if let Some(blocks) = m
                .as_object_mut()
                .and_then(|o| o.get_mut("content"))
                .and_then(JsonValue::as_array_mut)
            {
                for b in blocks.iter_mut() {
                    if let Some(o) = b.as_object_mut() {
                        visit(o);
                    }
                }
            }
        }
    }
}
