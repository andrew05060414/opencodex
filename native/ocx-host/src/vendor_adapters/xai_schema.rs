//! xAI Grok CLI proxy root-union tool schema flattening.
//!
//! Authority: `src/adapters/xai-tool-schema.ts`, `src/adapters/xai-schema-analysis.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

const XAI_VARIANT_MERGE_KEYS: [&str; 9] = [
    "type",
    "properties",
    "required",
    "additionalProperties",
    "description",
    "title",
    "$comment",
    "$defs",
    "definitions",
];
const XAI_MAX_SCHEMA_DEPTH: usize = 64;
const XAI_MAX_SCHEMA_NODES: usize = 4_096;
const XAI_MAX_ROOT_VARIANTS: usize = 256;

/// Flattens root `oneOf`/`anyOf` object unions for `cli-chat-proxy.grok.com` matching TS
/// `normalizeXaiToolParameters`, returning `None` when a schema cannot be flattened losslessly.
pub fn normalize_xai_tool_parameters(parameters: &Value) -> Option<Map<String, Value>> {
    if !parameters.is_object() {
        return None;
    }
    let mut nodes = XAI_MAX_SCHEMA_NODES;
    let mut variants_budget = XAI_MAX_ROOT_VARIANTS;
    let mut stack = HashSet::new();
    let resolved = resolve_xai_refs(parameters, parameters, &mut nodes, &mut stack, 0)?;
    let mut root = resolved.as_object()?.clone();
    root.remove("$schema");

    let expansion = expand_xai_root(&Value::Object(root.clone()), &mut variants_budget, 0)?;
    if expansion.variants.len() == 1 {
        let only = expansion.variants.into_iter().next()?;
        return variant_is_concrete_object(&only).then_some(only);
    }
    if !expansion.variants.iter().all(variant_is_concrete_object)
        || !required_sets_match(&expansion.variants)
    {
        return None;
    }
    let add_props = merge_additional_properties(&expansion.variants)?;
    if !property_merge_is_lossless(&expansion.variants) {
        return None;
    }

    let mut prop_order: Vec<String> = Vec::new();
    let mut prop_values: HashMap<String, Vec<Value>> = HashMap::new();
    for variant in &expansion.variants {
        if let Some(props) = variant.get("properties").and_then(Value::as_object) {
            for (name, val) in props {
                if !prop_values.contains_key(name) {
                    prop_order.push(name.clone());
                }
                prop_values
                    .entry(name.clone())
                    .or_default()
                    .push(val.clone());
            }
        }
    }

    let mut out_props = Map::new();
    let mut differing = Vec::new();
    for name in prop_order {
        let values = prop_values.remove(&name)?;
        let unique = unique_json_values(&values);
        if unique.len() == 1 {
            out_props.insert(name, unique.into_iter().next()?);
        } else {
            if expansion.exclusive && expansion.nested_union {
                return None;
            }
            differing.push(name.clone());
            let mut branch_obj = Map::new();
            let kw = if expansion.exclusive && !schemas_pairwise_disjoint(&unique) {
                "oneOf"
            } else {
                "anyOf"
            };
            branch_obj.insert(kw.to_owned(), Value::Array(unique));
            out_props.insert(name, Value::Object(branch_obj));
        }
    }

    let mut out = Map::new();
    for (k, v) in root {
        if !matches!(
            k.as_str(),
            "oneOf" | "anyOf" | "type" | "properties" | "required" | "additionalProperties"
        ) {
            out.insert(k, v);
        }
    }
    out.insert("type".to_owned(), Value::String("object".to_owned()));
    out.insert("properties".to_owned(), Value::Object(out_props));

    let mut req = string_required(expansion.variants[0].get("required"));
    if expansion.exclusive {
        for name in differing {
            if !req.contains(&name) {
                req.push(name);
            }
        }
    }
    if !req.is_empty() {
        out.insert(
            "required".to_owned(),
            Value::Array(req.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(ap) = add_props {
        out.insert("additionalProperties".to_owned(), ap);
    }
    Some(out)
}

fn lookup_local_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference == "#" || reference == "#/" {
        return Some(root);
    }
    let rest = reference.strip_prefix("#/")?;
    let mut cur = root;
    for raw in rest.split('/') {
        let token = raw.replace("~1", "/").replace("~0", "~");
        cur = cur.as_object()?.get(&token)?;
    }
    Some(cur)
}

fn resolve_xai_refs(
    schema: &Value,
    root: &Value,
    nodes: &mut usize,
    stack: &mut HashSet<String>,
    depth: usize,
) -> Option<Value> {
    let Some(obj) = schema.as_object() else {
        return Some(schema.clone());
    };
    if depth >= XAI_MAX_SCHEMA_DEPTH || *nodes == 0 {
        return None;
    }
    *nodes -= 1;
    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        if stack.contains(ref_str) {
            return None;
        }
        let target = lookup_local_pointer(root, ref_str)?;
        stack.insert(ref_str.to_owned());
        let resolved_target = resolve_xai_refs(target, root, nodes, stack, depth + 1);
        stack.remove(ref_str);
        let resolved_target = resolved_target?;
        let mut rest = obj.clone();
        rest.remove("$ref");
        if rest.is_empty() {
            return Some(resolved_target);
        }
        let resolved_rest = resolve_xai_refs(&Value::Object(rest), root, nodes, stack, depth + 1)?;
        return Some(Value::Object(compose_xai_objects(
            resolved_target.as_object()?,
            resolved_rest.as_object()?,
        )));
    }
    let mut out = Map::new();
    for (k, v) in obj {
        if (k == "oneOf" || k == "anyOf")
            && let Some(arr) = v.as_array()
        {
            let mut next = Vec::with_capacity(arr.len());
            for item in arr {
                next.push(resolve_xai_refs(item, root, nodes, stack, depth + 1)?);
            }
            out.insert(k.clone(), Value::Array(next));
        } else if k == "properties"
            && let Some(props) = v.as_object()
        {
            let mut next = Map::new();
            for (pn, pv) in props {
                next.insert(
                    pn.clone(),
                    resolve_xai_refs(pv, root, nodes, stack, depth + 1)?,
                );
            }
            out.insert(k.clone(), Value::Object(next));
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    Some(Value::Object(out))
}

struct XaiRootExpansion {
    variants: Vec<Map<String, Value>>,
    is_union: bool,
    exclusive: bool,
    nested_union: bool,
}

fn expand_xai_root(
    schema: &Value,
    variants_budget: &mut usize,
    depth: usize,
) -> Option<XaiRootExpansion> {
    let obj = schema.as_object()?;
    if depth >= XAI_MAX_SCHEMA_DEPTH {
        return None;
    }
    let comp_key = ["oneOf", "anyOf"]
        .into_iter()
        .find(|&k| obj.get(k).is_some_and(Value::is_array));
    let Some(comp_key) = comp_key else {
        if obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t != "object")
        {
            return None;
        }
        if *variants_budget == 0 {
            return None;
        }
        *variants_budget -= 1;
        let mut leaf = obj.clone();
        leaf.insert("type".to_owned(), Value::String("object".to_owned()));
        return Some(XaiRootExpansion {
            variants: vec![leaf],
            is_union: false,
            exclusive: false,
            nested_union: false,
        });
    };

    let mut siblings = obj.clone();
    let branches = siblings.remove(comp_key)?;
    let branches = branches.as_array()?;
    let mut expanded = Vec::new();
    let mut exclusive = comp_key == "oneOf";
    let mut nested_union = false;
    for branch in branches {
        let nested = expand_xai_root(branch, variants_budget, depth + 1)?;
        exclusive |= nested.exclusive;
        nested_union |= nested.is_union || nested.nested_union;
        for variant in nested.variants {
            expanded.push(compose_xai_objects(&siblings, &variant));
        }
    }
    (!expanded.is_empty()).then_some(XaiRootExpansion {
        variants: expanded,
        is_union: true,
        exclusive,
        nested_union,
    })
}

fn compose_xai_objects(
    inherited: &Map<String, Value>,
    branch: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = inherited.clone();
    for (k, v) in branch {
        out.insert(k.clone(), v.clone());
    }
    let inh_props = inherited.get("properties").and_then(Value::as_object);
    let br_props = branch.get("properties").and_then(Value::as_object);
    if inh_props.is_some() || br_props.is_some() {
        let mut props = inh_props.cloned().unwrap_or_default();
        if let Some(bp) = br_props {
            for (name, val) in bp {
                let merged = match inh_props.and_then(|ip| ip.get(name)) {
                    Some(iv) if iv != val => {
                        let mut m = Map::new();
                        m.insert(
                            "allOf".to_owned(),
                            Value::Array(vec![iv.clone(), val.clone()]),
                        );
                        Value::Object(m)
                    }
                    _ => val.clone(),
                };
                props.insert(name.clone(), merged);
            }
        }
        out.insert("properties".to_owned(), Value::Object(props));
    }
    let mut req = string_required(inherited.get("required"));
    for item in string_required(branch.get("required")) {
        if !req.contains(&item) {
            req.push(item);
        }
    }
    if req.is_empty() {
        out.remove("required");
    } else {
        out.insert(
            "required".to_owned(),
            Value::Array(req.into_iter().map(Value::String).collect()),
        );
    }
    out
}

fn variant_is_concrete_object(v: &Map<String, Value>) -> bool {
    if v.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t != "object")
    {
        return false;
    }
    v.keys()
        .all(|k| XAI_VARIANT_MERGE_KEYS.contains(&k.as_str()))
}

fn string_required(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn required_sets_match(variants: &[Map<String, Value>]) -> bool {
    let normalize = |v: &Map<String, Value>| {
        let mut r = string_required(v.get("required"));
        r.sort();
        r
    };
    let first = normalize(&variants[0]);
    variants.iter().skip(1).all(|v| normalize(v) == first)
}

fn unique_json_values(values: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for v in values {
        if !out.contains(v) {
            out.push(v.clone());
        }
    }
    out
}

fn merge_additional_properties(variants: &[Map<String, Value>]) -> Option<Option<Value>> {
    let explicit: Vec<&Value> = variants
        .iter()
        .filter_map(|v| v.get("additionalProperties"))
        .collect();
    if explicit.is_empty() {
        return Some(None);
    }
    if explicit.len() != variants.len() {
        return None;
    }
    let has_false = explicit.iter().any(|v| **v == Value::Bool(false));
    let permissive: Vec<Value> = explicit
        .iter()
        .filter(|v| ***v != Value::Bool(false))
        .map(|v| (*v).clone())
        .collect();
    if has_false && !permissive.is_empty() {
        return None;
    }
    if has_false {
        return Some(Some(Value::Bool(false)));
    }
    let unique = unique_json_values(&permissive);
    (unique.len() == 1).then(|| Some(unique.into_iter().next().unwrap()))
}

fn property_merge_is_lossless(variants: &[Map<String, Value>]) -> bool {
    let mut names = HashSet::new();
    for v in variants {
        if let Some(p) = v.get("properties").and_then(Value::as_object) {
            for k in p.keys() {
                names.insert(k.clone());
            }
        }
    }
    let mut conflicts = 0usize;
    for name in names {
        let mut first: Option<&Value> = None;
        let mut differs = false;
        for v in variants {
            let Some(val) = v
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|p| p.get(&name))
            else {
                return false;
            };
            match first {
                None => first = Some(val),
                Some(f) if f != val => differs = true,
                _ => {}
            }
        }
        if differs {
            conflicts += 1;
        }
    }
    conflicts <= 1
}

fn schemas_pairwise_disjoint(schemas: &[Value]) -> bool {
    for i in 0..schemas.len() {
        for j in (i + 1)..schemas.len() {
            if !schemas_disjoint(&schemas[i], &schemas[j]) {
                return false;
            }
        }
    }
    true
}

fn json_type_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0) {
                "integer"
            } else {
                "number"
            }
        }
        Value::Object(_) => "object",
    }
}

fn schemas_disjoint(left: &Value, right: &Value) -> bool {
    let l_lits = literal_values(left);
    let r_lits = literal_values(right);
    if let (Some(ll), Some(rl)) = (&l_lits, &r_lits) {
        return ll.iter().all(|v| !rl.contains(v));
    }
    let l_types = declared_types(left);
    let r_types = declared_types(right);
    let literals_excluded_by_types = |vals: &[Value], types: &[String]| -> bool {
        vals.iter().all(|v| {
            let vt = json_type_of(v);
            !types.iter().any(|t| types_overlap(vt, t))
        })
    };
    if let (Some(ll), Some(rt)) = (&l_lits, &r_types) {
        return literals_excluded_by_types(ll, rt);
    }
    if let (Some(rl), Some(lt)) = (&r_lits, &l_types) {
        return literals_excluded_by_types(rl, lt);
    }
    if let (Some(lt), Some(rt)) = (l_types, r_types) {
        return !lt.iter().any(|a| rt.iter().any(|b| types_overlap(a, b)));
    }
    false
}

fn literal_values(v: &Value) -> Option<Vec<Value>> {
    let obj = v.as_object()?;
    if let Some(c) = obj.get("const") {
        return Some(vec![c.clone()]);
    }
    obj.get("enum").and_then(Value::as_array).cloned()
}

fn declared_types(v: &Value) -> Option<Vec<String>> {
    let t = v.as_object()?.get("type")?;
    if let Some(s) = t.as_str() {
        return Some(vec![s.to_owned()]);
    }
    t.as_array().and_then(|arr| {
        arr.iter()
            .map(|x| x.as_str().map(ToOwned::to_owned))
            .collect()
    })
}

fn types_overlap(a: &str, b: &str) -> bool {
    a == b || (a == "integer" && b == "number") || (a == "number" && b == "integer")
}
