//! Non-OpenAI tool catalog nudge generation shared by OpenAI-Chat and Anthropic wire adapters.
//! Mirrors `src/adapters/tool-catalog-nudge.ts`.

use std::collections::HashSet;

use ocx_wire::ir::request::{Tool, ToolChoice};
use url::Url;

use crate::wire::namespaced_tool_name;

const NEIGHBOR_AGENT_TOOL_NAMES: &[&str] = &["Read", "Grep", "Glob", "Bash", "LS"];
const CODEX_SHELL_BRIDGE_TOOL_NAMES: &[&str] = &["exec_command", "shell_command"];

const CODE_MODE_RESULT_ECHO_SENTENCE: &str = "Nothing in the isolate is echoed automatically: a bare trailing `await tools.<name>(...)` or final expression value is DISCARDED, and the cell reports empty output. Pass anything you need to read to `text(...)` (or `notify(...)`) in the same cell — for example `text(JSON.stringify(await tools.exec_command({cmd: 'ls'})))` — and treat an empty result as your own missing `text(...)` call rather than a failed command or lost context.";

const CODE_MODE_HOST_CONTRACT_SENTENCE: &str = "Host contract for the nested helpers: `tools.apply_patch(patch)` takes exactly one string, never an object such as `{input: ...}`; the patch text opens with the bare marker line `*** Begin Patch` and closes with the bare marker line `*** End Patch`, written without a code fence, prose, or extra asterisks on those lines (blank lines or indentation around the markers are tolerated; a decorated or missing marker is rejected). The isolate has no `import`, `require`, or module loader; use the globals the exec tool description lists (for example `tools`, `text`, `notify`, `store`/`load`, `ALL_TOOLS`). For a command that may outlive `yield_time_ms`, let `tools.exec_command` return a `session_id` and poll it on later calls with `tools.write_stdin({session_id, chars: \"\"})` instead of blocking a shell in a sleep loop.";

fn is_openai_or_chatgpt_host(hostname: &str) -> bool {
    let lower = hostname.to_ascii_lowercase();
    lower == "openai.com"
        || lower.ends_with(".openai.com")
        || lower == "chatgpt.com"
        || lower.ends_with(".chatgpt.com")
}

/// True when `base_url` is not an OpenAI or ChatGPT host (matching `shouldInjectNonOpenAIToolCatalogNudge`).
pub fn should_inject_non_openai_tool_catalog_nudge(base_url: &str) -> bool {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| !is_openai_or_chatgpt_host(h)))
        .unwrap_or(true)
}

fn tool_matches_choice(tool: &Tool, tool_choice: Option<&ToolChoice>) -> bool {
    let Some(choice) = tool_choice else {
        return true;
    };
    let wire = namespaced_tool_name(tool.namespace.as_deref(), &tool.name);
    match choice {
        ToolChoice::Auto | ToolChoice::Required => true,
        ToolChoice::None => false,
        ToolChoice::Named {
            name,
            qualified_tool_names,
        } => {
            if !qualified_tool_names.is_empty() {
                qualified_tool_names.iter().any(|q| q == &wire)
            } else {
                &wire == name || &tool.name == name
            }
        }
        ToolChoice::AllowedTools {
            allowed_tools,
            qualified_tool_names,
            ..
        } => {
            if !qualified_tool_names.is_empty() {
                qualified_tool_names.iter().any(|q| q == &wire)
            } else {
                allowed_tools.iter().any(|a| a == &wire || a == &tool.name)
            }
        }
    }
}

fn is_codex_code_mode_exec_tool(tool: &Tool) -> bool {
    tool.namespace.is_none() && tool.name == "exec" && tool.freeform
}

fn is_bare_shell_bridge_tool(tool: &Tool) -> bool {
    tool.namespace.is_none() && CODEX_SHELL_BRIDGE_TOOL_NAMES.contains(&tool.name.as_str())
}

fn quote_names(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Builds the non-OpenAI tool catalog nudge string identically to `buildNonOpenAIToolCatalogNudgeForTools`.
pub fn build_non_openai_tool_catalog_nudge<F, G>(
    tools: &[Tool],
    tool_choice: Option<&ToolChoice>,
    to_wire_tool: F,
    to_wire_bare: G,
) -> Option<String>
where
    F: Fn(&Tool) -> String,
    G: Fn(&str) -> String,
{
    let visible: Vec<&Tool> = tools
        .iter()
        .filter(|t| tool_matches_choice(t, tool_choice))
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    for tool in &visible {
        let wire = to_wire_tool(tool);
        if !wire.trim().is_empty() && seen.insert(wire.clone()) {
            names.push(wire);
        }
    }
    if names.is_empty() {
        return None;
    }

    let unavailable_neighbors: Vec<String> = NEIGHBOR_AGENT_TOOL_NAMES
        .iter()
        .filter(|&&n| !seen.contains(n) && !seen.contains(&to_wire_bare(n)))
        .map(|&n| n.to_owned())
        .collect();

    let has_shell_bridge = visible.iter().any(|t| is_bare_shell_bridge_tool(t));
    let code_mode_exec_name = if !has_shell_bridge {
        visible
            .iter()
            .find(|t| is_codex_code_mode_exec_tool(t))
            .map(|t| to_wire_tool(t))
            .filter(|n| seen.contains(n))
    } else {
        None
    };

    let mut parts: Vec<String> = Vec::with_capacity(8);
    parts.push("Tool contract: use the current tool catalog as ground truth.".to_owned());
    parts.push(format!(
        "Valid tool names for this turn are exactly {}.",
        quote_names(&names)
    ));
    parts.push(
        "These listed names are the complete top-level tool-call surface for this turn.".to_owned(),
    );
    parts.push(
        "Call only listed names with their listed argument keys; do not invent, translate, or rename tools."
            .to_owned(),
    );
    parts.push("References to other functions in text do not add callable functions.".to_owned());
    if let Some(exec_name) = code_mode_exec_name {
        parts.push(format!(
            "`{exec_name}` is Codex code mode: its body is JavaScript evaluated in a V8 isolate. Nested helpers are called INSIDE that body as `await tools.<name>(...)`, for example `await tools.exec_command({{cmd: \"ls\"}})` or `await tools.codex_app__list_threads({{}})`. Absence from the top-level catalog or from `{exec_name}`'s description is not absence: deferred helpers stay callable on `tools.<name>`. Discover them from the isolate global `ALL_TOOLS`, not `tools.ALL_TOOLS`. Do not skip an available nested helper because it is omitted from the listed top-level names. Goal helpers are tools.goals__get_goal, tools.goals__create_goal, and tools.goals__update_goal on current Codex, and tools.get_goal, tools.create_goal, and tools.update_goal on older Codex. Call the spelling ALL_TOOLS lists. A top-level get_goal, create_goal, or update_goal is not a separate tool in code mode. {CODE_MODE_RESULT_ECHO_SENTENCE} Nested `tools.apply_patch(input)` is host-executed: the string must begin exactly with `*** Begin Patch` and end with `*** End Patch`, each marker line being three asterisks, one space, the two words, then end of line with no further asterisks. OpenCodex does not rewrite JavaScript inside exec, so extra asterisks on a marker line are rejected by Codex before the file is touched. {CODE_MODE_HOST_CONTRACT_SENTENCE}"
        ));
    } else {
        parts.push(
            "If a listed tool exposes nested helpers such as a tools.* API, call the listed parent tool and use those helpers only inside that tool's input."
                .to_owned(),
        );
    }
    if !unavailable_neighbors.is_empty() {
        parts.push(format!(
            "Do not use neighboring-agent tool names {} unless this turn's catalog lists those exact names.",
            quote_names(&unavailable_neighbors)
        ));
    }
    parts.push(
        "If you need shell, file search, file read, edit, or discovery behavior, choose the listed tool that provides that capability."
            .to_owned(),
    );
    parts.push(
        "Count a tool call only after its tool result returns; batch independent read-only calls when the runtime supports it."
            .to_owned(),
    );
    Some(parts.join(" "))
}
