//! Google / Vertex / Cloud Code Assist tool schema sanitizer.
//!
//! Authority: `src/adapters/google-tool-schema.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

pub use super::google_schema_ref::{
    GOOGLE_TOOL_SCHEMA_LOSS_COUNT_LIMIT, GoogleToolSchemaEndpointClass,
    GoogleToolSchemaLossCategory, GoogleToolSchemaLossReport, GoogleToolSchemaPolicy,
    GoogleToolSchemaProfile, MAX_DEREF_DEPTH, MAX_SCHEMA_DEPTH, MAX_SCHEMA_NODES,
};
use super::google_schema_ref::{
    collect_defs, compare_merged_value_equal, merge_ref_target, report_dropped_constraints,
    resolve_ref,
};

const ALLOWED_TYPES: [&str; 6] = ["string", "integer", "number", "boolean", "array", "object"];
const RETAINED_UNION_KEYS: [&str; 7] = [
    "type",
    "nullable",
    "format",
    "enum",
    "properties",
    "items",
    "required",
];

#[derive(Debug, Clone, PartialEq)]
pub struct GoogleToolSchemaSanitizeResult {
    pub parameters: Map<String, Value>,
    pub loss_report: GoogleToolSchemaLossReport,
}

struct SanitizeState<'a> {
    root: &'a Value,
    defs: HashMap<String, &'a Value>,
    active_refs: HashSet<String>,
    remaining_nodes: usize,
    budget_reported: bool,
    report: GoogleToolSchemaLossReport,
}

impl<'a> SanitizeState<'a> {
    fn report_budget(&mut self) {
        if !self.budget_reported {
            self.budget_reported = true;
            self.report
                .add_loss(GoogleToolSchemaLossCategory::NodeBudgetWidened, 1);
        }
    }
}

enum SanitizeOutcome {
    Schema(Map<String, Value>),
    BudgetExhausted,
}

pub fn sanitize_gemini_tool_parameters_with_policy(
    parameters: Option<&Value>,
    profile: GoogleToolSchemaProfile,
    policy: GoogleToolSchemaPolicy,
) -> Result<GoogleToolSchemaSanitizeResult, GoogleToolSchemaLossReport> {
    let result = sanitize_gemini_tool_parameters_with_report(parameters, profile);
    if policy == GoogleToolSchemaPolicy::RejectLossy && result.loss_report.lossy {
        return Err(result.loss_report);
    }
    Ok(result)
}

pub fn sanitize_gemini_tool_parameters_with_report(
    parameters: Option<&Value>,
    profile: GoogleToolSchemaProfile,
) -> GoogleToolSchemaSanitizeResult {
    let report = GoogleToolSchemaLossReport::new(profile);
    let Some(root_val) = parameters else {
        let mut out = Map::new();
        out.insert("type".to_owned(), Value::String("object".to_owned()));
        out.insert("properties".to_owned(), Value::Object(Map::new()));
        return GoogleToolSchemaSanitizeResult {
            parameters: out,
            loss_report: report,
        };
    };

    let mut defs = HashMap::new();
    collect_defs(root_val, &mut defs);
    let mut state = SanitizeState {
        root: root_val,
        defs,
        active_refs: HashSet::new(),
        remaining_nodes: MAX_SCHEMA_NODES,
        budget_reported: false,
        report,
    };

    if let Some(obj) = root_val.as_object() {
        for bag in ["$defs", "definitions"] {
            if let Some(v) = obj.get(bag)
                && !v.is_object()
            {
                state
                    .report
                    .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
            }
        }
    }

    let mut root = match sanitize_schema(root_val, 0, 0, false, None, &mut state) {
        SanitizeOutcome::Schema(map) => map,
        SanitizeOutcome::BudgetExhausted => Map::new(),
    };

    if root.get("type").and_then(Value::as_str) != Some("object") {
        state
            .report
            .add_loss(GoogleToolSchemaLossCategory::RootObjectCoerced, 1);
    }
    root.insert("type".to_owned(), Value::String("object".to_owned()));
    if !root.get("properties").is_some_and(Value::is_object) {
        root.insert("properties".to_owned(), Value::Object(Map::new()));
    }

    GoogleToolSchemaSanitizeResult {
        parameters: root,
        loss_report: state.report,
    }
}

fn normalize_type(
    value: Option<&Value>,
    out: &mut Map<String, Value>,
    preserve_null_type: bool,
    report: &mut GoogleToolSchemaLossReport,
) {
    let Some(value) = value else {
        return;
    };
    let candidates: Vec<&Value> = match value.as_array() {
        Some(arr) => arr.iter().collect(),
        None => vec![value],
    };
    let mut saw_null = false;
    let mut non_null = HashSet::new();
    let mut unsupported = 0usize;
    if value.as_array().is_some_and(Vec::is_empty) {
        unsupported += 1;
    }
    for candidate in candidates {
        let Some(raw) = candidate.as_str() else {
            unsupported += 1;
            continue;
        };
        let lowered = raw.to_ascii_lowercase();
        if lowered == "null" {
            saw_null = true;
        } else if ALLOWED_TYPES.contains(&lowered.as_str()) {
            if !out.contains_key("type") {
                out.insert("type".to_owned(), Value::String(lowered.clone()));
            }
            non_null.insert(lowered);
        } else {
            unsupported += 1;
        }
    }
    report.add_loss(
        GoogleToolSchemaLossCategory::UnsupportedTypeWidened,
        unsupported,
    );
    if non_null.len() > 1 {
        report.add_loss(GoogleToolSchemaLossCategory::TypeUnionCollapsed, 1);
    }
    if saw_null {
        if out.contains_key("type") {
            out.insert("nullable".to_owned(), Value::Bool(true));
        } else if preserve_null_type {
            out.insert("type".to_owned(), Value::String("null".to_owned()));
        } else {
            out.insert("nullable".to_owned(), Value::Bool(true));
            report.add_loss(GoogleToolSchemaLossCategory::UnsupportedTypeWidened, 1);
        }
    }
}

fn sanitize_enum_values(
    values: &[Value],
    report: Option<&mut GoogleToolSchemaLossReport>,
    filtered_override: Option<usize>,
) -> Option<Vec<Value>> {
    let mut seen = HashSet::new();
    let mut strings = Vec::new();
    let mut string_count = 0usize;
    for v in values {
        if let Some(s) = v.as_str() {
            string_count += 1;
            if seen.insert(s.to_owned()) {
                strings.push(Value::String(s.to_owned()));
            }
        }
    }
    if let Some(report) = report {
        let filtered = filtered_override.unwrap_or(values.len().saturating_sub(string_count));
        report.add_loss(GoogleToolSchemaLossCategory::EnumValueFiltered, filtered);
    }
    (!strings.is_empty()).then_some(strings)
}

fn complete_array_items(
    mut out: Map<String, Value>,
    state: &mut SanitizeState<'_>,
) -> SanitizeOutcome {
    if out.get("type").and_then(Value::as_str) != Some("array") || out.contains_key("items") {
        return SanitizeOutcome::Schema(out);
    }
    if state.remaining_nodes == 0 {
        state.report_budget();
        return SanitizeOutcome::BudgetExhausted;
    }
    state.remaining_nodes -= 1;
    out.insert("items".to_owned(), json!({ "type": "string" }));
    SanitizeOutcome::Schema(out)
}

fn normalize_any_of(
    value: &Value,
    depth: usize,
    ref_depth: usize,
    state: &mut SanitizeState<'_>,
) -> Map<String, Value> {
    let Some(branches) = value.as_array().filter(|a| !a.is_empty()) else {
        state
            .report
            .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        return Map::new();
    };
    let mut schemas = Vec::with_capacity(branches.len());
    for branch in branches {
        if state.remaining_nodes == 0 {
            state.report_budget();
            return Map::new();
        }
        match sanitize_schema(branch, depth + 1, ref_depth, true, None, state) {
            SanitizeOutcome::Schema(map) => schemas.push(map),
            SanitizeOutcome::BudgetExhausted => return Map::new(),
        }
    }

    let non_null: Vec<&Map<String, Value>> = schemas
        .iter()
        .filter(|s| s.get("type").and_then(Value::as_str) != Some("null"))
        .collect();
    let null_only: Vec<&Map<String, Value>> = schemas
        .iter()
        .filter(|s| s.get("type").and_then(Value::as_str) == Some("null"))
        .collect();
    if non_null.len() == 1
        && !null_only.is_empty()
        && null_only.iter().all(|s| s.keys().all(|k| k == "type"))
    {
        let mut merged = non_null[0].clone();
        merged.insert("nullable".to_owned(), Value::Bool(true));
        return merged;
    }

    let first_type = schemas.first().and_then(|s| s.get("type"));
    let same_type = !schemas.is_empty() && schemas.iter().all(|s| s.get("type") == first_type);
    let enum_only = schemas.iter().all(|s| {
        s.get("enum").is_some_and(Value::is_array)
            && s.keys()
                .all(|k| k == "enum" || (first_type.is_some() && k == "type"))
    });
    if same_type && enum_only && first_type.and_then(Value::as_str) != Some("null") {
        let flat: Vec<Value> = schemas
            .iter()
            .filter_map(|s| s.get("enum").and_then(Value::as_array))
            .flat_map(|arr| arr.iter().cloned())
            .collect();
        if let Some(enum_vals) = sanitize_enum_values(&flat, None, None) {
            let mut out = Map::new();
            if let Some(t) = first_type.and_then(Value::as_str) {
                out.insert("type".to_owned(), Value::String(t.to_owned()));
            }
            out.insert("enum".to_owned(), Value::Array(enum_vals));
            return out;
        }
    }

    state
        .report
        .add_loss(GoogleToolSchemaLossCategory::UnionWidened, 1);
    Map::new()
}

fn sanitize_schema(
    node: &Value,
    depth: usize,
    ref_depth: usize,
    preserve_null_type: bool,
    enum_filter_override: Option<usize>,
    state: &mut SanitizeState<'_>,
) -> SanitizeOutcome {
    if state.remaining_nodes == 0 {
        state.report_budget();
        return SanitizeOutcome::BudgetExhausted;
    }
    state.remaining_nodes -= 1;
    if depth >= MAX_SCHEMA_DEPTH {
        state
            .report
            .add_loss(GoogleToolSchemaLossCategory::DepthLimitWidened, 1);
        return SanitizeOutcome::Schema(Map::new());
    }
    let Some(obj) = node.as_object() else {
        state
            .report
            .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        return SanitizeOutcome::Schema(Map::new());
    };

    report_dropped_constraints(obj, &mut state.report);

    if let Some(raw_ref) = obj.get("$ref") {
        if let Some(ref_str) = raw_ref.as_str() {
            if ref_depth >= MAX_DEREF_DEPTH {
                state
                    .report
                    .add_loss(GoogleToolSchemaLossCategory::DereferenceLimitWidened, 1);
            } else if let Some(target) =
                resolve_ref(ref_str, &state.defs, state.root).and_then(Value::as_object)
            {
                if state.active_refs.contains(ref_str) {
                    state
                        .report
                        .add_loss(GoogleToolSchemaLossCategory::RecursiveRefWidened, 1);
                    return SanitizeOutcome::Schema(Map::new());
                }
                state.active_refs.insert(ref_str.to_owned());
                report_dropped_constraints(target, &mut state.report);
                let (merged, merged_override) = merge_ref_target(target, obj, &mut state.report);
                let merged_val = Value::Object(merged);
                let res = sanitize_schema(
                    &merged_val,
                    depth,
                    ref_depth + 1,
                    preserve_null_type,
                    merged_override,
                    state,
                );
                state.active_refs.remove(ref_str);
                return res;
            } else {
                state
                    .report
                    .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
            }
        } else {
            state
                .report
                .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        }
    }

    let mut out = Map::new();
    normalize_type(
        obj.get("type"),
        &mut out,
        preserve_null_type,
        &mut state.report,
    );
    copy_scalar_keywords(obj, &mut out, &mut state.report);
    sanitize_enum_and_const(obj, &mut out, enum_filter_override, &mut state.report);
    sanitize_properties_and_required(obj, &mut out, depth, ref_depth, state);

    if state.remaining_nodes == 0 {
        if obj.contains_key("items") || obj.contains_key("anyOf") {
            state.report_budget();
        }
        return complete_array_items(out, state);
    }

    if let Some(items_val) = obj.get("items") {
        if items_val.is_array() {
            state
                .report
                .add_loss(GoogleToolSchemaLossCategory::TuplePrefixDropped, 1);
        } else if items_val.is_object() {
            if let SanitizeOutcome::Schema(items_map) =
                sanitize_schema(items_val, depth + 1, ref_depth, false, None, state)
            {
                out.insert("items".to_owned(), Value::Object(items_map));
            }
        } else {
            state
                .report
                .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        }
    }

    if state.remaining_nodes == 0 {
        if obj.contains_key("anyOf") {
            state.report_budget();
        }
        return complete_array_items(out, state);
    }

    if let Some(any_of) = obj.get("anyOf") {
        let normalized = normalize_any_of(any_of, depth, ref_depth, state);
        for &key in &RETAINED_UNION_KEYS {
            if let (Some(existing), Some(replacement)) = (out.get(key), normalized.get(key))
                && !compare_merged_value_equal(key, existing, replacement)
            {
                state
                    .report
                    .add_loss(GoogleToolSchemaLossCategory::UnionSiblingReplaced, 1);
            }
        }
        for (k, v) in normalized {
            out.insert(k, v);
        }
    }

    complete_array_items(out, state)
}

fn copy_scalar_keywords(
    obj: &Map<String, Value>,
    out: &mut Map<String, Value>,
    report: &mut GoogleToolSchemaLossReport,
) {
    let type_has_null = obj.get("type").is_some_and(|t| match t {
        Value::String(s) => s.eq_ignore_ascii_case("null"),
        Value::Array(arr) => arr
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("null"))),
        _ => false,
    });
    if let Some(nullable) = obj.get("nullable") {
        if let Some(b) = nullable.as_bool() {
            if !b && type_has_null {
                report.add_loss(GoogleToolSchemaLossCategory::NullabilityOverridden, 1);
            }
            out.insert("nullable".to_owned(), Value::Bool(b));
        } else {
            report.add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        }
    }
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        out.insert("description".to_owned(), Value::String(desc.to_owned()));
    }
    if let Some(fmt_val) = obj.get("format") {
        if let Some(s) = fmt_val.as_str() {
            out.insert("format".to_owned(), Value::String(s.to_owned()));
        } else {
            report.add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        }
    }
}

fn sanitize_enum_and_const(
    obj: &Map<String, Value>,
    out: &mut Map<String, Value>,
    enum_filter_override: Option<usize>,
    report: &mut GoogleToolSchemaLossReport,
) {
    if let Some(enum_val) = obj.get("enum") {
        if let Some(arr) = enum_val.as_array() {
            if arr.is_empty() {
                report.add_loss(GoogleToolSchemaLossCategory::EnumConstraintDropped, 1);
            }
        } else {
            report.add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        }
    }
    if let Some(const_val) = obj.get("const") {
        if let Some(const_str) = const_val.as_str() {
            if let Some(enum_val) = obj.get("enum") {
                let unique_strings: HashSet<&str> = enum_val
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if unique_strings.len() != 1 || !unique_strings.contains(const_str) {
                    report.add_loss(GoogleToolSchemaLossCategory::ConstValueFiltered, 1);
                }
            }
        } else {
            report.add_loss(GoogleToolSchemaLossCategory::ConstValueFiltered, 1);
        }
    }
    let source = obj
        .get("enum")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| {
            obj.get("const")
                .and_then(Value::as_str)
                .map(|s| vec![Value::String(s.to_owned())])
        });
    if let Some(vals) = source
        && let Some(clean) = sanitize_enum_values(&vals, Some(report), enum_filter_override)
    {
        out.insert("enum".to_owned(), Value::Array(clean));
    }
}

fn sanitize_properties_and_required(
    obj: &Map<String, Value>,
    out: &mut Map<String, Value>,
    depth: usize,
    ref_depth: usize,
    state: &mut SanitizeState<'_>,
) {
    if let Some(props_val) = obj.get("properties")
        && !props_val.is_object()
    {
        state
            .report
            .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
    }
    let mut sanitized_props: Option<Map<String, Value>> = None;
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let mut map = Map::new();
        for (name, prop_schema) in props {
            if state.remaining_nodes == 0 {
                state.report_budget();
                break;
            }
            match sanitize_schema(prop_schema, depth + 1, ref_depth, false, None, state) {
                SanitizeOutcome::Schema(m) => {
                    map.insert(name.clone(), Value::Object(m));
                }
                SanitizeOutcome::BudgetExhausted => break,
            }
        }
        sanitized_props = Some(map);
    }

    if let Some(req_val) = obj.get("required") {
        if let Some(req_arr) = req_val.as_array() {
            let mut seen = HashSet::new();
            let mut unique = Vec::new();
            let mut non_strings = 0usize;
            for item in req_arr {
                if let Some(s) = item.as_str() {
                    if seen.insert(s.to_owned()) {
                        unique.push(s.to_owned());
                    }
                } else {
                    non_strings += 1;
                }
            }
            state.report.add_loss(
                GoogleToolSchemaLossCategory::InvalidSchemaWidened,
                non_strings,
            );
            if let Some(ref props) = sanitized_props {
                let kept: Vec<Value> = unique
                    .iter()
                    .filter(|name| props.contains_key(name.as_str()))
                    .map(|name| Value::String(name.clone()))
                    .collect();
                state.report.add_loss(
                    GoogleToolSchemaLossCategory::UnsupportedConstraintDropped,
                    unique.len().saturating_sub(kept.len()),
                );
                if !kept.is_empty() {
                    out.insert("required".to_owned(), Value::Array(kept));
                }
            } else {
                state.report.add_loss(
                    GoogleToolSchemaLossCategory::UnsupportedConstraintDropped,
                    unique.len(),
                );
            }
        } else {
            state
                .report
                .add_loss(GoogleToolSchemaLossCategory::InvalidSchemaWidened, 1);
        }
    }

    if let Some(props) = sanitized_props {
        out.insert("properties".to_owned(), Value::Object(props));
    }
}
