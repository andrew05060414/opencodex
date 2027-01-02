//! WorkBuddy-AI and Command-Code pure Layer-1 wire codecs, schema normalizer,
//! refusal classifier, and remote-request metadata isolation policy matching
//! `src/adapters/workbuddy.ts`, `src/adapters/workbuddy-schema.ts`,
//! `src/providers/workbuddy.ts`, and `src/adapters/command-code.ts` (P15-42).

use std::collections::BTreeSet;
use std::fmt;

use crate::json_doc::{JsonDoc, JsonObject, JsonValue};

pub use crate::vendor_streams::command_code_stream::{
    COMMAND_CODE_MAX_LINE_BYTES, COMMAND_CODE_MAX_PENDING_TOOL_CALLS, CommandCodeStreamDecoder,
    CommandCodeStreamError, CommandCodeStreamEvent, CommandCodeUsage,
};
pub use crate::vendor_streams::remote_policy::{
    REMOTE_POLICY_MAX_DEPTH, RemoteRequestPolicyError, validate_remote_request_policy,
};

pub const COMMAND_CODE_REFUSAL_MAX_BYTES: usize = 8 * 1024;

pub const WORKBUDDY_ORIGIN: &str = "https://www.workbuddy.ai";
pub const WORKBUDDY_BASE_URL: &str = "https://www.workbuddy.ai/v2";
pub const WORKBUDDY_SCHEMA_MAX_DEPTH: usize = 64;
pub const WORKBUDDY_HEADER_MAX_LEN: usize = 1_024;
pub const WORKBUDDY_TOKEN_MAX_LEN: usize = 32_768;

const SCHEMA_MAPS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
const SCHEMA_LISTS: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];
const SCHEMA_VALUES: [&str; 9] = [
    "items",
    "additionalProperties",
    "unevaluatedProperties",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "propertyNames",
];
const JSON_TYPES: [&str; 7] = [
    "string", "number", "integer", "boolean", "object", "array", "null",
];

/// Local workspace/git metadata keys are enforced in `remote_policy`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkBuddyPolicyError {
    InvalidDestination,
    InvalidHeaderValue { field: &'static str },
    SchemaDepthExceeded { max_depth: usize },
}

impl fmt::Display for WorkBuddyPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDestination => {
                write!(
                    f,
                    "WorkBuddy AI credentials require https://www.workbuddy.ai/v2"
                )
            }
            Self::InvalidHeaderValue { field } => {
                write!(f, "WorkBuddy AI header `{field}` is invalid")
            }
            Self::SchemaDepthExceeded { max_depth } => {
                write!(
                    f,
                    "WorkBuddy AI tool schema exceeds maximum depth ({max_depth})"
                )
            }
        }
    }
}

impl std::error::Error for WorkBuddyPolicyError {}

/// Hard-lock WorkBuddy destination to `https://www.workbuddy.ai` with `/`, `/v2`, or `/v2/chat/completions`.
pub fn validate_workbuddy_destination(base_url: &str) -> Result<(), WorkBuddyPolicyError> {
    let Some(rest) = base_url.trim().strip_prefix("https://") else {
        return Err(WorkBuddyPolicyError::InvalidDestination);
    };
    if rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return Err(WorkBuddyPolicyError::InvalidDestination);
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if !authority.eq_ignore_ascii_case("www.workbuddy.ai") {
        return Err(WorkBuddyPolicyError::InvalidDestination);
    }
    if !matches!(
        path.trim_end_matches('/'),
        "" | "/v2" | "/v2/chat/completions"
    ) {
        return Err(WorkBuddyPolicyError::InvalidDestination);
    }
    Ok(())
}

/// Printable non-whitespace ASCII header check matching `workBuddyHeaderValue`.
pub fn is_valid_workbuddy_header_value(value: &str, max_len: usize) -> bool {
    !value.is_empty() && value.len() <= max_len && value.bytes().all(|b| (0x21..=0x7E).contains(&b))
}

/// Fixed diagnostic message for WorkBuddy error codes (never echoes raw secrets).
pub fn format_workbuddy_error(status: u16, payload: &str) -> String {
    let code = JsonDoc::parse_str(payload).ok().and_then(|doc| {
        match doc.root().as_object()?.get("code")? {
            JsonValue::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
            JsonValue::String(s) => s.as_str()?.trim().parse::<i64>().ok(),
            _ => None,
        }
    });
    match code {
        Some(11128) => "WorkBuddy AI rejected this client channel (11128).".to_owned(),
        Some(11140) => {
            "WorkBuddy AI restricted this account (11140); contact WorkBuddy support.".to_owned()
        }
        Some(14018) => "WorkBuddy AI credits exhausted (14018).".to_owned(),
        _ => format!("WorkBuddy AI request failed (HTTP {status})."),
    }
}

/// Normalize a JSON schema for WorkBuddy's tool parameter contract with depth cap 64.
pub fn normalize_workbuddy_tool_parameters(
    value: &JsonValue,
) -> Result<JsonObject, WorkBuddyPolicyError> {
    let mut out = normalize_schema(value, 0)?;
    let mut properties = out
        .get("properties")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let mut required = BTreeSet::new();
    if let Some(req) = out.get("required").and_then(JsonValue::as_array) {
        for item in req {
            if let Some(s) = item.as_str() {
                required.insert(s.to_owned());
            }
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(mut removed) = out.remove(key)
            && let Some(variants) = removed.as_array_mut().map(std::mem::take)
        {
            for variant in variants {
                if let Some(row) = variant.as_object() {
                    if let Some(row_props) = row.get("properties").and_then(JsonValue::as_object) {
                        for (prop_k, prop_v) in row_props.iter() {
                            properties.set(prop_k.into_owned(), prop_v.clone());
                        }
                    }
                    if key == "allOf"
                        && let Some(row_req) = row.get("required").and_then(JsonValue::as_array)
                    {
                        for field in row_req {
                            if let Some(s) = field.as_str() {
                                required.insert(s.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    out.set("type", JsonValue::from("object"));
    out.set("properties", JsonValue::Object(properties));
    if !required.is_empty() {
        out.set(
            "required",
            JsonValue::Array(required.into_iter().map(JsonValue::from).collect()),
        );
    }
    Ok(out)
}

fn normalize_schema(value: &JsonValue, depth: usize) -> Result<JsonObject, WorkBuddyPolicyError> {
    if depth > WORKBUDDY_SCHEMA_MAX_DEPTH {
        return Err(WorkBuddyPolicyError::SchemaDepthExceeded {
            max_depth: WORKBUDDY_SCHEMA_MAX_DEPTH,
        });
    }
    if value.as_bool() == Some(false) {
        let mut not_obj = JsonObject::new();
        not_obj.set("not", JsonValue::Object(JsonObject::new()));
        return Ok(not_obj);
    }
    let Some(input) = value.as_object() else {
        return Ok(JsonObject::new());
    };
    let mut out = input.clone();
    for (key, child) in input.iter() {
        let Some(key_str) = key.as_str() else {
            continue;
        };
        if SCHEMA_MAPS.contains(&key_str)
            && let Some(map_obj) = child.as_object()
        {
            let mut next_map = JsonObject::new();
            for (name, schema) in map_obj.iter() {
                next_map.set(
                    name.into_owned(),
                    JsonValue::Object(normalize_schema(schema, depth + 1)?),
                );
            }
            out.set(key_str, JsonValue::Object(next_map));
        } else if SCHEMA_LISTS.contains(&key_str)
            && let Some(list) = child.as_array()
        {
            let mut next_list = Vec::with_capacity(list.len());
            for schema in list {
                next_list.push(JsonValue::Object(normalize_schema(schema, depth + 1)?));
            }
            out.set(key_str, JsonValue::Array(next_list));
        } else if SCHEMA_VALUES.contains(&key_str) {
            if matches!(key_str, "additionalProperties" | "unevaluatedProperties")
                && child.as_bool().is_some()
            {
                continue;
            }
            if key_str == "items"
                && let Some(tuple) = child.as_array()
            {
                let mut variants = Vec::with_capacity(tuple.len());
                for schema in tuple {
                    variants.push(JsonValue::Object(normalize_schema(schema, depth + 1)?));
                }
                let mut any_of = JsonObject::new();
                any_of.set("anyOf", JsonValue::Array(variants));
                out.set("items", JsonValue::Object(any_of));
            } else {
                out.set(
                    key_str,
                    JsonValue::Object(normalize_schema(child, depth + 1)?),
                );
            }
        }
    }
    normalize_schema_scalars(&mut out);
    Ok(out)
}

fn normalize_schema_scalars(out: &mut JsonObject) {
    if let Some(pat) = out.get("pattern").and_then(JsonValue::as_str) {
        out.set("pattern", JsonValue::from(escape_null_in_pattern(pat)));
    }
    if out.contains_key("required") && out.get("required").and_then(JsonValue::as_array).is_none() {
        out.remove("required");
    }
    if let Some(ty) = out.get("type").and_then(JsonValue::as_str) {
        let lower = ty.to_ascii_lowercase();
        if JSON_TYPES.contains(&lower.as_str()) {
            out.set("type", JsonValue::from(lower));
        } else {
            out.remove("type");
        }
    }
    if let Some(enum_items) = out
        .get("enum")
        .and_then(JsonValue::as_array)
        .map(|a| a.to_vec())
    {
        if enum_items.is_empty() {
            out.remove("enum");
        } else if !out.contains_key("type") {
            let mut groups: Vec<(&'static str, Vec<JsonValue>)> = Vec::new();
            for item in enum_items {
                let kind = json_value_type_name(&item);
                if let Some((_, bucket)) = groups.iter_mut().find(|(k, _)| *k == kind) {
                    bucket.push(item);
                } else {
                    groups.push((kind, vec![item]));
                }
            }
            if groups.len() == 1 {
                out.set("type", JsonValue::from(groups[0].0));
            } else {
                let mut branches = Vec::with_capacity(groups.len());
                for (kind, values) in groups {
                    let mut branch = JsonObject::new();
                    branch.set("type", JsonValue::from(kind));
                    branch.set("enum", JsonValue::Array(values));
                    branches.push(JsonValue::Object(branch));
                }
                let mut union = JsonObject::new();
                union.set("anyOf", JsonValue::Array(branches));
                let mut all_of = out
                    .get("allOf")
                    .and_then(JsonValue::as_array)
                    .map(|a| a.to_vec())
                    .unwrap_or_default();
                all_of.push(JsonValue::Object(union));
                out.set("allOf", JsonValue::Array(all_of));
                out.remove("enum");
            }
        }
    }
}

fn escape_null_in_pattern(pattern: &str) -> String {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'\\' {
                out.push_str("\\\\");
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'0' && !bytes.get(i + 2).is_some_and(|b| b.is_ascii_digit()) {
                out.push_str("\\u0000");
                i += 2;
                continue;
            }
        }
        let ch = pattern[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn json_value_type_name(v: &JsonValue) -> &'static str {
    match v {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

/// Command-Code refusal normalization verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandCodeRefusal {
    PassThrough,
    InsufficientCredits {
        rewritten_status: u16,
    },
    ModelNotInPlan {
        rewritten_status: u16,
    },
    UpgradeRequired {
        rewritten_status: u16,
        min_version: Option<String>,
    },
}

/// Classify Command-Code HTTP refusal envelopes matching `normalizeCommandCodeRefusal`.
pub fn classify_command_code_refusal(status: u16, oauth: bool, body: &str) -> CommandCodeRefusal {
    if body.len() > COMMAND_CODE_REFUSAL_MAX_BYTES {
        return CommandCodeRefusal::PassThrough;
    }
    let Ok(doc) = JsonDoc::parse_str(body) else {
        return CommandCodeRefusal::PassThrough;
    };
    let Some(root) = doc.root().as_object() else {
        return CommandCodeRefusal::PassThrough;
    };
    if root.get("success").and_then(JsonValue::as_bool) != Some(false) {
        return CommandCodeRefusal::PassThrough;
    }
    let Some(err) = root.get("error").and_then(JsonValue::as_object) else {
        return CommandCodeRefusal::PassThrough;
    };
    let code = err.get("code").and_then(JsonValue::as_str);
    let message = err.get("message").and_then(JsonValue::as_str);

    if oauth
        && status == 400
        && code == Some("BAD_REQUEST")
        && message
            .is_some_and(|m| m.starts_with("You have insufficient credits to make this request."))
    {
        return CommandCodeRefusal::InsufficientCredits {
            rewritten_status: 429,
        };
    }
    if status == 403
        && code == Some("FORBIDDEN")
        && message.is_some_and(|m| m == "MODEL_NOT_IN_PLAN" || m.starts_with("MODEL_NOT_IN_PLAN:"))
    {
        return CommandCodeRefusal::ModelNotInPlan {
            rewritten_status: 400,
        };
    }
    if status == 403 && code == Some("upgrade_required") {
        let min_version = err
            .get("minVersion")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|v| v.len() <= 32 && is_valid_command_code_semver(v))
            .map(str::to_owned);
        return CommandCodeRefusal::UpgradeRequired {
            rewritten_status: 400,
            min_version,
        };
    }
    CommandCodeRefusal::PassThrough
}

fn is_valid_command_code_semver(version: &str) -> bool {
    let (core, pre) = match version.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (version, None),
    };
    let core_parts: Vec<&str> = core.split('.').collect();
    if core_parts.len() != 3 || !core_parts.iter().all(|p| is_canonical_uint(p)) {
        return false;
    }
    if let Some(prerelease) = pre {
        let mut segments = prerelease.split('.');
        let Some(channel) = segments.next() else {
            return false;
        };
        if !matches!(
            channel.to_ascii_lowercase().as_str(),
            "alpha" | "beta" | "rc" | "canary" | "dev" | "nightly" | "preview"
        ) {
            return false;
        }
        if !segments.all(is_canonical_uint) {
            return false;
        }
    }
    true
}

fn is_canonical_uint(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s.len() == 1 || !s.starts_with('0'))
}
