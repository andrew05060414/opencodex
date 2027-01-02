//! Google tool schema loss reporting, `$ref` resolution, and constraint accounting.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const GOOGLE_TOOL_SCHEMA_LOSS_COUNT_LIMIT: u16 = 255;
pub const MAX_SCHEMA_DEPTH: usize = 24;
pub const MAX_DEREF_DEPTH: usize = 16;
pub const MAX_SCHEMA_NODES: usize = 1024;

const NUMERIC_BOUND_KEYS: [&str; 4] =
    ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"];
const SIZE_BOUND_KEYS: [&str; 6] = [
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
];
const UNSUPPORTED_CONSTRAINT_KEYS: [&str; 20] = [
    "allOf",
    "oneOf",
    "not",
    "multipleOf",
    "pattern",
    "$dynamicRef",
    "$recursiveRef",
    "additionalProperties",
    "additionalItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "patternProperties",
    "propertyNames",
    "unevaluatedProperties",
    "unevaluatedItems",
];
const CONDITIONAL_KEYS: [&str; 3] = ["if", "then", "else"];
const MERGED_SCHEMA_KEYS: [&str; 10] = [
    "type",
    "nullable",
    "description",
    "format",
    "enum",
    "const",
    "properties",
    "items",
    "required",
    "anyOf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GoogleToolSchemaEndpointClass {
    AiStudio,
    Vertex,
    CloudCodeAssist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GoogleToolSchemaPolicy {
    Compatible,
    RejectLossy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoogleToolSchemaProfile {
    pub endpoint_class: GoogleToolSchemaEndpointClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GoogleToolSchemaLossCategory {
    EnumValueFiltered,
    EnumConstraintDropped,
    ConstValueFiltered,
    NumericBoundDropped,
    SizeBoundDropped,
    TypeUnionCollapsed,
    UnsupportedTypeWidened,
    NullabilityOverridden,
    ConditionalDropped,
    TuplePrefixDropped,
    RefOverlayReplaced,
    UnionSiblingReplaced,
    RootObjectCoerced,
    UnionWidened,
    RecursiveRefWidened,
    DereferenceLimitWidened,
    DepthLimitWidened,
    NodeBudgetWidened,
    RepairOpenedSchema,
    UnsupportedConstraintDropped,
    InvalidSchemaWidened,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleToolSchemaLossReport {
    pub version: u8,
    pub endpoint_class: GoogleToolSchemaEndpointClass,
    pub lossy: bool,
    pub truncated: bool,
    pub uncertain_comparisons: u16,
    pub categories: BTreeMap<GoogleToolSchemaLossCategory, u16>,
}

impl GoogleToolSchemaLossReport {
    pub fn new(profile: GoogleToolSchemaProfile) -> Self {
        Self {
            version: 1,
            endpoint_class: profile.endpoint_class,
            lossy: false,
            truncated: false,
            uncertain_comparisons: 0,
            categories: BTreeMap::new(),
        }
    }

    pub fn add_loss(&mut self, category: GoogleToolSchemaLossCategory, amount: usize) {
        if amount == 0 {
            return;
        }
        self.lossy = true;
        let current = *self.categories.get(&category).unwrap_or(&0) as usize;
        let next = current.saturating_add(amount);
        let limit = GOOGLE_TOOL_SCHEMA_LOSS_COUNT_LIMIT as usize;
        if next >= limit {
            self.categories
                .insert(category, GOOGLE_TOOL_SCHEMA_LOSS_COUNT_LIMIT);
            if next > limit {
                self.truncated = true;
            }
        } else {
            self.categories.insert(category, next as u16);
        }
    }
}

pub(crate) fn collect_defs<'a>(root: &'a Value, defs: &mut HashMap<String, &'a Value>) {
    let Some(obj) = root.as_object() else {
        return;
    };
    for bag in ["$defs", "definitions"] {
        if let Some(group) = obj.get(bag).and_then(Value::as_object) {
            for (name, value) in group {
                defs.entry(name.clone()).or_insert(value);
            }
        }
    }
}

fn percent_decode_uri_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn resolve_ref<'a>(
    reference: &str,
    defs: &HashMap<String, &'a Value>,
    root: &'a Value,
) -> Option<&'a Value> {
    if let Some(raw_name) = reference
        .strip_prefix("#/$defs/")
        .or_else(|| reference.strip_prefix("#/definitions/"))
        && let Some(decoded) =
            percent_decode_uri_component(&raw_name.replace("~1", "/").replace("~0", "~"))
        && let Some(found) = defs.get(&decoded)
    {
        return Some(*found);
    }
    let rest = reference.strip_prefix("#/")?;
    let decoded = percent_decode_uri_component(rest)?;
    let mut node = root;
    for part in decoded.split('/') {
        let segment = part.replace("~1", "/").replace("~0", "~");
        if let Some(arr) = node.as_array() {
            let idx = segment.parse::<usize>().ok()?;
            node = arr.get(idx)?;
        } else if let Some(obj) = node.as_object() {
            node = obj.get(&segment)?;
        } else {
            return None;
        }
    }
    Some(node)
}

pub(crate) fn report_dropped_constraints(
    node: &Map<String, Value>,
    report: &mut GoogleToolSchemaLossReport,
) {
    let numeric = NUMERIC_BOUND_KEYS
        .iter()
        .filter(|&&k| node.contains_key(k))
        .count();
    report.add_loss(GoogleToolSchemaLossCategory::NumericBoundDropped, numeric);

    let size = SIZE_BOUND_KEYS
        .iter()
        .filter(|&&k| {
            let Some(v) = node.get(k) else {
                return false;
            };
            !(matches!(k, "minLength" | "minItems" | "minProperties") && v.as_u64() == Some(0))
        })
        .count();
    report.add_loss(GoogleToolSchemaLossCategory::SizeBoundDropped, size);

    let unsupported = UNSUPPORTED_CONSTRAINT_KEYS
        .iter()
        .filter(|&&k| {
            let Some(v) = node.get(k) else {
                return false;
            };
            if k == "additionalProperties" && v == &Value::Bool(true) {
                return false;
            }
            !(k == "uniqueItems" && v == &Value::Bool(false))
        })
        .count();
    report.add_loss(
        GoogleToolSchemaLossCategory::UnsupportedConstraintDropped,
        unsupported,
    );

    let conditionals = CONDITIONAL_KEYS
        .iter()
        .filter(|&&k| node.contains_key(k))
        .count();
    report.add_loss(
        GoogleToolSchemaLossCategory::ConditionalDropped,
        conditionals,
    );

    if let Some(prefix) = node.get("prefixItems")
        && !prefix.as_array().is_some_and(Vec::is_empty)
    {
        report.add_loss(GoogleToolSchemaLossCategory::TuplePrefixDropped, 1);
    }
}

pub(crate) fn compare_merged_value_equal(key: &str, left: &Value, right: &Value) -> bool {
    if key == "enum"
        && let (Some(l_arr), Some(r_arr)) = (left.as_array(), right.as_array())
    {
        let mut l_uniq: Vec<&Value> = Vec::new();
        for v in l_arr {
            if !l_uniq.contains(&v) {
                l_uniq.push(v);
            }
        }
        let mut r_uniq: Vec<&Value> = Vec::new();
        for v in r_arr {
            if !r_uniq.contains(&v) {
                r_uniq.push(v);
            }
        }
        return l_uniq.len() == r_uniq.len() && l_uniq.iter().all(|v| r_uniq.contains(v));
    }
    if key == "required"
        && let (Some(l_arr), Some(r_arr)) = (left.as_array(), right.as_array())
        && l_arr.iter().all(Value::is_string)
        && r_arr.iter().all(Value::is_string)
    {
        let l_set: HashSet<&str> = l_arr.iter().filter_map(Value::as_str).collect();
        let r_set: HashSet<&str> = r_arr.iter().filter_map(Value::as_str).collect();
        return l_set == r_set;
    }
    if key == "type" {
        let collect_types = |v: &Value| -> Option<HashSet<String>> {
            let items: Vec<&Value> = match v.as_array() {
                Some(arr) => arr.iter().collect(),
                None => vec![v],
            };
            if !items.iter().all(|x| x.is_string()) {
                return None;
            }
            Some(
                items
                    .into_iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_ascii_lowercase())
                    .collect(),
            )
        };
        if let (Some(ls), Some(rs)) = (collect_types(left), collect_types(right)) {
            return ls == rs;
        }
    }
    left == right
}

pub(crate) fn merge_ref_target(
    target: &Map<String, Value>,
    overlay: &Map<String, Value>,
    report: &mut GoogleToolSchemaLossReport,
) -> (Map<String, Value>, Option<usize>) {
    let mut merged = Map::new();
    let mut enum_filter_override = None;
    if let Some(inner_ref) = target.get("$ref") {
        merged.insert("$ref".to_owned(), inner_ref.clone());
    }
    for &key in &MERGED_SCHEMA_KEYS {
        if let Some(ov) = overlay.get(key) {
            if key != "description"
                && let Some(tv) = target.get(key)
            {
                if key == "enum"
                    && let (Some(t_arr), Some(o_arr)) = (tv.as_array(), ov.as_array())
                {
                    let target_strings: HashSet<&str> =
                        t_arr.iter().filter_map(Value::as_str).collect();
                    if o_arr
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|s| !target_strings.contains(s))
                    {
                        report.add_loss(GoogleToolSchemaLossCategory::RefOverlayReplaced, 1);
                    }
                    let mut filtered_non_str = 0usize;
                    let mut seen_non_str: Vec<&Value> = Vec::new();
                    for item in o_arr.iter().filter(|v| !v.is_string()) {
                        if !seen_non_str.contains(&item) {
                            seen_non_str.push(item);
                            if t_arr.contains(item) {
                                filtered_non_str += 1;
                            }
                        }
                    }
                    report.add_loss(
                        GoogleToolSchemaLossCategory::EnumValueFiltered,
                        filtered_non_str,
                    );
                    enum_filter_override = Some(0);
                } else if !compare_merged_value_equal(key, ov, tv) {
                    report.add_loss(GoogleToolSchemaLossCategory::RefOverlayReplaced, 1);
                }
            }
            merged.insert(key.to_owned(), ov.clone());
        } else if let Some(tv) = target.get(key) {
            merged.insert(key.to_owned(), tv.clone());
        }
    }
    (merged, enum_filter_override)
}
