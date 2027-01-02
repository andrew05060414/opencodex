use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use idna::domain_to_ascii_strict;
use serde::{Deserialize, Serialize};

use crate::secret::{REDACTED, SecretString, redact_url_userinfo};

/// Explicit reason why switching a configured provider to the native Rust engine is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchBlocker {
    pub code: String,
    pub provider: String,
    pub feature: String,
    pub message: String,
}

impl SwitchBlocker {
    pub fn new(
        code: impl Into<String>,
        provider: impl Into<String>,
        feature: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            provider: provider.into(),
            feature: feature.into(),
            message: message.into(),
        }
    }
}

const SENSITIVE_HEADER_NAMES: [&str; 12] = [
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-dsh-auth-token",
    "x-openai-agent-assertion",
    "copilot-session-token",
    "x-auth-token",
    "x-opencodex-api-key",
    "x-goog-api-key",
    "cookie",
    "set-cookie",
];

pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_HEADER_NAMES.contains(&lower.as_str())
}

pub fn has_header_crlf_or_nul(value: &str) -> bool {
    value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
}

/// Ordered, case-preserving HTTP header list matching JS object insertion order.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OrderedHeaders {
    entries: Vec<(String, String)>,
}

impl fmt::Debug for OrderedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        for (k, v) in &self.entries {
            if is_sensitive_header_name(k) {
                list.entry(&(k.as_str(), REDACTED));
            } else {
                list.entry(&(k.as_str(), v.as_str()));
            }
        }
        list.finish()
    }
}

impl OrderedHeaders {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut out = Self::new();
        for (k, v) in pairs {
            out.set(k, v);
        }
        out
    }

    /// Sets a header preserving exact key casing. If an exact-cased key exists, updates in place;
    /// if a different-cased key exists, removes it and appends the new key at the end (matching
    /// TS delete-then-assign semantics).
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        let value = value.into();
        if let Some(entry) = self.entries.iter_mut().find(|(k, _)| k == &name) {
            entry.1 = value;
            return;
        }
        self.remove_case_insensitive(&name);
        self.entries.push((name, value));
    }

    /// Inserts only if no header with the same ASCII case-insensitive name is present.
    pub fn set_if_absent(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        if self.get_case_insensitive(&name).is_none() {
            self.entries.push((name, value.into()));
        }
    }

    /// Removes all headers matching `name` ASCII case-insensitively.
    pub fn remove_case_insensitive(&mut self, name: &str) -> Vec<String> {
        let mut removed = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].0.eq_ignore_ascii_case(name) {
                removed.push(self.entries.remove(i).1);
            } else {
                i += 1;
            }
        }
        removed
    }

    pub fn get_case_insensitive(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn get_exact(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn has_case_insensitive(&self, name: &str) -> bool {
        self.get_case_insensitive(name).is_some()
    }

    pub fn as_slice(&self) -> &[(String, String)] {
        &self.entries
    }

    pub fn iter(&self) -> std::slice::Iter<'_, (String, String)> {
        self.entries.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Checks whether any header name or value contains the raw secret bytes.
    pub fn contains_secret_bytes(&self, secret: &SecretString) -> bool {
        let needle = secret.expose_secret();
        if needle.is_empty() {
            return false;
        }
        self.entries
            .iter()
            .any(|(k, v)| k.contains(needle) || v.contains(needle))
    }
}

/// Strict parsed URL representation for host allowlist and origin checks.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    pub has_userinfo: bool,
    pub path: String,
    pub has_query: bool,
    pub has_fragment: bool,
}

impl fmt::Debug for ParsedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedUrl")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("has_userinfo", &self.has_userinfo)
            .field("path", &self.path)
            .finish()
    }
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let safe = redact_url_userinfo(trimmed);
        if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(format!("malformed URL: {safe}"));
        }
        let Some((raw_scheme, rest)) = trimmed.split_once("://") else {
            return Err(format!("URL missing scheme: {safe}"));
        };
        let scheme = raw_scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "https" | "http" | "wss" | "ws") {
            return Err(format!("unsupported URL scheme '{scheme}': {safe}"));
        }

        let (before_frag, has_fragment) = match rest.split_once('#') {
            Some((before, _)) => (before, true),
            None => (rest, false),
        };
        let (before_query, has_query) = match before_frag.split_once('?') {
            Some((before, _)) => (before, true),
            None => (before_frag, false),
        };
        let (authority, raw_path) = match before_query.find('/') {
            Some(idx) => (&before_query[..idx], &before_query[idx..]),
            None => (before_query, ""),
        };
        if authority.is_empty() || authority.contains('\\') {
            return Err(format!("URL missing authority: {safe}"));
        }
        let (has_userinfo, host_port) = match authority.rsplit_once('@') {
            Some((_, hp)) => (true, hp),
            None => (false, authority),
        };
        if host_port.is_empty() {
            return Err(format!("URL missing host: {safe}"));
        }

        let (raw_host, port) = split_host_port(host_port, &safe)?;
        let host = normalize_host(raw_host, &safe)?;
        let path = if raw_path.is_empty() {
            "/".to_owned()
        } else {
            raw_path.to_owned()
        };

        Ok(Self {
            scheme,
            host,
            port,
            has_userinfo,
            path,
            has_query,
            has_fragment,
        })
    }

    pub fn effective_port(&self) -> u16 {
        let default_port = match self.scheme.as_str() {
            "https" | "wss" => 443,
            _ => 80,
        };
        self.port.unwrap_or(default_port)
    }

    pub fn is_default_https(&self) -> bool {
        self.scheme == "https" && !self.has_userinfo && self.effective_port() == 443
    }

    pub fn origin_tuple(&self) -> (&str, &str, u16) {
        (&self.scheme, &self.host, self.effective_port())
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        self.origin_tuple() == other.origin_tuple()
    }

    pub fn origin_string(&self) -> String {
        let default_port = matches!(
            (self.scheme.as_str(), self.effective_port()),
            ("https" | "wss", 443) | ("http" | "ws", 80)
        );
        let formatted_host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if default_port {
            format!("{}://{}", self.scheme, formatted_host)
        } else {
            format!(
                "{}://{}:{}",
                self.scheme,
                formatted_host,
                self.effective_port()
            )
        }
    }

    pub fn normalized_base_no_query(&self) -> Option<String> {
        if self.has_userinfo || self.has_query || self.has_fragment {
            return None;
        }
        let trimmed_path = self.path.trim_end_matches('/');
        Some(format!("{}{}", self.origin_string(), trimmed_path))
    }

    pub fn is_ip_or_localhost(&self) -> bool {
        if self.host == "localhost" || self.host.ends_with(".localhost") {
            return true;
        }
        self.host.parse::<Ipv4Addr>().is_ok() || self.host.parse::<Ipv6Addr>().is_ok()
    }
}

fn split_host_port<'a>(
    host_port: &'a str,
    safe_url: &str,
) -> Result<(&'a str, Option<u16>), String> {
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, rest)) = after_open.split_once(']') else {
            return Err(format!("unclosed IPv6 host in URL: {safe_url}"));
        };
        if rest.is_empty() {
            return Ok((ipv6, None));
        }
        let Some(port_str) = rest.strip_prefix(':') else {
            return Err(format!("invalid IPv6 port delimiter in URL: {safe_url}"));
        };
        let port = parse_port_str(port_str, safe_url)?;
        return Ok((ipv6, Some(port)));
    }
    match host_port.rsplit_once(':') {
        Some((host, port_str)) if !host.contains(':') => {
            if port_str.is_empty() {
                return Ok((host, None));
            }
            let port = parse_port_str(port_str, safe_url)?;
            Ok((host, Some(port)))
        }
        _ => Ok((host_port, None)),
    }
}

fn parse_port_str(port_str: &str, safe_url: &str) -> Result<u16, String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid port in URL: {safe_url}"));
    }
    let port = port_str
        .parse::<u16>()
        .map_err(|_| format!("out-of-range port in URL: {safe_url}"))?;
    if port == 0 {
        return Err(format!("zero port not allowed in URL: {safe_url}"));
    }
    Ok(port)
}

fn normalize_host(raw_host: &str, safe_url: &str) -> Result<String, String> {
    if raw_host.is_empty() {
        return Err(format!("empty host in URL: {safe_url}"));
    }
    if let Ok(v6) = raw_host.parse::<Ipv6Addr>() {
        return Ok(v6.to_string());
    }
    if let Ok(v4) = raw_host.parse::<Ipv4Addr>() {
        return Ok(v4.to_string());
    }
    if raw_host.contains(':') || raw_host.contains('%') {
        return Err(format!("invalid host in URL: {safe_url}"));
    }
    let ascii = domain_to_ascii_strict(raw_host)
        .map_err(|_| format!("invalid domain host in URL: {safe_url}"))?;
    let lowered = ascii.to_ascii_lowercase();
    if lowered.is_empty() {
        return Err(format!("empty normalized host in URL: {safe_url}"));
    }
    Ok(lowered)
}

/// Validates a redirect location relative to a request URL, rejecting cross-origin redirects
/// when carrying credentials (fail-closed, 0 credential bytes leaked).
pub fn resolve_redirect_target(request_url: &str, location: &str) -> Result<ParsedUrl, String> {
    let base = ParsedUrl::parse(request_url)?;
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return Err("empty redirect location".to_owned());
    }
    if trimmed.contains("://") {
        return ParsedUrl::parse(trimmed);
    }
    if trimmed.starts_with("//") {
        return ParsedUrl::parse(&format!("{}:{trimmed}", base.scheme));
    }
    let path = if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else {
        let dir = match base.path.rfind('/') {
            Some(idx) => &base.path[..=idx],
            None => "/",
        };
        format!("{dir}{trimmed}")
    };
    ParsedUrl::parse(&format!("{}{path}", base.origin_string()))
}

pub fn is_printable_ascii(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

pub fn is_uuid_ascii(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex_lower(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub fn first_header_with_control_bytes(headers: &OrderedHeaders) -> Option<&str> {
    headers
        .iter()
        .find(|(k, v)| has_header_crlf_or_nul(k) || has_header_crlf_or_nul(v))
        .map(|(k, _)| k.as_str())
}
