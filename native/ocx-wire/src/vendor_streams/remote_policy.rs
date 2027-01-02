//! Remote-request metadata isolation policy rejecting local workspace, git,
//! and project-context metadata injection on remote requests.

use std::fmt;

use crate::json_doc::{JsonObject, JsonValue};

pub const REMOTE_POLICY_MAX_DEPTH: usize = 64;

/// Canonical normalized workspace/git keys (ASCII lowercase, `_`/`-` stripped).
const FORBIDDEN_WORKSPACE_KEYS_NORM: [&str; 17] = [
    "workingdir",
    "cwd",
    "workspaceroot",
    "workspacedir",
    "reporoot",
    "projectroot",
    "projectslug",
    "structure",
    "isgitrepo",
    "gitrepo",
    "currentbranch",
    "mainbranch",
    "gitbranch",
    "gitstatus",
    "recentcommits",
    "localworkspace",
    "gitmetadata",
];

/// Canonical normalized project-context keys (rejected when populated).
const FORBIDDEN_CONTEXT_KEYS_NORM: [&str; 4] = ["memory", "taste", "skills", "projectcontext"];

/// Canonical normalized local-metadata header names (ASCII lowercase, `_`/`-` stripped).
const FORBIDDEN_HEADERS_NORM: [&str; 10] = [
    "xprojectslug",
    "xworkingdir",
    "xworkspaceroot",
    "xworkspacedir",
    "xprojectroot",
    "xcwd",
    "xreporoot",
    "xgitrepo",
    "xgitbranch",
    "xgitstatus",
];

/// Remote-request metadata isolation violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteRequestPolicyError {
    ForbiddenLocalHeader { header: String },
    ForbiddenLocalWorkspaceField { path: String },
    ForbiddenLocalProjectContext { field: String },
    DepthLimitExceeded { max_depth: usize },
}

impl fmt::Display for RemoteRequestPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenLocalHeader { header } => {
                write!(
                    f,
                    "remote request policy rejected local metadata header `{header}`"
                )
            }
            Self::ForbiddenLocalWorkspaceField { path } => {
                write!(
                    f,
                    "remote request policy rejected local workspace/git field `{path}`"
                )
            }
            Self::ForbiddenLocalProjectContext { field } => {
                write!(
                    f,
                    "remote request policy rejected local project context field `{field}`"
                )
            }
            Self::DepthLimitExceeded { max_depth } => {
                write!(
                    f,
                    "remote request policy rejected payload exceeding nesting depth {max_depth}"
                )
            }
        }
    }
}

impl std::error::Error for RemoteRequestPolicyError {}

/// Enforce remote-request policy rejecting local workspace, git, and project-context
/// metadata injection anywhere outside legitimate user payload subtrees
/// (`params.messages` and `params.tools`).
pub fn validate_remote_request_policy(
    is_remote: bool,
    headers: &[(&str, &str)],
    body: &JsonObject,
) -> Result<(), RemoteRequestPolicyError> {
    if !is_remote {
        return Ok(());
    }
    for &(name, _) in headers {
        let norm = normalize_policy_key(name.trim());
        if FORBIDDEN_HEADERS_NORM.contains(&norm.as_str()) {
            return Err(RemoteRequestPolicyError::ForbiddenLocalHeader {
                header: name.trim().to_ascii_lowercase(),
            });
        }
    }
    inspect_object(body, "", false, 0)
}

fn inspect_object(
    obj: &JsonObject,
    prefix: &str,
    in_root_params: bool,
    depth: usize,
) -> Result<(), RemoteRequestPolicyError> {
    if depth > REMOTE_POLICY_MAX_DEPTH {
        return Err(RemoteRequestPolicyError::DepthLimitExceeded {
            max_depth: REMOTE_POLICY_MAX_DEPTH,
        });
    }
    for (raw_key, val) in obj.iter() {
        let key_str = raw_key.as_str().unwrap_or("");
        let norm = normalize_policy_key(key_str);
        // Legitimate user-authored prompt messages and tool schemas under exact root `params`
        // may naturally contain fields named `structure`, `memory`, or `workingDir`.
        // Match allowlist keys strictly on exact wire names; keep normalization for denylist only.
        if in_root_params && (key_str == "messages" || key_str == "tools") {
            continue;
        }
        let path = if prefix.is_empty() {
            key_str.to_owned()
        } else {
            format!("{prefix}.{key_str}")
        };
        if FORBIDDEN_WORKSPACE_KEYS_NORM.contains(&norm.as_str()) {
            return Err(RemoteRequestPolicyError::ForbiddenLocalWorkspaceField { path });
        }
        if FORBIDDEN_CONTEXT_KEYS_NORM.contains(&norm.as_str()) && is_populated_metadata(val) {
            return Err(RemoteRequestPolicyError::ForbiddenLocalProjectContext { field: path });
        }
        let next_in_params = depth == 0 && key_str == "params";
        inspect_value(val, &path, next_in_params, depth + 1)?;
    }
    Ok(())
}

fn inspect_value(
    val: &JsonValue,
    prefix: &str,
    in_root_params: bool,
    depth: usize,
) -> Result<(), RemoteRequestPolicyError> {
    if depth > REMOTE_POLICY_MAX_DEPTH {
        return Err(RemoteRequestPolicyError::DepthLimitExceeded {
            max_depth: REMOTE_POLICY_MAX_DEPTH,
        });
    }
    match val {
        JsonValue::Object(child) => inspect_object(child, prefix, in_root_params, depth),
        JsonValue::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                let item_path = format!("{prefix}[{idx}]");
                inspect_value(item, &item_path, false, depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn normalize_policy_key(key: &str) -> String {
    key.bytes()
        .filter(|&b| b != b'_' && b != b'-')
        .map(|b| b.to_ascii_lowercase() as char)
        .collect()
}

fn is_populated_metadata(val: &JsonValue) -> bool {
    match val {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::String(s) => s.as_str().is_none_or(|t| !t.trim().is_empty()),
        JsonValue::Array(arr) => !arr.is_empty(),
        JsonValue::Object(obj) => !obj.is_empty(),
        JsonValue::Number(_) => true,
    }
}
