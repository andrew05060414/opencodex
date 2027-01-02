//! Required-tool contract extraction and buffered judgment matching
//! `src/server/responses/combo-required-tool-contract.ts`.

use std::collections::BTreeSet;

use serde_json::{Value, json};

pub const REQUIRED_TOOL_CONTRACT_CODE: &str = "required_tool_contract_unsatisfied";
pub const COMBO_DEGENERATE_COMPLETION_CODE: &str = "degenerate_completion";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequiredToolContract {
    Any { hosted_call_types: BTreeSet<String> },
    Named { name: String },
}

fn hosted_call_types_for(tool_type: &str) -> Option<&'static [&'static str]> {
    match tool_type {
        "web_search" | "web_search_preview" => Some(&["web_search_call"]),
        "file_search" => Some(&["file_search_call"]),
        "code_interpreter" => Some(&["code_interpreter_call"]),
        "image_generation" | "image_gen" => Some(&["image_generation_call"]),
        "mcp" => Some(&["mcp_call"]),
        "computer_use" | "computer_use_preview" => Some(&["computer_call"]),
        "video_read" => Some(&["video_metadata_call", "video_read_call"]),
        _ => None,
    }
}

/// Extract a required-tool contract from a Responses request body.
pub fn required_tool_contract_of(raw_body: &Value) -> Option<RequiredToolContract> {
    let obj = raw_body.as_object()?;
    let tools = obj.get("tools")?.as_array()?;
    if tools.is_empty() {
        return None;
    }
    let choice = obj.get("tool_choice")?;
    if choice.as_str() == Some("required") {
        let mut hosted_call_types = BTreeSet::new();
        for tool in tools {
            let t_obj = tool.as_object()?;
            let t_type = t_obj.get("type")?.as_str()?;
            if t_type == "function" || t_type == "custom" {
                continue;
            }
            for call in hosted_call_types_for(t_type)? {
                hosted_call_types.insert((*call).to_owned());
            }
        }
        return Some(RequiredToolContract::Any { hosted_call_types });
    }
    let named = choice.as_object()?;
    let ty = named.get("type")?.as_str()?;
    let name = named.get("name")?.as_str()?.trim();
    if (ty == "function" || ty == "custom") && !name.is_empty() {
        return Some(RequiredToolContract::Named {
            name: name.to_owned(),
        });
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequiredToolVerdict {
    Satisfied,
    Unsatisfied {
        status: u16,
        retryable: bool,
        error_body: Value,
    },
}

pub(crate) fn item_satisfies_contract(item: &Value, contract: &RequiredToolContract) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let Some(ty) = obj.get("type").and_then(Value::as_str) else {
        return false;
    };
    if let RequiredToolContract::Any { hosted_call_types } = contract
        && hosted_call_types.contains(ty)
    {
        return true;
    }
    if ty != "function_call" && ty != "custom_tool_call" {
        return false;
    }
    match contract {
        RequiredToolContract::Any { .. } => true,
        RequiredToolContract::Named { name } => match obj.get("name").and_then(Value::as_str) {
            Some(actual) => actual == name,
            None => true,
        },
    }
}

pub(crate) fn item_is_hosted_call(item: &Value) -> bool {
    item.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| {
            ty.ends_with("_call") && ty != "function_call" && ty != "custom_tool_call"
        })
}

/// Judge a buffered non-stream Responses JSON payload against a required-tool contract.
pub fn judge_buffered_required_tool(
    payload: &Value,
    contract: &RequiredToolContract,
) -> RequiredToolVerdict {
    let Some(obj) = payload.as_object() else {
        return RequiredToolVerdict::Satisfied;
    };
    if obj.get("status").and_then(Value::as_str) != Some("completed") {
        return RequiredToolVerdict::Satisfied;
    }
    let Some(output) = obj.get("output").and_then(Value::as_array) else {
        return RequiredToolVerdict::Satisfied;
    };
    if output
        .iter()
        .any(|item| item_satisfies_contract(item, contract))
    {
        return RequiredToolVerdict::Satisfied;
    }
    let hosted_effect = output.iter().any(item_is_hosted_call);
    let status = if hosted_effect { 400 } else { 502 };
    let error_body = json!({
        "error": {
            "type": "upstream_error",
            "code": REQUIRED_TOOL_CONTRACT_CODE,
            "message": "Target completed the response without the tool call required by tool_choice",
        }
    });
    RequiredToolVerdict::Unsatisfied {
        status,
        retryable: !hosted_effect,
        error_body,
    }
}
