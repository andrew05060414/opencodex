//! SSRF-safe, DNS-pinned HTTP/1.1 provider `/models` fetcher
//! (`src/codex/catalog/http-discovery.ts`).

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Empty, Limited};
use hyper::header::{ACCEPT, AUTHORIZATION, HOST, HeaderName, HeaderValue, USER_AGENT};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_rustls::{TlsConnector, rustls};
use tokio_util::sync::CancellationToken;

use crate::catalog::payload_parse::{is_blocked_resolved_ip, is_unconditionally_blocked_hostname};
pub use crate::catalog::payload_parse::{parse_models_payload, provider_models_url};
use crate::catalog::{CatalogModel, DiscoveryFailureReason, ProviderAuthMode};
use crate::secret::{SecretString, redact_text, redact_url_userinfo};
use crate::security::is_restricted_hostname;

pub const DEFAULT_FETCH_TIMEOUT_MS: u64 = 10_000;
pub const MAX_DISCOVERY_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_DISCOVERY_MODELS: usize = 5_000;
pub const MAX_MODEL_ID_LEN: usize = 256;
pub const MAX_OWNED_BY_LEN: usize = 128;

#[derive(Clone)]
pub struct ProviderFetchRequest {
    pub provider_name: String,
    pub adapter: String,
    pub base_url: String,
    pub auth_mode: ProviderAuthMode,
    pub api_key: Option<SecretString>,
    pub allow_private_network: bool,
    pub timeout_ms: u64,
    pub max_response_bytes: usize,
    pub max_models: usize,
    pub skip_invalid_rows: bool,
    pub custom_headers: Vec<(String, String)>,
}

impl fmt::Debug for ProviderFetchRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self
            .custom_headers
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        f.debug_struct("ProviderFetchRequest")
            .field("provider_name", &self.provider_name)
            .field("adapter", &self.adapter)
            .field("base_url", &redact_url_userinfo(&self.base_url))
            .field("auth_mode", &self.auth_mode)
            .field("api_key", &self.api_key)
            .field("allow_private_network", &self.allow_private_network)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_models", &self.max_models)
            .field("skip_invalid_rows", &self.skip_invalid_rows)
            .field("custom_header_names", &header_names)
            .finish()
    }
}

impl ProviderFetchRequest {
    pub fn new(
        provider_name: impl Into<String>,
        adapter: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            provider_name: provider_name.into(),
            adapter: adapter.into(),
            base_url: base_url.into(),
            auth_mode: ProviderAuthMode::ApiKey,
            api_key: None,
            allow_private_network: false,
            timeout_ms: DEFAULT_FETCH_TIMEOUT_MS,
            max_response_bytes: MAX_DISCOVERY_RESPONSE_BYTES,
            max_models: MAX_DISCOVERY_MODELS,
            skip_invalid_rows: false,
            custom_headers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFetchResult {
    pub models: Vec<CatalogModel>,
    pub raw_count: usize,
    pub skipped_invalid_rows: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderFetchError {
    InvalidUrl(String),
    Blocked(String),
    Network(String),
    Timeout,
    HttpStatus { status: u16, message: String },
    InvalidResponse(String),
    Cancelled,
}

impl ProviderFetchError {
    pub fn failure_reason(&self) -> (DiscoveryFailureReason, Option<u16>) {
        match self {
            Self::HttpStatus { status, .. } => (DiscoveryFailureReason::Http, Some(*status)),
            Self::Blocked(_) | Self::InvalidUrl(_) => (DiscoveryFailureReason::Blocked, None),
            Self::InvalidResponse(_) => (DiscoveryFailureReason::InvalidResponse, None),
            Self::Network(_) | Self::Timeout | Self::Cancelled => {
                (DiscoveryFailureReason::Network, None)
            }
        }
    }
}

impl fmt::Display for ProviderFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid discovery URL: {}", redact_text(msg)),
            Self::Blocked(msg) => write!(f, "discovery destination blocked: {}", redact_text(msg)),
            Self::Network(msg) => write!(f, "discovery network error: {}", redact_text(msg)),
            Self::Timeout => f.write_str("discovery request timed out"),
            Self::HttpStatus { status, message } => {
                write!(f, "discovery HTTP {status}: {}", redact_text(message))
            }
            Self::InvalidResponse(msg) => {
                write!(f, "invalid discovery response: {}", redact_text(msg))
            }
            Self::Cancelled => f.write_str("discovery request cancelled"),
        }
    }
}

impl std::error::Error for ProviderFetchError {}

pub type BoxFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ProviderFetchResult, ProviderFetchError>> + Send + 'a>>;

pub trait ProviderFetcher: Send + Sync {
    fn fetch_models<'a>(
        &'a self,
        request: &'a ProviderFetchRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFetchFuture<'a>;
}

#[derive(Clone, PartialEq, Eq)]
struct ParsedDiscoveryUrl {
    https: bool,
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_discovery_url(raw: &str) -> Result<ParsedDiscoveryUrl, ProviderFetchError> {
    let trimmed = raw.trim();
    let safe_url = redact_url_userinfo(trimmed);
    if trimmed.contains('#') {
        return Err(ProviderFetchError::InvalidUrl(format!(
            "URI fragment not allowed in '{safe_url}'"
        )));
    }
    let (https, default_port, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (true, 443, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (false, 80, rest)
    } else {
        return Err(ProviderFetchError::InvalidUrl(
            "unsupported scheme".to_owned(),
        ));
    };
    let (authority, raw_path) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(ProviderFetchError::InvalidUrl(format!(
            "invalid authority in '{safe_url}'"
        )));
    }
    let (host, port) = parse_authority(authority, default_port, &safe_url)?;
    if https && ServerName::try_from(host.as_str()).is_err() {
        return Err(ProviderFetchError::InvalidUrl(
            "invalid TLS server name".to_owned(),
        ));
    }
    let host_header = if port == default_port {
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        }
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let path_and_query = if raw_path.is_empty() {
        "/".to_owned()
    } else if raw_path.starts_with('?') {
        format!("/{raw_path}")
    } else {
        raw_path.to_owned()
    };
    if path_and_query.starts_with("//")
        || path_and_query.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || hyper::Uri::try_from(path_and_query.as_str()).is_err()
    {
        return Err(ProviderFetchError::InvalidUrl(format!(
            "invalid HTTP request target in '{safe_url}'"
        )));
    }
    Ok(ParsedDiscoveryUrl {
        https,
        host,
        port,
        host_header,
        path_and_query,
    })
}

fn parse_authority(
    authority: &str,
    default_port: u16,
    safe_url: &str,
) -> Result<(String, u16), ProviderFetchError> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let end = bracketed.find(']').ok_or_else(|| {
            ProviderFetchError::InvalidUrl(format!("malformed IPv6 '{safe_url}'"))
        })?;
        let host = bracketed[..end].to_owned();
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(ProviderFetchError::InvalidUrl(format!(
                "invalid IPv6 host in '{safe_url}'"
            )));
        }
        let after = &bracketed[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| {
                ProviderFetchError::InvalidUrl(format!("invalid port in '{safe_url}'"))
            })?
        } else if after.is_empty() {
            default_port
        } else {
            return Err(ProviderFetchError::InvalidUrl(format!(
                "invalid authority in '{safe_url}'"
            )));
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        Some((host, port_str)) if !host.is_empty() => {
            let port = port_str.parse::<u16>().map_err(|_| {
                ProviderFetchError::InvalidUrl(format!("invalid port in '{safe_url}'"))
            })?;
            Ok((host.to_owned(), port))
        }
        Some(_) => Err(ProviderFetchError::InvalidUrl(format!(
            "missing host in '{safe_url}'"
        ))),
        None => Ok((authority.to_owned(), default_port)),
    }
}

#[expect(
    deprecated,
    reason = "ocx-host uses the ring provider, consistent with upstream_http"
)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::ring::default_provider().into()
}

pub struct HttpProviderFetcher {
    tls: TlsConnector,
}

impl Default for HttpProviderFetcher {
    fn default() -> Self {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut config = rustls::ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .expect("ring supports default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            tls: TlsConnector::from(Arc::new(config)),
        }
    }
}

impl HttpProviderFetcher {
    pub fn new() -> Self {
        Self::default()
    }

    async fn send_get(
        &self,
        url: &ParsedDiscoveryUrl,
        request: &ProviderFetchRequest,
        cancel: &CancellationToken,
    ) -> Result<(StatusCode, Vec<u8>), ProviderFetchError> {
        let budget = Duration::from_millis(request.timeout_ms.max(100));
        let deadline = Instant::now() + budget;
        let key = request
            .api_key
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty());

        if is_unconditionally_blocked_hostname(&url.host) {
            return Err(ProviderFetchError::Blocked(format!(
                "metadata or unsafe destination '{}' is unconditionally blocked",
                url.host
            )));
        }
        if !request.allow_private_network && is_restricted_hostname(&url.host) {
            return Err(ProviderFetchError::Blocked(format!(
                "private network access disabled for host '{}'",
                url.host
            )));
        }

        let addrs: Vec<SocketAddr> = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderFetchError::Cancelled),
            res = timeout_at(deadline, lookup_host((url.host.as_str(), url.port))) => match res {
                Ok(Ok(iter)) => iter.collect(),
                Ok(Err(err)) => return Err(ProviderFetchError::Network(err.to_string())),
                Err(_) => return Err(ProviderFetchError::Timeout),
            },
        };
        if addrs.is_empty() {
            return Err(ProviderFetchError::Network(
                "DNS returned no addresses".to_owned(),
            ));
        }
        if !url.https && key.is_some() && addrs.iter().any(|addr| !addr.ip().is_loopback()) {
            return Err(ProviderFetchError::Blocked(
                "refusing cleartext credential to non-loopback address".to_owned(),
            ));
        }
        if addrs
            .iter()
            .any(|addr| is_blocked_resolved_ip(addr.ip(), request.allow_private_network))
        {
            return Err(ProviderFetchError::Blocked(
                "resolved address is in a blocked or restricted network".to_owned(),
            ));
        }

        let http_req = build_get_request(url, request, key)?;
        let stream = self.connect_first(&addrs, deadline, cancel).await?;
        let (resp, _conn_guard) = if url.https {
            let server_name = ServerName::try_from(url.host.clone()).map_err(|_| {
                ProviderFetchError::InvalidUrl("invalid TLS server name".to_owned())
            })?;
            let tls_stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderFetchError::Cancelled),
                res = timeout_at(deadline, self.tls.connect(server_name, stream)) => match res {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => return Err(ProviderFetchError::Network(format!("TLS handshake: {e}"))),
                    Err(_) => return Err(ProviderFetchError::Timeout),
                },
            };
            send_http1_request(tls_stream, http_req, deadline, cancel).await?
        } else {
            send_http1_request(stream, http_req, deadline, cancel).await?
        };

        let status = resp.status();
        if !status.is_success() {
            return Ok((status, Vec::new()));
        }
        let cap = request.max_response_bytes.min(MAX_DISCOVERY_RESPONSE_BYTES);
        let limited = Limited::new(resp.into_body(), cap);
        let collected = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderFetchError::Cancelled),
            res = timeout_at(deadline, limited.collect()) => match res {
                Ok(Ok(bytes)) => bytes.to_bytes().to_vec(),
                Ok(Err(err)) => {
                    if err.downcast_ref::<http_body_util::LengthLimitError>().is_some() {
                        return Err(ProviderFetchError::InvalidResponse(
                            "response exceeded byte limit".to_owned(),
                        ));
                    }
                    return Err(ProviderFetchError::Network(err.to_string()));
                }
                Err(_) => return Err(ProviderFetchError::Timeout),
            },
        };
        Ok((status, collected))
    }

    async fn connect_first(
        &self,
        addrs: &[SocketAddr],
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<TcpStream, ProviderFetchError> {
        let mut last_err = ProviderFetchError::Timeout;
        for (idx, &addr) in addrs.iter().enumerate() {
            let now = Instant::now();
            if now >= deadline {
                return Err(ProviderFetchError::Timeout);
            }
            let remaining = (deadline - now) / (addrs.len() - idx) as u32;
            let res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderFetchError::Cancelled),
                r = timeout(remaining, TcpStream::connect(addr)) => r,
            };
            match res {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Ok(Err(err)) => last_err = ProviderFetchError::Network(err.to_string()),
                Err(_) => last_err = ProviderFetchError::Timeout,
            }
        }
        Err(last_err)
    }
}

fn is_protected_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "content-length"
            | "transfer-encoding"
            | "connection"
    )
}

fn build_get_request(
    url: &ParsedDiscoveryUrl,
    request: &ProviderFetchRequest,
    key: Option<&str>,
) -> Result<Request<Empty<bytes::Bytes>>, ProviderFetchError> {
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(&url.path_and_query)
        .header(HOST, &url.host_header)
        .header(ACCEPT, "application/json")
        .header(USER_AGENT, "opencodex");
    if let Some(secret) = key {
        if request.adapter == "anthropic" {
            let mut val = HeaderValue::from_str(secret)
                .map_err(|_| ProviderFetchError::InvalidUrl("invalid api key header".to_owned()))?;
            val.set_sensitive(true);
            builder = builder
                .header("x-api-key", val)
                .header("anthropic-version", "2023-06-01");
        } else {
            let mut val = HeaderValue::from_str(&format!("Bearer {secret}"))
                .map_err(|_| ProviderFetchError::InvalidUrl("invalid bearer header".to_owned()))?;
            val.set_sensitive(true);
            builder = builder.header(AUTHORIZATION, val);
        }
    }
    for (name, value) in &request.custom_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) && !is_protected_header(&hn)
        {
            builder = builder.header(hn, hv);
        }
    }
    builder
        .body(Empty::<bytes::Bytes>::new())
        .map_err(|e| ProviderFetchError::InvalidUrl(e.to_string()))
}

struct ConnAbortGuard(tokio::task::JoinHandle<()>);
impl Drop for ConnAbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn send_http1_request<S>(
    stream: S,
    req: Request<Empty<bytes::Bytes>>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<(hyper::Response<hyper::body::Incoming>, ConnAbortGuard), ProviderFetchError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderFetchError::Cancelled),
        res = timeout_at(deadline, hyper::client::conn::http1::handshake(TokioIo::new(stream))) => match res {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => return Err(ProviderFetchError::Network(e.to_string())),
            Err(_) => return Err(ProviderFetchError::Timeout),
        },
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "ConnAbortGuard aborts the HTTP/1 connection driver when response reading completes or aborts"
    )]
    let conn_handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    let abort_guard = ConnAbortGuard(conn_handle);
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderFetchError::Cancelled),
        res = timeout_at(deadline, sender.send_request(req)) => match res {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(ProviderFetchError::Network(e.to_string())),
            Err(_) => return Err(ProviderFetchError::Timeout),
        },
    };
    Ok((resp, abort_guard))
}

impl ProviderFetcher for HttpProviderFetcher {
    fn fetch_models<'a>(
        &'a self,
        request: &'a ProviderFetchRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFetchFuture<'a> {
        Box::pin(async move {
            let full_url = provider_models_url(&request.base_url);
            let parsed = parse_discovery_url(&full_url)?;
            let (status, body) = self.send_get(&parsed, request, cancel).await?;
            if !status.is_success() {
                return Err(ProviderFetchError::HttpStatus {
                    status: status.as_u16(),
                    message: format!("HTTP {}", status.as_u16()),
                });
            }
            parse_models_payload(
                &request.provider_name,
                &body,
                request.max_models,
                request.skip_invalid_rows,
            )
        })
    }
}
