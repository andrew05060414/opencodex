//! Per-model Anthropic Messages contract: adaptive thinking, between_tools floor, sampling
//! rejection, forced tool choice rejection, and progress updates.
//! Mirrors `src/adapters/anthropic-model-contract.ts` and `reasoningBudget`/`adaptiveEffort`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaudeFamilyVersion {
    pub family: ClaudeFamily,
    pub major: u32,
    pub minor: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeFamily {
    Haiku,
    Sonnet,
    Opus,
    Fable,
    Mythos,
}

impl ClaudeFamilyVersion {
    fn at_least(self, major: u32, minor: u32) -> bool {
        self.major > major || (self.major == major && self.minor >= minor)
    }
}

/// Parses Claude family and version tolerant of routing prefixes (e.g. `anthropic/claude-sonnet-5`).
pub fn claude_family_version(model_id: &str) -> Option<ClaudeFamilyVersion> {
    for seg in model_id.split('/') {
        let lower = seg.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("claude-") else {
            continue;
        };
        let (family, after_family) = if let Some(r) = rest.strip_prefix("sonnet-") {
            (ClaudeFamily::Sonnet, r)
        } else if let Some(r) = rest.strip_prefix("opus-") {
            (ClaudeFamily::Opus, r)
        } else if let Some(r) = rest.strip_prefix("haiku-") {
            (ClaudeFamily::Haiku, r)
        } else if let Some(r) = rest.strip_prefix("fable-") {
            (ClaudeFamily::Fable, r)
        } else if let Some(r) = rest.strip_prefix("mythos-") {
            (ClaudeFamily::Mythos, r)
        } else {
            continue;
        };
        let bytes = after_family.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == 0 {
            continue;
        }
        let major: u32 = after_family[..i].parse().ok()?;
        let minor = if i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b'-') {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digit_len = j - start;
            if digit_len == 1 || digit_len == 2 {
                after_family[start..j].parse().ok()?
            } else {
                0
            }
        } else {
            0
        };
        return Some(ClaudeFamilyVersion {
            family,
            major,
            minor,
        });
    }
    None
}

pub fn uses_adaptive_thinking(model_id: &str) -> bool {
    let Some(v) = claude_family_version(model_id) else {
        return false;
    };
    match v.family {
        ClaudeFamily::Sonnet => v.at_least(5, 0),
        ClaudeFamily::Opus => v.at_least(4, 7),
        ClaudeFamily::Fable => true,
        ClaudeFamily::Haiku => v.at_least(5, 5),
        ClaudeFamily::Mythos => false,
    }
}

pub fn uses_between_tools_floor(model_id: &str) -> bool {
    claude_family_version(model_id)
        .is_some_and(|v| v.family == ClaudeFamily::Sonnet && v.major == 5 && v.minor == 5)
}

pub fn supports_explicit_thinking_disable(model_id: &str) -> bool {
    let Some(v) = claude_family_version(model_id) else {
        return false;
    };
    (v.family == ClaudeFamily::Sonnet && v.at_least(5, 0) && !v.at_least(5, 5))
        || (v.family == ClaudeFamily::Haiku && v.at_least(5, 5))
}

pub fn maps_reasoning_none_to_low_effort(model_id: &str) -> bool {
    let Some(v) = claude_family_version(model_id) else {
        return false;
    };
    matches!(v.family, ClaudeFamily::Opus | ClaudeFamily::Sonnet) && v.at_least(5, 6)
}

pub fn rejects_forced_tool_choice(model_id: &str) -> bool {
    let Some(v) = claude_family_version(model_id) else {
        return false;
    };
    match v.family {
        ClaudeFamily::Opus | ClaudeFamily::Sonnet => v.at_least(5, 5),
        ClaudeFamily::Fable => v.at_least(5, 1),
        _ => false,
    }
}

pub fn rejects_sampling_parameters(model_id: &str) -> bool {
    uses_adaptive_thinking(model_id)
}

pub fn rejects_combined_sampling(model_id: &str) -> bool {
    if rejects_sampling_parameters(model_id) {
        return false;
    }
    let Some(v) = claude_family_version(model_id) else {
        return false;
    };
    matches!(
        v.family,
        ClaudeFamily::Opus | ClaudeFamily::Sonnet | ClaudeFamily::Haiku
    ) && v.at_least(4, 5)
}

pub fn defaults_to_progress_updates(model_id: &str) -> bool {
    claude_family_version(model_id)
        .is_some_and(|v| v.family == ClaudeFamily::Opus && v.at_least(5, 5))
}

pub fn reasoning_budget_for_effort(effort: &str) -> u64 {
    match effort {
        "minimal" => 1024,
        "low" => 4096,
        "high" => 16_384,
        "xhigh" => 24_576,
        "max" => 32_000,
        _ => 8192,
    }
}

pub fn adaptive_effort(effort: &str) -> &str {
    if effort == "minimal" { "low" } else { effort }
}
