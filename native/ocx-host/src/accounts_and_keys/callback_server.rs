use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::Incoming;
use hyper::header::{CONNECTION, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::accounts_and_keys::atomic_io::parse_query_params;
use crate::management::{RespBody, full_bytes_body};
use crate::secret::{SecretString, constant_time_eq_bytes};

pub const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_CALLBACK_PATH: &str = "/callback";
const MAX_CONCURRENT_CALLBACK_CONNS: usize = 16;
const CONN_TIMEOUT: Duration = Duration::from_secs(10);

const SUCCESS_HTML: &str = "<!doctype html><html><body><h2>Login complete</h2><p>You can close this tab and return to opencodex.</p></body></html>";

#[derive(Debug, Clone)]
pub struct CallbackConfig {
    pub preferred_port: u16,
    pub callback_path: String,
    pub callback_hostname: String,
    pub bind_hostname: String,
    pub fixed_redirect_uri: Option<String>,
    pub allow_manual_paste_fallback: bool,
    pub timeout: Duration,
}

impl Default for CallbackConfig {
    fn default() -> Self {
        Self {
            preferred_port: 0,
            callback_path: DEFAULT_CALLBACK_PATH.to_owned(),
            callback_hostname: "localhost".to_owned(),
            bind_hostname: "127.0.0.1".to_owned(),
            fixed_redirect_uri: None,
            allow_manual_paste_fallback: true,
            timeout: DEFAULT_CALLBACK_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CallbackReceipt {
    pub code: SecretString,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackServerError {
    PortInUse { port: u16 },
    BindFailed(String),
    Timeout,
    Cancelled,
    ProviderError(String),
}

pub enum CallbackBinding {
    Listening(CallbackServerHandle),
    ManualOnly { redirect_uri: String },
}

pub struct CallbackServerHandle {
    pub redirect_uri: String,
    pub bound_port: u16,
    user_cancel: CancellationToken,
    shutdown: CancellationToken,
    rx: oneshot::Receiver<Result<CallbackReceipt, CallbackServerError>>,
    tasks: Vec<JoinHandle<()>>,
}

impl CallbackServerHandle {
    pub fn cancel(&self) {
        self.user_cancel.cancel();
        self.shutdown.cancel();
    }

    pub async fn wait(mut self, timeout: Duration) -> Result<CallbackReceipt, CallbackServerError> {
        let res = tokio::select! {
            biased;
            recv = &mut self.rx => match recv {
                Ok(inner) => inner,
                Err(_) => Err(CallbackServerError::Cancelled),
            },
            _ = self.user_cancel.cancelled() => Err(CallbackServerError::Cancelled),
            _ = tokio::time::sleep(timeout) => Err(CallbackServerError::Timeout),
        };
        self.shutdown().await;
        res
    }

    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        let tasks = std::mem::take(&mut self.tasks);
        for task in tasks {
            let _ = task.await;
        }
    }
}

impl Drop for CallbackServerHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn loopback_bind_ips(
    callback_hostname: &str,
    bind_hostname: &str,
) -> Result<Vec<IpAddr>, String> {
    let primary: IpAddr = match bind_hostname.trim() {
        "127.0.0.1" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "::1" | "[::1]" => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => {
            return Err(format!(
                "refusing non-loopback OAuth callback bind host: {other}"
            ));
        }
    };
    if callback_hostname.trim().eq_ignore_ascii_case("localhost")
        && primary == IpAddr::V4(Ipv4Addr::LOCALHOST)
    {
        Ok(vec![primary, IpAddr::V6(Ipv6Addr::LOCALHOST)])
    } else {
        Ok(vec![primary])
    }
}

pub async fn start_callback_server(
    cfg: &CallbackConfig,
    expected_state: String,
) -> Result<CallbackBinding, CallbackServerError> {
    let bind_ips = loopback_bind_ips(&cfg.callback_hostname, &cfg.bind_hostname)
        .map_err(CallbackServerError::BindFailed)?;

    let listeners = match bind_loopback_listeners(&bind_ips, cfg.preferred_port).await {
        Ok(list) => list,
        Err(CallbackServerError::PortInUse { port }) => {
            if let Some(fixed) = cfg.fixed_redirect_uri.as_ref() {
                if cfg.allow_manual_paste_fallback {
                    return Ok(CallbackBinding::ManualOnly {
                        redirect_uri: fixed.clone(),
                    });
                }
                return Err(CallbackServerError::PortInUse { port });
            }
            bind_loopback_listeners(&bind_ips, 0).await?
        }
        Err(other) => return Err(other),
    };

    let bound_port = listeners[0]
        .local_addr()
        .map_err(|e| CallbackServerError::BindFailed(e.to_string()))?
        .port();
    let redirect_uri = cfg.fixed_redirect_uri.clone().unwrap_or_else(|| {
        format!(
            "http://{}:{}{}",
            cfg.callback_hostname, bound_port, cfg.callback_path
        )
    });

    let user_cancel = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let (tx, rx) = oneshot::channel();
    let shared_tx = Arc::new(Mutex::new(Some(tx)));
    let expected_path = Arc::new(cfg.callback_path.clone());
    let expected_state = Arc::new(expected_state);
    let mut tasks = Vec::with_capacity(listeners.len());

    for listener in listeners {
        let shutdown_clone = shutdown.clone();
        let tx_clone = Arc::clone(&shared_tx);
        let path_clone = Arc::clone(&expected_path);
        let state_clone = Arc::clone(&expected_state);
        let serve = async move {
            let mut conns: JoinSet<()> = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_clone.cancelled() => break,
                    Some(_) = conns.join_next(), if !conns.is_empty() => {}
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        while conns.try_join_next().is_some() {}
                        if conns.len() >= MAX_CONCURRENT_CALLBACK_CONNS {
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_nodelay(true);
                        let tx_req = Arc::clone(&tx_clone);
                        let path_req = Arc::clone(&path_clone);
                        let state_req = Arc::clone(&state_clone);
                        let shutdown_req = shutdown_clone.clone();
                        conns.spawn(async move {
                            let io = TokioIo::new(stream);
                            let conn_outcome: ConnOutcomeSlot = Arc::new(Mutex::new(None));
                            let outcome_svc = Arc::clone(&conn_outcome);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let path_inner = Arc::clone(&path_req);
                                let state_inner = Arc::clone(&state_req);
                                let outcome_inner = Arc::clone(&outcome_svc);
                                async move {
                                    Ok::<Response<RespBody>, Infallible>(handle_callback_http(
                                        req,
                                        &path_inner,
                                        &state_inner,
                                        &outcome_inner,
                                    ))
                                }
                            });
                            let conn = http1::Builder::new()
                                .keep_alive(false)
                                .timer(TokioTimer::new())
                                .header_read_timeout(CONN_TIMEOUT)
                                .serve_connection(io, svc);
                            // Finish flushing the HTML response before delivering the receipt and
                            // cancelling the listener loop so the browser always receives the page.
                            let _ = tokio::time::timeout(CONN_TIMEOUT, conn).await;
                            if let Some(outcome) =
                                conn_outcome.lock().unwrap_or_else(|e| e.into_inner()).take()
                            {
                                if let Some(sender) =
                                    tx_req.lock().unwrap_or_else(|e| e.into_inner()).take()
                                {
                                    let _ = sender.send(outcome);
                                }
                                shutdown_req.cancel();
                            }
                        });
                    }
                }
            }
            conns.abort_all();
            while conns.join_next().await.is_some() {}
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "CallbackServerHandle joins every listener task on wait/shutdown"
        )]
        let handle = tokio::spawn(serve);
        tasks.push(handle);
    }

    Ok(CallbackBinding::Listening(CallbackServerHandle {
        redirect_uri,
        bound_port,
        user_cancel,
        shutdown,
        rx,
        tasks,
    }))
}

async fn bind_loopback_listeners(
    ips: &[IpAddr],
    port: u16,
) -> Result<Vec<TcpListener>, CallbackServerError> {
    let primary_ip = ips[0];
    let primary = TcpListener::bind(SocketAddr::new(primary_ip, port))
        .await
        .map_err(|e| map_bind_err(e, port))?;
    let actual_port = primary
        .local_addr()
        .map_err(|e| CallbackServerError::BindFailed(e.to_string()))?
        .port();
    let mut out = vec![primary];
    for &extra_ip in &ips[1..] {
        match TcpListener::bind(SocketAddr::new(extra_ip, actual_port)).await {
            Ok(listener) => out.push(listener),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                // Another process holds ::1 on this port; drop IPv4 listener and treat port as busy.
                drop(out);
                return Err(CallbackServerError::PortInUse { port: actual_port });
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

fn map_bind_err(err: std::io::Error, port: u16) -> CallbackServerError {
    if err.kind() == std::io::ErrorKind::AddrInUse {
        CallbackServerError::PortInUse { port }
    } else {
        CallbackServerError::BindFailed(err.to_string())
    }
}

type ConnOutcomeSlot = Arc<Mutex<Option<Result<CallbackReceipt, CallbackServerError>>>>;

fn handle_callback_http(
    req: Request<Incoming>,
    expected_path: &str,
    expected_state: &str,
    conn_outcome: &ConnOutcomeSlot,
) -> Response<RespBody> {
    if req.uri().path() != expected_path {
        return closing_html_response(StatusCode::NOT_FOUND, &error_html("Not found"));
    }
    let params = parse_query_params(req.uri().query());
    let state = params
        .iter()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let state_valid =
        !state.is_empty() && constant_time_eq_bytes(state.as_bytes(), expected_state.as_bytes());

    if let Some((_, err_param)) = params.iter().find(|(k, _)| k == "error") {
        // Require a matching state before aborting the flow to prevent cross-site CSRF DoS.
        if !state_valid {
            return closing_html_response(
                StatusCode::BAD_REQUEST,
                &error_html("State mismatch. Please retry login from opencodex."),
            );
        }
        let desc = params
            .iter()
            .find(|(k, _)| k == "error_description")
            .map(|(_, v)| v.as_str())
            .unwrap_or(err_param.as_str());
        let msg = format!("Provider rejected login: {desc}");
        *conn_outcome.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Err(CallbackServerError::ProviderError(msg.clone())));
        return closing_html_response(StatusCode::BAD_REQUEST, &error_html(&msg));
    }

    let code = params
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    if code.is_empty() || state.is_empty() {
        return closing_html_response(
            StatusCode::BAD_REQUEST,
            &error_html("Missing authorization code or state."),
        );
    }
    if !state_valid {
        return closing_html_response(
            StatusCode::BAD_REQUEST,
            &error_html("State mismatch. Please retry login from opencodex."),
        );
    }

    *conn_outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ok(CallbackReceipt {
        code: SecretString::new(code),
        state: state.to_owned(),
    }));
    closing_html_response(StatusCode::OK, SUCCESS_HTML)
}

fn closing_html_response(status: StatusCode, html: &str) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .header(CONNECTION, "close")
        .body(full_bytes_body(Bytes::from(html.as_bytes().to_vec())))
        .expect("valid html response")
}

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn error_html(message: &str) -> String {
    format!(
        "<!doctype html><html><body><h2>Login failed</h2><p>{}</p></body></html>",
        escape_html(message)
    )
}
