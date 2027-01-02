//! P15-40: xAI / Kimi / Meta Muse pure vendor adapter protocol.
//!
//! Authority: `src/providers/xai-transport.ts`, `src/adapters/xai-tool-schema.ts`,
//! `src/server/grok-upstream-envelope-echo.ts`, `src/oauth/kimi.ts`,
//! `src/oauth/meta-muse-device.ts`, `src/providers/muse-msp-wire.ts`,
//! `src/providers/registry.ts`, `src/types/wire.ts`.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::origin_guard::{OrderedHeaders, ParsedUrl, hex_lower, random_uuid_v4};
pub use super::xai_schema::normalize_xai_tool_parameters;

pub const XAI_GROK_CLI_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
pub const XAI_GROK_CLIENT_VERSION: &str = "1.0.46";
pub const XAI_GROK_USER_AGENT: &str = "opencodex-grok/1.0.46";
pub const XAI_CLIENT_IDENTIFIER_HEADER: &str = "x-grok-client-identifier";
pub const XAI_CLIENT_VERSION_HEADER: &str = "x-grok-client-version";
pub const XAI_TOKEN_AUTH_HEADER: &str = "x-xai-token-auth";
pub const XAI_AUTH_RESPONSE_HEADER: &str = "x-authenticateresponse";
pub const XAI_CONV_ID_HEADER: &str = "x-grok-conv-id";
pub const XAI_REQ_ID_HEADER: &str = "x-grok-req-id";
pub const XAI_SESSION_ID_HEADER: &str = "x-grok-session-id";

pub const KIMI_CLI_VERSION: &str = "0.14.0";
pub const KIMI_DEVICE_ID_FILENAME: &str = "kimi-device-id";
pub const KIMI_DEFAULT_OAUTH_HOST: &str = "https://auth.kimi.com";

pub const MUSE_USER_AGENT: &str = "muse-build/1.3.0 (opencodex compatibility)";
pub const MUSE_API_VERSION: &str = "1.0.0";
pub const MUSE_RPC_OVERLOADED: i64 = -32001;
pub const MUSE_RPC_BACKPRESSURED: i64 = -32031;

const XAI_RESPONSES_HOSTS: [&str; 3] = ["api.x.ai", "us.api.x.ai", "cli-chat-proxy.grok.com"];

pub fn is_xai_responses_destination(base_url: &str) -> bool {
    let Ok(parsed) = ParsedUrl::parse(base_url) else {
        return false;
    };
    parsed.is_default_https() && XAI_RESPONSES_HOSTS.contains(&parsed.host.as_str())
}

/// True ONLY for xAI's Grok CLI OAuth proxy (`https://cli-chat-proxy.grok.com`), whose stream can
/// emit cumulative or repeated `output_text.delta` snapshots.
pub fn is_xai_grok_cli_responses_destination(base_url: &str) -> bool {
    let Ok(parsed) = ParsedUrl::parse(base_url) else {
        return false;
    };
    parsed.is_default_https() && parsed.host == "cli-chat-proxy.grok.com"
}

pub fn derive_xai_conv_id(prompt_cache_key: &str) -> String {
    let digest = Sha256::digest(prompt_cache_key.as_bytes());
    hex_lower(&digest)[..32].to_owned()
}

#[derive(Debug, Clone)]
pub struct ResolvedXaiTransport {
    pub base_url: String,
    pub headers: OrderedHeaders,
    pub pinned_request_id: String,
    pub delta_mode: XaiDeltaMode,
}

/// Resolves xAI runtime headers, pinned `x-grok-req-id`, OAuth base URL, and delta mode.
pub fn resolve_xai_transport(
    base_url: &str,
    oauth: bool,
    prompt_cache_key: Option<&str>,
    operator_headers: &OrderedHeaders,
    pinned_request_id: Option<&str>,
) -> ResolvedXaiTransport {
    let effective_base = if oauth {
        XAI_GROK_CLI_BASE_URL.to_owned()
    } else {
        base_url.to_owned()
    };
    let affinity = prompt_cache_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(derive_xai_conv_id);
    let request_id = operator_headers
        .get_case_insensitive(XAI_REQ_ID_HEADER)
        .map(ToOwned::to_owned)
        .or_else(|| pinned_request_id.map(ToOwned::to_owned))
        .unwrap_or_else(random_uuid_v4);

    let mut headers = OrderedHeaders::new();
    headers.set("User-Agent", XAI_GROK_USER_AGENT);
    if let Some(ref conv) = affinity {
        headers.set(XAI_CONV_ID_HEADER, conv);
        headers.set(XAI_SESSION_ID_HEADER, conv);
    }
    if oauth {
        headers.set(XAI_CLIENT_IDENTIFIER_HEADER, "opencodex");
        headers.set(XAI_CLIENT_VERSION_HEADER, XAI_GROK_CLIENT_VERSION);
        headers.set(XAI_TOKEN_AUTH_HEADER, "xai-grok-cli");
        headers.set(XAI_AUTH_RESPONSE_HEADER, "authenticate-response");
    }
    for (k, v) in operator_headers.iter() {
        headers.set(k.clone(), v.clone());
    }
    headers.set_if_absent(XAI_REQ_ID_HEADER, &request_id);

    let delta_mode = XaiDeltaMode::for_base_url(&effective_base);
    ResolvedXaiTransport {
        base_url: effective_base,
        headers,
        pinned_request_id: request_id,
        delta_mode,
    }
}

/// Delta normalization mode derived strictly from destination host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XaiDeltaMode {
    /// `cli-chat-proxy.grok.com`: collapses cumulative/repeated snapshots to their unseen suffix.
    CumulativeProxy,
    /// `api.x.ai`, `us.api.x.ai`, and all standard hosts: preserves every incremental token
    /// verbatim (e.g., `"ha"` + `"ha"` -> `"haha"`).
    IncrementalPublicApi,
}

impl XaiDeltaMode {
    pub fn for_base_url(base_url: &str) -> Self {
        if is_xai_grok_cli_responses_destination(base_url) {
            Self::CumulativeProxy
        } else {
            Self::IncrementalPublicApi
        }
    }
}

/// Stateful per-(output_index, content_index) delta normalizer matching TS
/// `createGrokUpstreamEnvelopeEchoBlockRewrite`.
#[derive(Debug, Clone)]
pub struct XaiDeltaNormalizer {
    mode: XaiDeltaMode,
    seen_by_part: HashMap<(u32, u32), String>,
}

impl XaiDeltaNormalizer {
    pub fn new(mode: XaiDeltaMode) -> Self {
        Self {
            mode,
            seen_by_part: HashMap::new(),
        }
    }

    pub fn for_base_url(base_url: &str) -> Self {
        Self::new(XaiDeltaMode::for_base_url(base_url))
    }

    pub fn mode(&self) -> XaiDeltaMode {
        self.mode
    }

    pub fn normalize_delta(
        &mut self,
        output_index: u32,
        content_index: u32,
        delta: &str,
    ) -> Option<String> {
        let seen = self
            .seen_by_part
            .entry((output_index, content_index))
            .or_default();
        match self.mode {
            XaiDeltaMode::IncrementalPublicApi => {
                seen.push_str(delta);
                Some(delta.to_owned())
            }
            XaiDeltaMode::CumulativeProxy => {
                if let Some(novel) = delta.strip_prefix(seen.as_str()) {
                    if novel.is_empty() {
                        return None;
                    }
                    let out = novel.to_owned();
                    *seen = delta.to_owned();
                    Some(out)
                } else {
                    if delta.is_empty() {
                        return None;
                    }
                    seen.push_str(delta);
                    Some(delta.to_owned())
                }
            }
        }
    }

    pub fn accumulated_text(&self, output_index: u32, content_index: u32) -> &str {
        self.seen_by_part
            .get(&(output_index, content_index))
            .map_or("", String::as_str)
    }
}

/// Persists or loads the 32-hex Kimi device ID under `<config_dir>/kimi-device-id`, rejecting
/// symlink targets and using mode `0o600` on Unix (portable across Linux/macOS/Windows).
pub fn load_or_create_kimi_device_id(config_dir: &Path) -> Result<String, String> {
    let path = config_dir.join(KIMI_DEVICE_ID_FILENAME);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("kimi-device-id must be a regular file, not a symlink".to_owned());
        }
        let existing =
            fs::read_to_string(&path).map_err(|e| format!("failed to read kimi-device-id: {e}"))?;
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    fs::create_dir_all(config_dir).map_err(|e| format!("failed to create config dir: {e}"))?;
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| format!("failed to generate kimi device id: {e}"))?;
    let id = hex_lower(&raw);
    let tmp = config_dir.join(format!(".{KIMI_DEVICE_ID_FILENAME}-{}.tmp", &id[..8]));
    let mut file = open_private_file(&tmp)?;
    file.write_all(format!("{id}\n").as_bytes())
        .map_err(|e| format!("failed to write kimi-device-id: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("failed to sync kimi-device-id: {e}"))?;
    drop(file);
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to persist kimi-device-id: {e}")
    })?;
    Ok(id)
}

fn open_private_file(path: &Path) -> Result<fs::File, String> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| format!("failed to open temp device-id file: {e}"))
}

pub fn kimi_common_headers(
    device_id: &str,
    device_name: &str,
    device_model: &str,
    os_version: &str,
) -> OrderedHeaders {
    OrderedHeaders::from_pairs([
        ("User-Agent", format!("KimiCLI/{KIMI_CLI_VERSION}")),
        ("X-Msh-Platform", "kimi_code_cli".to_owned()),
        ("X-Msh-Version", KIMI_CLI_VERSION.to_owned()),
        ("X-Msh-Device-Name", device_name.to_owned()),
        ("X-Msh-Device-Model", device_model.to_owned()),
        ("X-Msh-Os-Version", os_version.to_owned()),
        ("X-Msh-Device-Id", device_id.to_owned()),
    ])
}

pub fn muse_static_headers() -> OrderedHeaders {
    OrderedHeaders::from_pairs([
        ("User-Agent", MUSE_USER_AGENT.to_owned()),
        ("x-api-version", MUSE_API_VERSION.to_owned()),
    ])
}

pub fn validate_muse_api_key_format(api_key: &str) -> bool {
    let mut parts = api_key.split('|');
    let (Some("LLM"), Some(digits), Some(token), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && token.len() >= 10
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    OpenAiChat,
    OpenAiResponses,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundWireKind {
    Responses,
    Chat,
    Anthropic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorAuthMode {
    OAuth,
    Key,
}

/// Model-specific wire format selection matching `PROVIDER_REGISTRY` `modelWireDefaults`.
pub fn select_vendor_wire_format(
    provider_id: &str,
    model_id: &str,
    inbound: InboundWireKind,
    auth_mode: VendorAuthMode,
) -> WireFormat {
    let m = model_id.trim().to_ascii_lowercase();
    match provider_id {
        "xai" => {
            if m == "grok-4.20-multi-agent-0309" {
                return WireFormat::OpenAiResponses;
            }
            if inbound == InboundWireKind::Responses
                && auth_mode == VendorAuthMode::OAuth
                && matches!(
                    m.as_str(),
                    "grok-5-beta" | "grok-4.7" | "grok-4.7-build-fast" | "grok-4.6" | "grok-4.5"
                )
            {
                return WireFormat::OpenAiResponses;
            }
            WireFormat::OpenAiChat
        }
        "grok-legacy-oauth" => {
            if m == "grok-5-beta"
                && inbound == InboundWireKind::Responses
                && auth_mode == VendorAuthMode::OAuth
            {
                WireFormat::OpenAiResponses
            } else {
                WireFormat::OpenAiChat
            }
        }
        "kimi" | "kimi-code" => WireFormat::OpenAiChat,
        "kimi-responses" | "meta-muse" => WireFormat::OpenAiResponses,
        "github-copilot" => {
            if matches!(
                m.as_str(),
                "gpt-5.3-codex"
                    | "gpt-5.4"
                    | "gpt-5.4-mini"
                    | "gpt-5.5"
                    | "gpt-5.6-luna"
                    | "gpt-5.6-sol"
                    | "gpt-5.6-terra"
                    | "gpt-6-astra"
                    | "gpt-6-sol"
                    | "gpt-6-luna"
                    | "gpt-6.1-sol"
                    | "gpt-6.1-terra"
                    | "gpt-6.2-sol"
                    | "gpt-6.2-astra"
                    | "gpt-6.3-astra"
                    | "grok-4.5"
                    | "grok-4.6"
                    | "mai-code-1.1-flash"
                    | "mai-code-1-flash-picker"
            ) {
                WireFormat::OpenAiResponses
            } else {
                WireFormat::OpenAiChat
            }
        }
        _ => WireFormat::OpenAiChat,
    }
}
