//! Strict HTTPS host-pinning, canonical URL normalization, and inference-path guards.
//! Ensures zero credential bytes are ever sent to lookalike hosts, non-HTTPS origins,
//! raw IP literals, or inference endpoints during quota polling and paid redemptions.

use std::fmt;
use std::net::IpAddr;

/// Canonicalized HTTPS URL validated against host-pinning and authority-smuggling rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedHttpsUrl {
    pub host: String,
    pub path: String,
    pub query: Option<String>,
}

impl PinnedHttpsUrl {
    pub fn origin(&self) -> String {
        format!("https://{}", self.host)
    }

    pub fn canonical_base(&self) -> String {
        format!("https://{}{}", self.host, self.path)
    }

    pub fn canonical_url(&self) -> String {
        let base = self.canonical_base();
        match &self.query {
            Some(q) if !q.is_empty() => format!("{base}?{q}"),
            _ => base,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPinError {
    pub reason: String,
}

impl HostPinError {
    pub(crate) fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for HostPinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for HostPinError {}

fn is_numeric_or_hex_ip_label(host: &str) -> bool {
    if host.parse::<u128>().is_ok() {
        return true;
    }
    if let Some(hex) = host.strip_prefix("0x").or_else(|| host.strip_prefix("0X"))
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return true;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && (label.bytes().all(|b| b.is_ascii_digit())
                || label
                    .strip_prefix("0x")
                    .or_else(|| label.strip_prefix("0X"))
                    .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit())))
    })
}

/// Strictly parse and normalize an HTTPS URL before any credential header is attached.
/// Rejects non-HTTPS, non-ASCII/homoglyph hosts, userinfo (`@`), backslashes, fragments,
/// control characters, IP/numeric literals, single-label hosts, non-443 ports, trailing dots,
/// empty labels, and path traversal segments.
pub fn parse_strict_https_url(
    raw: &str,
    allow_query: bool,
) -> Result<PinnedHttpsUrl, HostPinError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HostPinError::new("empty url"));
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(HostPinError::new("control or whitespace character in url"));
    }
    if trimmed.contains('#') {
        return Err(HostPinError::new("fragment not allowed"));
    }
    if trimmed.contains('\\') {
        return Err(HostPinError::new("backslash not allowed in url"));
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(HostPinError::new("only https scheme is permitted"));
    };
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(HostPinError::new("missing authority host"));
    }
    if authority.contains('@') || authority.contains('%') {
        return Err(HostPinError::new(
            "userinfo or percent encoding in authority forbidden",
        ));
    }
    if authority.starts_with('[') || authority.ends_with(']') {
        return Err(HostPinError::new("bracketed IP literal not allowed"));
    }
    let (raw_host, port_opt) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if raw_host.contains(':') {
        return Err(HostPinError::new("multiple colons in authority"));
    }
    if let Some(port) = port_opt
        && port != "443"
    {
        return Err(HostPinError::new(
            "non-default port forbidden on pinned origin",
        ));
    }
    if !raw_host.is_ascii() {
        return Err(HostPinError::new(
            "non-ASCII or homoglyph host forbidden on pinned origin",
        ));
    }
    if raw_host.is_empty() || raw_host.ends_with('.') || raw_host.starts_with('.') {
        return Err(HostPinError::new("invalid leading or trailing dot in host"));
    }
    let ascii_host = idna::domain_to_ascii_cow(raw_host.as_bytes(), idna::AsciiDenyList::URL)
        .map_err(|_| HostPinError::new("IDNA host normalization failed"))?
        .to_ascii_lowercase();
    if ascii_host.is_empty()
        || !ascii_host.contains('.')
        || ascii_host.ends_with('.')
        || ascii_host.split('.').any(|label| label.is_empty())
    {
        return Err(HostPinError::new(
            "single-label, empty, or trailing label host forbidden",
        ));
    }
    if ascii_host.parse::<IpAddr>().is_ok() || is_numeric_or_hex_ip_label(&ascii_host) {
        return Err(HostPinError::new("raw or numeric IP host not allowed"));
    }
    let (raw_path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => {
            if !allow_query {
                return Err(HostPinError::new("query string not allowed in base url"));
            }
            (p, Some(q.to_owned()))
        }
        None => (path_and_query, None),
    };
    if raw_path.contains("//") {
        return Err(HostPinError::new("double slash in path forbidden"));
    }
    for segment in raw_path.split('/') {
        if segment == "." || segment == ".." {
            return Err(HostPinError::new("dot path segment forbidden"));
        }
    }
    let clean_path = raw_path.trim_end_matches('/').to_owned();
    Ok(PinnedHttpsUrl {
        host: ascii_host,
        path: clean_path,
        query,
    })
}

/// Validate a target URL against an exact set of allowed canonical lowercase hosts.
pub fn validate_pinned_target_url(
    raw_url: &str,
    allowed_hosts: &[&str],
) -> Result<PinnedHttpsUrl, HostPinError> {
    let parsed = parse_strict_https_url(raw_url, true)?;
    if !allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&parsed.host))
    {
        return Err(HostPinError::new(format!(
            "host '{}' is not in pinned allowlist",
            parsed.host
        )));
    }
    Ok(parsed)
}

/// Reject any model-inference endpoint (including `%`-encoded bypasses) so quota polling
/// never triggers a billable model turn.
pub fn is_forbidden_inference_path(path: &str) -> bool {
    if path.contains('%') {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('/');
    trimmed.ends_with("/responses")
        || trimmed.ends_with("/chat/completions")
        || trimmed.ends_with("/completions")
        || trimmed.ends_with("/messages")
        || trimmed.contains(":generatecontent")
        || trimmed.contains(":streamgeneratecontent")
        || trimmed.contains("/streamchat")
}
