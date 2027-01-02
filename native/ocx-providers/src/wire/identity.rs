//! Routed-model identity rewrite for OpenAI-Chat and Anthropic system prompts.
//! Mirrors `src/adapters/identity.ts` (`identifyRoutedModel`, `routedIdentityLine`).

pub const NEUTRAL_IDENTITY_LINE: &str =
    "You are a coding agent. Do not claim to be GPT-5 or to be made by OpenAI.";

const CODEX_PREFIX: &str = "You are Codex, ";
const CODEX_MID_A: &str = "a coding agent based on GPT-";
const CODEX_MID_B: &str = "an agent based on GPT-";
const ROUTED_PREFIX: &str = "You are a coding agent powered by the ";
const ROUTED_MID: &str = ". If asked which model you are, identify as ";
const ROUTED_TAIL_A: &str =
    ". Do not claim to be a different model or to have a different creator.";
const ROUTED_TAIL_B: &str = ". Do not claim to be GPT-5 or made by OpenAI.";

fn is_allowed_model_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'.' | b'_' | b'/' | b'@' | b':' | b'+' | b'-' | b'[' | b']' | b'~'
        )
}

fn safe_routed_model_identity(model_name: &str) -> Option<&str> {
    let trimmed = model_name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    trimmed
        .bytes()
        .all(is_allowed_model_byte)
        .then_some(trimmed)
}

pub fn routed_identity_line(model_name: &str) -> String {
    match safe_routed_model_identity(model_name) {
        Some(identity) => format!(
            "You are a coding agent powered by the {identity}. If asked which model you are, identify as {identity}. Do not claim to be a different model or to have a different creator."
        ),
        None => "You are a coding agent powered by the configured model. If asked which model you are, identify as configured model. Do not claim to be GPT-5 or made by OpenAI.".to_owned(),
    }
}

/// Matches `You are Codex, (?:a coding agent|an agent) based on GPT-[0-9]+(?:\.[0-9]+)*\.`
/// starting at byte index 0 of `s`, returning the matched byte length.
fn match_codex_gpt5_identity(s: &str) -> Option<usize> {
    let rest = s.strip_prefix(CODEX_PREFIX)?;
    let after_mid = rest
        .strip_prefix(CODEX_MID_A)
        .or_else(|| rest.strip_prefix(CODEX_MID_B))?;
    let bytes = after_mid.as_bytes();
    let mut i = 0;
    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    while i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    let consumed_after_mid = i + 1;
    let total = s.len() - after_mid.len() + consumed_after_mid;
    Some(total)
}

/// Matches `(?:configured model|[A-Za-z0-9._/@:+\-[\]~]+)` at byte index 0 of `s`.
fn match_identity_token(s: &str) -> Option<usize> {
    if s.starts_with("configured model") {
        return Some("configured model".len());
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && is_allowed_model_byte(bytes[i]) {
        i += 1;
    }
    (i > 0).then_some(i)
}

/// Matches `ROUTED_IDENTITY_RE` starting at byte index 0 of `s`, returning the matched byte length.
fn match_routed_identity(s: &str) -> Option<usize> {
    let after_prefix = s.strip_prefix(ROUTED_PREFIX)?;
    let id1_len = match_identity_token(after_prefix)?;
    let after_id1 = &after_prefix[id1_len..];
    let after_mid = after_id1.strip_prefix(ROUTED_MID)?;
    let id2_len = match_identity_token(after_mid)?;
    let after_id2 = &after_mid[id2_len..];
    let after_tail = after_id2
        .strip_prefix(ROUTED_TAIL_A)
        .or_else(|| after_id2.strip_prefix(ROUTED_TAIL_B))?;
    Some(s.len() - after_tail.len())
}

fn replace_pattern<F>(text: &str, needle: &str, matcher: F, replacement: &str) -> String
where
    F: Fn(&str) -> Option<usize>,
{
    if !text.contains(needle) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(needle) {
        let start = pos + rel;
        out.push_str(&text[pos..start]);
        if let Some(matched_len) = matcher(&text[start..]) {
            out.push_str(replacement);
            pos = start + matched_len;
        } else {
            out.push_str(needle);
            pos = start + needle.len();
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// Rewrites Codex's hardcoded GPT-5 identity sentence, the proxy-neutral line, and any prior
/// proxy-generated identity sentence so the system prompt names `model_name`.
pub fn identify_routed_model(system_text: &str, model_name: &str) -> String {
    let replacement = routed_identity_line(model_name);
    let step1 = replace_pattern(
        system_text,
        CODEX_PREFIX,
        match_codex_gpt5_identity,
        &replacement,
    );
    let step2 = if step1.contains(NEUTRAL_IDENTITY_LINE) {
        step1.replace(NEUTRAL_IDENTITY_LINE, &replacement)
    } else {
        step1
    };
    replace_pattern(&step2, ROUTED_PREFIX, match_routed_identity, &replacement)
}
