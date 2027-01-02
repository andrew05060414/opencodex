use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::child_ops::SshOutput;
use super::super::validation::{
    is_valid_api_key_id, is_valid_host_key_fingerprint, is_valid_link_id, is_valid_link_port,
    is_valid_listener_port, is_valid_ssh_alias,
};

pub const JOIN_CONFIRM_TTL_MS: i64 = 5 * 60_000;
/// Exact TS port range (`src/client/link-join.ts`) avoiding OS ephemeral port overlap.
pub const JOIN_TUNNEL_PORT_MIN: u16 = 20_000;
pub const JOIN_TUNNEL_PORT_MAX: u16 = 29_999;
pub const JOIN_TUNNEL_READY_TIMEOUT_MS: i64 = 15_000;
const REMOTE_COMMAND_NOT_FOUND: i32 = 127;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinConfirmedHost {
    pub alias: String,
    pub fingerprint: String,
    pub probed_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinFailureCode {
    HostNotConfirmed,
    HostConfirmationExpired,
    JoinPortFailed,
    JoinIssueFailed,
    RemoteOcxMissing,
    JoinTunnelFailed,
    AdmissionFailed,
    JoinConnectFailed,
    JoinRollbackFailed,
    JoinRestartFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinError {
    pub code: JoinFailureCode,
    pub link_id: Option<String>,
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.link_id {
            Some(id) => write!(f, "{:?}: {id}", self.code),
            None => write!(f, "{:?}", self.code),
        }
    }
}

impl std::error::Error for JoinError {}

#[derive(Clone, PartialEq, Eq)]
pub struct IssuedLinkPayload {
    pub link_id: String,
    pub api_key_id: String,
    pub key: String,
    pub listener_port: u16,
}

impl fmt::Debug for IssuedLinkPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedLinkPayload")
            .field("link_id", &self.link_id)
            .field("api_key_id", &self.api_key_id)
            .field("key", &"<redacted>")
            .field("listener_port", &self.listener_port)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientLinkState {
    pub link_id: String,
    pub alias: String,
    pub hub_host_key_fingerprint: String,
    pub peer_listener_port: u16,
    pub tunnel_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenPidOwnership {
    pub ok: bool,
    pub pids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinSuccess {
    pub link_id: String,
    pub api_key_id: String,
}

fn is_valid_data_key(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("ocx_data_") else {
        return false;
    };
    hex.len() == 40
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Strictly parses `ocx link issue --json` stdout (exact 4 keys, strict formats).
pub fn parse_issued_link(stdout: &str) -> Option<IssuedLinkPayload> {
    let Value::Object(map) = serde_json::from_str::<Value>(stdout.trim()).ok()? else {
        return None;
    };
    if map.len() != 4 {
        return None;
    }
    let link_id = map.get("linkId")?.as_str()?;
    let api_key_id = map.get("apiKeyId")?.as_str()?;
    let key = map.get("key")?.as_str()?;
    let listener_port = u16::try_from(map.get("listenerPort")?.as_u64()?).ok()?;

    if !is_valid_link_id(link_id)
        || !is_valid_api_key_id(api_key_id)
        || !is_valid_data_key(key)
        || !is_valid_listener_port(listener_port)
    {
        return None;
    }
    Some(IssuedLinkPayload {
        link_id: link_id.to_owned(),
        api_key_id: api_key_id.to_owned(),
        key: key.to_owned(),
        listener_port,
    })
}

pub trait JoinPort {
    fn now_ms(&self) -> i64;
    fn read_sidecar(&self) -> Option<ClientLinkState>;
    fn connected_link_id(&self) -> Option<String>;
    fn choose_tunnel_port(&mut self) -> Result<u16, String>;
    fn run_remote_issue(
        &mut self,
        alias: &str,
        local_alias: &str,
        tunnel_port: u16,
        selected_clients: Option<&[String]>,
    ) -> Result<SshOutput, String>;
    fn run_remote_revoke(&mut self, alias: &str, link_id: &str) -> bool;
    fn write_sidecar(&mut self, state: &ClientLinkState) -> Result<(), String>;
    fn clear_sidecar(&mut self, link_id: &str) -> Result<(), String>;
    /// Spawns bootstrap tunnel and returns its PID.
    fn spawn_tunnel(&mut self, state: &ClientLinkState) -> Result<u32, String>;
    fn tunnel_alive(&self, pid: u32) -> bool;
    fn stop_tunnel(&mut self, pid: u32);
    /// Returns LISTEN PIDs bound to `127.0.0.1:<port>` so port squatters cannot collect keys.
    fn scan_listen_pids(&self, port: u16) -> ListenPidOwnership;
    /// Unauthenticated `GET /readyz` (expect 401 challenge before sending key).
    fn probe_readyz_unauth(&mut self, port: u16) -> Result<u16, String>;
    /// Authenticated `GET /readyz` carrying `x-opencodex-api-key`.
    fn probe_readyz_auth(&mut self, port: u16, key: &str) -> Result<u16, String>;
    /// Advances one readiness poll step (returns `false` to abort polling early).
    fn poll_wait_step(&mut self) -> bool {
        false
    }
    fn enroll_client(
        &mut self,
        tunnel_port: u16,
        issued: &IssuedLinkPayload,
        selected_clients: &[String],
    ) -> Result<(), String>;
    fn schedule_restart(&mut self) -> Result<(), String>;
}

/// Child-initiated join enforcing confirmed host TTL, stale-sidecar compensation, double
/// PID-ownership verification inside the readiness deadline loop before sending the issued key,
/// rollback on failure, and bootstrap tunnel cleanup before restart handoff.
pub fn join_home<P: JoinPort>(
    alias: &str,
    local_alias: &str,
    confirmed_host: Option<&JoinConfirmedHost>,
    selected_clients: Option<&[String]>,
    port: &mut P,
) -> Result<JoinSuccess, JoinError> {
    if !is_valid_ssh_alias(alias) || !is_valid_ssh_alias(local_alias) {
        return Err(JoinError {
            code: JoinFailureCode::HostNotConfirmed,
            link_id: None,
        });
    }
    let confirmed = require_confirmed_host(alias, confirmed_host, port.now_ms())?;
    compensate_stale_sidecar(port)?;

    let tunnel_port = port.choose_tunnel_port().map_err(|_| JoinError {
        code: JoinFailureCode::JoinPortFailed,
        link_id: None,
    })?;
    if !is_valid_link_port(tunnel_port)
        || !(JOIN_TUNNEL_PORT_MIN..=JOIN_TUNNEL_PORT_MAX).contains(&tunnel_port)
    {
        return Err(JoinError {
            code: JoinFailureCode::JoinPortFailed,
            link_id: None,
        });
    }

    let mut issue_out = port
        .run_remote_issue(alias, local_alias, tunnel_port, selected_clients)
        .map_err(|_| JoinError {
            code: JoinFailureCode::JoinIssueFailed,
            link_id: None,
        })?;
    if selected_clients.is_some()
        && issue_out.code == 2
        && issue_out.stdout.trim().is_empty()
        && issue_out
            .stderr
            .lines()
            .any(|line| line.trim().starts_with("Unexpected argument(s): --clients"))
    {
        issue_out = port
            .run_remote_issue(alias, local_alias, tunnel_port, None)
            .map_err(|_| JoinError {
                code: JoinFailureCode::JoinIssueFailed,
                link_id: None,
            })?;
    }
    if issue_out.code == REMOTE_COMMAND_NOT_FOUND {
        return Err(JoinError {
            code: JoinFailureCode::RemoteOcxMissing,
            link_id: None,
        });
    }
    let issued = if issue_out.code == 0 {
        parse_issued_link(&issue_out.stdout)
    } else {
        None
    }
    .ok_or(JoinError {
        code: JoinFailureCode::JoinIssueFailed,
        link_id: None,
    })?;

    let sidecar = ClientLinkState {
        link_id: issued.link_id.clone(),
        alias: alias.to_owned(),
        hub_host_key_fingerprint: confirmed.fingerprint.clone(),
        peer_listener_port: issued.listener_port,
        tunnel_port,
    };

    if port.write_sidecar(&sidecar).is_err() {
        rollback_join(port, alias, &issued.link_id, None)?;
        return Err(JoinError {
            code: JoinFailureCode::JoinTunnelFailed,
            link_id: None,
        });
    }

    let tunnel_pid = match port.spawn_tunnel(&sidecar) {
        Ok(pid) => pid,
        Err(_) => {
            rollback_join(port, alias, &issued.link_id, None)?;
            return Err(JoinError {
                code: JoinFailureCode::JoinTunnelFailed,
                link_id: None,
            });
        }
    };

    if let Err(code) =
        verify_tunnel_ready_double_checked(port, tunnel_pid, tunnel_port, &issued.key)
    {
        rollback_join(port, alias, &issued.link_id, Some(tunnel_pid))?;
        return Err(JoinError {
            code,
            link_id: None,
        });
    }

    if !port.tunnel_alive(tunnel_pid) {
        rollback_join(port, alias, &issued.link_id, Some(tunnel_pid))?;
        return Err(JoinError {
            code: JoinFailureCode::JoinTunnelFailed,
            link_id: None,
        });
    }

    let clients: Vec<String> = selected_clients
        .map(<[String]>::to_vec)
        .unwrap_or_else(|| vec!["codex".to_owned(), "claude".to_owned()]);
    if port.enroll_client(tunnel_port, &issued, &clients).is_err() {
        let code = if !port.tunnel_alive(tunnel_pid) {
            JoinFailureCode::JoinTunnelFailed
        } else {
            JoinFailureCode::JoinConnectFailed
        };
        rollback_join(port, alias, &issued.link_id, Some(tunnel_pid))?;
        return Err(JoinError {
            code,
            link_id: None,
        });
    }

    port.stop_tunnel(tunnel_pid);
    if port.schedule_restart().is_err() {
        return Err(JoinError {
            code: JoinFailureCode::JoinRestartFailed,
            link_id: Some(issued.link_id),
        });
    }
    Ok(JoinSuccess {
        link_id: issued.link_id,
        api_key_id: issued.api_key_id,
    })
}

fn require_confirmed_host<'a>(
    alias: &str,
    confirmed: Option<&'a JoinConfirmedHost>,
    now_ms: i64,
) -> Result<&'a JoinConfirmedHost, JoinError> {
    let Some(host) = confirmed else {
        return Err(JoinError {
            code: JoinFailureCode::HostNotConfirmed,
            link_id: None,
        });
    };
    if host.alias != alias || !is_valid_host_key_fingerprint(&host.fingerprint) {
        return Err(JoinError {
            code: JoinFailureCode::HostNotConfirmed,
            link_id: None,
        });
    }
    if now_ms.saturating_sub(host.probed_at_ms) > JOIN_CONFIRM_TTL_MS {
        return Err(JoinError {
            code: JoinFailureCode::HostConfirmationExpired,
            link_id: None,
        });
    }
    Ok(host)
}

fn compensate_stale_sidecar<P: JoinPort>(port: &mut P) -> Result<(), JoinError> {
    let Some(sidecar) = port.read_sidecar() else {
        return Ok(());
    };
    if port.connected_link_id().as_deref() == Some(sidecar.link_id.as_str()) {
        return Ok(());
    }
    if !port.run_remote_revoke(&sidecar.alias, &sidecar.link_id)
        || port.clear_sidecar(&sidecar.link_id).is_err()
    {
        return Err(JoinError {
            code: JoinFailureCode::JoinRollbackFailed,
            link_id: Some(sidecar.link_id),
        });
    }
    Ok(())
}

/// Polls until `JOIN_TUNNEL_READY_TIMEOUT_MS`, verifying tunnel ownership twice on each ready
/// probe (before unauth 401 AND before sending the keyed request) so a port squatter can never
/// intercept the issued link key.
fn verify_tunnel_ready_double_checked<P: JoinPort>(
    port: &mut P,
    tunnel_pid: u32,
    tunnel_port: u16,
    key: &str,
) -> Result<(), JoinFailureCode> {
    let deadline = port.now_ms().saturating_add(JOIN_TUNNEL_READY_TIMEOUT_MS);
    loop {
        if !port.tunnel_alive(tunnel_pid) {
            return Err(JoinFailureCode::JoinTunnelFailed);
        }
        let first_owner = port.scan_listen_pids(tunnel_port);
        if first_owner.ok && first_owner.pids.as_slice() == [tunnel_pid] {
            if let Ok(401) = port.probe_readyz_unauth(tunnel_port) {
                if !port.tunnel_alive(tunnel_pid) {
                    return Err(JoinFailureCode::JoinTunnelFailed);
                }
                let second_owner = port.scan_listen_pids(tunnel_port);
                if second_owner.ok && second_owner.pids.as_slice() == [tunnel_pid] {
                    match port.probe_readyz_auth(tunnel_port, key) {
                        Ok(200) => return Ok(()),
                        Ok(401) => return Err(JoinFailureCode::AdmissionFailed),
                        _ => {}
                    }
                } else {
                    return Err(JoinFailureCode::JoinTunnelFailed);
                }
            }
        } else if first_owner.ok && !first_owner.pids.is_empty() {
            // Another PID is squatting on our port — fail immediately without polling!
            return Err(JoinFailureCode::JoinTunnelFailed);
        }
        if port.now_ms() >= deadline || !port.poll_wait_step() || port.now_ms() > deadline {
            return Err(JoinFailureCode::JoinTunnelFailed);
        }
    }
}

fn rollback_join<P: JoinPort>(
    port: &mut P,
    alias: &str,
    link_id: &str,
    tunnel_pid: Option<u32>,
) -> Result<(), JoinError> {
    if let Some(pid) = tunnel_pid {
        port.stop_tunnel(pid);
    }
    if !port.run_remote_revoke(alias, link_id) {
        return Err(JoinError {
            code: JoinFailureCode::JoinRollbackFailed,
            link_id: Some(link_id.to_owned()),
        });
    }
    let _ = port.clear_sidecar(link_id);
    Ok(())
}
