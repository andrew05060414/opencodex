//! Core JSON Schema validator and final structured-output verifier for `claude-cli` (P15-24).

use std::collections::BTreeSet;

use serde_json::Value;

pub const CLAUDE_SCHEMA_MAX_BYTES: usize = 64 * 1024;
pub const CLAUDE_SCHEMA_MAX_DEPTH: usize = 24;
pub const CLAUDE_SCHEMA_MAX_NODES: usize = 2_048;
pub const CLAUDE_OUTPUT_MAX_BYTES: usize = 1_024 * 1024;
pub const CLAUDE_OUTPUT_MAX_DEPTH: usize = 64;
pub const CLAUDE_VALIDATOR_MAX_STEPS: usize = 200_000;

const CORE_TYPES: &[&str] = &[
    "string", "number", "boolean", "integer", "object", "array", "null",
];

const CORE_KEYWORDS: &[&str] = &[
    "type",
    "title",
    "description",
    "enum",
    "const",
    "properties",
    "required",
    "additionalProperties",
    "items",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredOutputError {
    pub message: String,
}

impl StructuredOutputError {
    fn schema(detail: impl AsRef<str>) -> Self {
        Self {
            message: format!(
                "Claude Code CLI does not support this structured output schema: {}.",
                detail.as_ref()
            ),
        }
    }

    fn output(detail: impl AsRef<str>) -> Self {
        Self {
            message: detail.as_ref().to_owned(),
        }
    }
}

#[derive(Default)]
struct SchemaWalkState {
    nodes: usize,
    literal_nodes: usize,
}

fn validate_literal(
    val: &Value,
    state: &mut SchemaWalkState,
    depth: usize,
) -> Result<(), StructuredOutputError> {
    if depth > CLAUDE_SCHEMA_MAX_DEPTH {
        return Err(StructuredOutputError::schema(
            "an enum or const value nests deeper than the supported schema limit",
        ));
    }
    state.literal_nodes += 1;
    if state.literal_nodes > CLAUDE_SCHEMA_MAX_NODES {
        return Err(StructuredOutputError::schema(
            "the schema exceeds the supported node limit",
        ));
    }
    match val {
        Value::Null | Value::Bool(_) | Value::String(_) | Value::Number(_) => Ok(()),
        Value::Array(items) => {
            for item in items {
                validate_literal(item, state, depth + 1)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for v in map.values() {
                validate_literal(v, state, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn validate_schema_node(
    node: &Value,
    state: &mut SchemaWalkState,
    depth: usize,
    is_root: bool,
) -> Result<(), StructuredOutputError> {
    let Some(obj) = node.as_object() else {
        return Err(StructuredOutputError::schema(
            "each schema node must be a JSON object",
        ));
    };
    if depth > CLAUDE_SCHEMA_MAX_DEPTH {
        return Err(StructuredOutputError::schema(
            "the schema nests deeper than the supported depth limit",
        ));
    }
    state.nodes += 1;
    if state.nodes > CLAUDE_SCHEMA_MAX_NODES {
        return Err(StructuredOutputError::schema(
            "the schema exceeds the supported node limit",
        ));
    }

    for key in obj.keys() {
        if !CORE_KEYWORDS.contains(&key.as_str()) {
            return Err(StructuredOutputError::schema(format!(
                "unsupported keyword \"{key}\""
            )));
        }
    }

    let Some(ty) = obj.get("type").and_then(Value::as_str) else {
        return Err(StructuredOutputError::schema(
            "each schema node must declare one supported type",
        ));
    };
    if !CORE_TYPES.contains(&ty) {
        return Err(StructuredOutputError::schema(
            "each schema node must declare one supported type",
        ));
    }
    if is_root && ty != "object" {
        return Err(StructuredOutputError::schema(
            "the root schema type must be object",
        ));
    }
    if let Some(title) = obj.get("title")
        && !title.is_string()
    {
        return Err(StructuredOutputError::schema("title must be a string"));
    }
    if let Some(desc) = obj.get("description")
        && !desc.is_string()
    {
        return Err(StructuredOutputError::schema(
            "description must be a string",
        ));
    }
    if let Some(enum_val) = obj.get("enum") {
        let Some(items) = enum_val.as_array() else {
            return Err(StructuredOutputError::schema(
                "enum must be a non-empty array",
            ));
        };
        if items.is_empty() {
            return Err(StructuredOutputError::schema(
                "enum must be a non-empty array",
            ));
        }
        for (i, item) in items.iter().enumerate() {
            validate_literal(item, state, 0)?;
            for other in &items[i + 1..] {
                if item == other {
                    return Err(StructuredOutputError::schema("enum values must be unique"));
                }
            }
        }
    }
    if let Some(const_val) = obj.get("const") {
        validate_literal(const_val, state, 0)?;
    }

    if ty == "object" {
        if let Some(props_val) = obj.get("properties") {
            let Some(props) = props_val.as_object() else {
                return Err(StructuredOutputError::schema(
                    "properties must be an object of schema nodes",
                ));
            };
            for prop_schema in props.values() {
                validate_schema_node(prop_schema, state, depth + 1, false)?;
            }
        }
        if let Some(req_val) = obj.get("required") {
            let Some(req) = req_val.as_array() else {
                return Err(StructuredOutputError::schema(
                    "required must be an array of property names",
                ));
            };
            let mut seen = BTreeSet::new();
            for entry in req {
                let Some(name) = entry.as_str() else {
                    return Err(StructuredOutputError::schema(
                        "required must be an array of property names",
                    ));
                };
                if !seen.insert(name) {
                    return Err(StructuredOutputError::schema(
                        "required property names must be unique",
                    ));
                }
            }
        }
        if let Some(add_props) = obj.get("additionalProperties")
            && add_props != &Value::Bool(false)
        {
            return Err(StructuredOutputError::schema(
                "additionalProperties supports only false",
            ));
        }
    } else if obj.contains_key("properties")
        || obj.contains_key("required")
        || obj.contains_key("additionalProperties")
    {
        return Err(StructuredOutputError::schema(
            "object keywords are only valid on object schemas",
        ));
    }

    if ty == "array" {
        if let Some(items_schema) = obj.get("items") {
            validate_schema_node(items_schema, state, depth + 1, false)?;
        }
    } else if obj.contains_key("items") {
        return Err(StructuredOutputError::schema(
            "items is only valid on array schemas",
        ));
    }

    Ok(())
}

pub fn validate_claude_core_schema(schema: &Value) -> Result<(), StructuredOutputError> {
    let serialized = serde_json::to_string(schema)
        .map_err(|e| StructuredOutputError::schema(format!("schema serialization failed: {e}")))?;
    if serialized.len() > CLAUDE_SCHEMA_MAX_BYTES {
        return Err(StructuredOutputError::schema(
            "the schema exceeds the 64 KiB size limit",
        ));
    }
    let mut state = SchemaWalkState::default();
    validate_schema_node(schema, &mut state, 0, true)
}

fn check_instance(
    schema: &Value,
    value: &Value,
    depth: usize,
    steps: &mut usize,
) -> Result<(), StructuredOutputError> {
    if depth > CLAUDE_OUTPUT_MAX_DEPTH {
        return Err(StructuredOutputError::output(
            "structured output exceeds maximum nesting depth",
        ));
    }
    *steps += 1;
    if *steps > CLAUDE_VALIDATOR_MAX_STEPS {
        return Err(StructuredOutputError::output(
            "structured output validation step limit exceeded",
        ));
    }
    let obj = schema
        .as_object()
        .ok_or_else(|| StructuredOutputError::output("invalid schema node"))?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| StructuredOutputError::output("schema node missing type"))?;

    let type_ok = match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    };
    if !type_ok {
        return Err(StructuredOutputError::output(format!(
            "structured output does not match expected type \"{ty}\""
        )));
    }
    if let Some(const_val) = obj.get("const")
        && value != const_val
    {
        return Err(StructuredOutputError::output(
            "structured output does not match const constraint",
        ));
    }
    if let Some(enum_items) = obj.get("enum").and_then(Value::as_array)
        && !enum_items.iter().any(|candidate| candidate == value)
    {
        return Err(StructuredOutputError::output(
            "structured output is not in allowed enum values",
        ));
    }
    if let Some(map) = value.as_object() {
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            for req in required {
                if let Some(req_name) = req.as_str()
                    && !map.contains_key(req_name)
                {
                    return Err(StructuredOutputError::output(format!(
                        "structured output missing required property \"{req_name}\""
                    )));
                }
            }
        }
        let disallow_extra = obj.get("additionalProperties") == Some(&Value::Bool(false));
        for (k, v) in map {
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                check_instance(prop_schema, v, depth + 1, steps)?;
            } else if disallow_extra {
                return Err(StructuredOutputError::output(format!(
                    "structured output contains disallowed property \"{k}\""
                )));
            }
        }
    } else if let Some(items) = value.as_array()
        && let Some(item_schema) = obj.get("items")
    {
        for item in items {
            check_instance(item_schema, item, depth + 1, steps)?;
        }
    }
    Ok(())
}

pub fn validate_claude_structured_output(
    schema: Option<&Value>,
    raw_text: &str,
) -> Result<Value, StructuredOutputError> {
    if raw_text.len() > CLAUDE_OUTPUT_MAX_BYTES {
        return Err(StructuredOutputError::output(
            "structured output exceeds maximum byte size",
        ));
    }
    let parsed: Value = serde_json::from_str(raw_text.trim())
        .map_err(|e| StructuredOutputError::output(format!("invalid structured JSON: {e}")))?;
    if let Some(schema_val) = schema {
        validate_claude_core_schema(schema_val)?;
        let mut steps = 0usize;
        check_instance(schema_val, &parsed, 0, &mut steps)?;
    } else if !parsed.is_object() {
        return Err(StructuredOutputError::output(
            "json_object structured output must be a JSON object",
        ));
    }
    Ok(parsed)
}
