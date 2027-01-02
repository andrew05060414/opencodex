use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::super::crypto_codec::hex_encode_lower;
use super::super::fs_io::sha256_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    Linux,
    Darwin,
    Win32,
    Other,
}

impl HostPlatform {
    pub fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "macos")]
        {
            Self::Darwin
        }
        #[cfg(target_os = "windows")]
        {
            Self::Win32
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Self::Other
        }
    }
}

/// Exact digest of `pid\0pid:[4026531836]` (first 32 hex chars) matching TS `INIT_PID_NAMESPACE_SCOPE`.
pub fn init_pid_namespace_scope() -> String {
    let hex = hex_encode_lower(&sha256_bytes(b"pid\0pid:[4026531836]"));
    hex[..32].to_owned()
}

/// Exact TS `RuntimeOwnerScope` from `src/config/process-state.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeOwnerScope {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_namespace: Option<String>,
}

/// Exact port of `samePidSpace` from `src/lib/process-holder.mjs`.
pub fn same_runtime_pid_space(
    recorded: Option<&RuntimeOwnerScope>,
    own: &RuntimeOwnerScope,
) -> bool {
    let Some(recorded) = recorded else {
        return false;
    };
    if recorded.host != own.host {
        return false;
    }
    if own.network.is_none() && own.container.is_none() {
        return recorded.boot.is_none()
            && recorded.network.is_none()
            && recorded.container.is_none()
            && recorded.pid_namespace.is_none();
    }
    let Some(own_pid_ns) = own.pid_namespace.as_deref() else {
        return false;
    };
    if recorded.pid_namespace.as_deref() != Some(own_pid_ns) {
        return false;
    }
    if own_pid_ns == init_pid_namespace_scope() {
        return true;
    }
    own.boot.is_some() && recorded.boot == own.boot
}

/// Exact port of `validCreationIdentity` from `src/client/stop-teardown-owner.ts`.
pub fn valid_creation_identity(platform: HostPlatform, value: &str) -> bool {
    if value.len() > 80 {
        return false;
    }
    match platform {
        HostPlatform::Linux => {
            let Some(rest) = value.strip_prefix("linux:") else {
                return false;
            };
            let Some((uuid, ticks)) = rest.split_once(':') else {
                return false;
            };
            is_lower_uuid(uuid) && is_valid_u64_decimal(ticks, true)
        }
        HostPlatform::Darwin => {
            let Some(rest) = value.strip_prefix("darwin:") else {
                return false;
            };
            let Some((sec, usec)) = rest.split_once(':') else {
                return false;
            };
            is_valid_u64_decimal(sec, false)
                && !usec.is_empty()
                && usec.len() <= 6
                && usec.bytes().all(|b| b.is_ascii_digit())
                && (usec == "0" || !usec.starts_with('0'))
        }
        HostPlatform::Win32 => {
            let Some(ticks_str) = value.strip_prefix("win32:") else {
                return false;
            };
            if ticks_str.is_empty()
                || ticks_str.len() > 19
                || ticks_str.starts_with('0')
                || !ticks_str.bytes().all(|b| b.is_ascii_digit())
            {
                return false;
            }
            ticks_str
                .parse::<u64>()
                .is_ok_and(|t| (1..=3_155_378_975_999_999_999).contains(&t))
        }
        HostPlatform::Other => false,
    }
}

fn is_lower_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !matches!(c, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

fn is_valid_u64_decimal(s: &str, allow_zero: bool) -> bool {
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if s == "0" {
        return allow_zero;
    }
    if s.starts_with('0') {
        return false;
    }
    s.parse::<u64>().is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientStopOwner {
    pub pid: u32,
    pub start_time: String,
    pub nonce: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStopOwnerStatus {
    Active,
    ConfirmedStale,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePortRecord {
    pub pid: u32,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_scope: Option<RuntimeOwnerScope>,
    #[serde(default)]
    pub client_stopping: bool,
    #[serde(default)]
    pub client_stop_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_stop_owner: Option<ClientStopOwner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleStoppingVerdict {
    Stale,
    Preserve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientSyncRuntimeError {
    ClientRuntimeStopping,
    ClientRuntimeChanged,
}

/// Probe interface used to prove a stopping runtime record is stale without raw OS side effects.
pub trait StaleRuntimeProbe {
    fn platform(&self) -> HostPlatform {
        HostPlatform::current()
    }
    fn own_scope(&self) -> RuntimeOwnerScope;
    /// `None` means process liveness could not be determined (fail closed as preserve).
    fn process_alive(&self, pid: u32) -> Option<bool>;
    fn read_process_start_time(&self, pid: u32) -> Option<String>;
    fn observe_stop_owner(&self, owner: &ClientStopOwner) -> ClientStopOwnerStatus;
    /// `None` means teardown evidence could not be scanned (fail closed as preserve).
    fn has_teardown_evidence(&self) -> Option<bool>;
    fn read_runtime(&self) -> Option<RuntimePortRecord>;
}

/// Only positive same-PID-space proof can treat a stopping runtime record as stale.
pub fn stale_stopping_runtime_verdict<P: StaleRuntimeProbe>(
    record: &RuntimePortRecord,
    probe: &P,
) -> StaleStoppingVerdict {
    let own = probe.own_scope();
    if !record.client_stopping || !same_runtime_pid_space(record.owner_scope.as_ref(), &own) {
        return StaleStoppingVerdict::Preserve;
    }
    let platform = probe.platform();
    let gone = match probe.process_alive(record.pid) {
        Some(false) => true,
        Some(true) => matches!(
            (&record.start_time, probe.read_process_start_time(record.pid)),
            (Some(recorded), Some(current))
                if valid_creation_identity(platform, recorded)
                    && valid_creation_identity(platform, &current)
                    && recorded != &current
        ),
        None => false,
    };
    if !gone {
        return StaleStoppingVerdict::Preserve;
    }
    if let Some(stop_owner) = &record.client_stop_owner {
        let can_verify_owner = match platform {
            HostPlatform::Darwin | HostPlatform::Win32 => true,
            HostPlatform::Linux => {
                own.pid_namespace.as_deref() == Some(init_pid_namespace_scope().as_str())
            }
            HostPlatform::Other => false,
        };
        if !can_verify_owner {
            return StaleStoppingVerdict::Preserve;
        }
        if probe.observe_stop_owner(stop_owner) != ClientStopOwnerStatus::ConfirmedStale {
            return StaleStoppingVerdict::Preserve;
        }
    }
    match probe.has_teardown_evidence() {
        Some(false) => StaleStoppingVerdict::Stale,
        Some(true) | None => StaleStoppingVerdict::Preserve,
    }
}

pub fn assert_route_intent_port<P: StaleRuntimeProbe>(
    port: u16,
    probe: &P,
) -> Result<(), ClientSyncRuntimeError> {
    let Some(runtime) = probe.read_runtime() else {
        return Ok(());
    };
    if runtime.client_stopping {
        if stale_stopping_runtime_verdict(&runtime, probe) == StaleStoppingVerdict::Stale {
            return Ok(());
        }
        return Err(ClientSyncRuntimeError::ClientRuntimeStopping);
    }
    if runtime.port != port {
        return Err(ClientSyncRuntimeError::ClientRuntimeChanged);
    }
    Ok(())
}

/// Captures runtime snapshot before sync and verifies it did not transition to stopping or change.
pub fn client_sync_runtime_guard<P: StaleRuntimeProbe>(
    probe: &P,
) -> Result<impl FnOnce(&P) -> Result<(), ClientSyncRuntimeError>, ClientSyncRuntimeError> {
    let expected = probe.read_runtime();
    let was_stale = expected.as_ref().is_some_and(|r| {
        r.client_stopping && stale_stopping_runtime_verdict(r, probe) == StaleStoppingVerdict::Stale
    });
    if expected.as_ref().is_some_and(|r| r.client_stopping) && !was_stale {
        return Err(ClientSyncRuntimeError::ClientRuntimeStopping);
    }
    Ok(move |after: &P| {
        let current = after.read_runtime();
        if was_stale {
            if current != expected {
                return Err(ClientSyncRuntimeError::ClientRuntimeChanged);
            }
            if !current.as_ref().is_some_and(|r| {
                stale_stopping_runtime_verdict(r, after) == StaleStoppingVerdict::Stale
            }) {
                return Err(ClientSyncRuntimeError::ClientRuntimeStopping);
            }
            return Ok(());
        }
        if current.as_ref().is_some_and(|r| r.client_stopping) {
            return Err(ClientSyncRuntimeError::ClientRuntimeStopping);
        }
        if current != expected {
            return Err(ClientSyncRuntimeError::ClientRuntimeChanged);
        }
        Ok(())
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingTeardownEndpoint {
    pub hostname: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointSource {
    Exact,
    Guessed,
}

/// Exact TS `PendingTeardownReceipt` schema from `src/config/pending-teardown.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingTeardownReceipt {
    pub owner_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_teardown_digest: Option<String>,
    pub nonce: String,
    pub created_at: String,
    pub endpoint: PendingTeardownEndpoint,
    pub endpoint_source: EndpointSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingTeardownEvidence {
    Valid {
        path: String,
        bytes: Vec<u8>,
        receipt: PendingTeardownReceipt,
    },
    Invalid,
    Quarantined,
    Unscannable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeTeardownDecision {
    Restore,
    Defer,
    Refuse,
}

pub fn inherited_teardown_digest(snapshots: &[Vec<u8>]) -> Option<String> {
    if snapshots.is_empty() {
        return None;
    }
    let mut sorted: Vec<&[u8]> = snapshots.iter().map(Vec::as_slice).collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    for bytes in sorted {
        hasher.update(bytes);
        hasher.update(b"\0");
    }
    Some(hex_encode_lower(&hasher.finalize()))
}

fn normalize_host(value: &str) -> String {
    let t = value.trim().to_ascii_lowercase();
    t.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&t)
        .to_owned()
}

/// Verification callbacks used to re-read claim bytes & `runtime-port.json` immediately before `Defer`.
pub trait NativeTeardownVerifier {
    fn current_pid(&self) -> u32 {
        std::process::id()
    }
    fn observe_owner(&self, owner: &ClientStopOwner) -> ClientStopOwnerStatus;
    fn reread_claim_bytes(&self, path: &str) -> Option<Vec<u8>>;
    fn reread_runtime(&self) -> Option<RuntimePortRecord>;
}

/// Exact port of `linkNativeTeardownDecision`: determines whether a stopping Link client
/// restores native routing, defers to an active parent stop owner (with post-check TOCTOU re-reads),
/// or refuses fail-closed.
pub fn link_native_teardown_decision<V: NativeTeardownVerifier>(
    expected_pid: u32,
    expected_port: u16,
    expected_attestation_secret: &str,
    runtime: Option<&RuntimePortRecord>,
    evidence: &[PendingTeardownEvidence],
    verifier: &V,
) -> NativeTeardownDecision {
    if evidence.is_empty() {
        return NativeTeardownDecision::Restore;
    }
    let Some(rt) = runtime else {
        return NativeTeardownDecision::Refuse;
    };
    let host_norm = normalize_host(rt.hostname.as_deref().unwrap_or("127.0.0.1"));
    if expected_pid != verifier.current_pid()
        || rt.pid != expected_pid
        || rt.port != expected_port
        || rt.attestation_secret.as_deref() != Some(expected_attestation_secret)
        || host_norm != "127.0.0.1"
        || !rt.client_stopping
        || !rt.client_stop_requested
    {
        return NativeTeardownDecision::Refuse;
    }
    if evidence.iter().any(|ev| match ev {
        PendingTeardownEvidence::Invalid | PendingTeardownEvidence::Unscannable => true,
        PendingTeardownEvidence::Valid { receipt, .. } => {
            receipt.endpoint_source != EndpointSource::Exact
        }
        PendingTeardownEvidence::Quarantined => false,
    }) {
        return NativeTeardownDecision::Refuse;
    }
    let Some(owner) = rt.client_stop_owner.as_ref() else {
        return NativeTeardownDecision::Refuse;
    };
    if verifier.observe_owner(owner) != ClientStopOwnerStatus::Active {
        return NativeTeardownDecision::Refuse;
    }
    let same_endpoint = |r: &PendingTeardownReceipt| {
        r.endpoint.port == expected_port && normalize_host(&r.endpoint.hostname) == "127.0.0.1"
    };
    let claim = evidence.iter().find_map(|ev| match ev {
        PendingTeardownEvidence::Valid {
            path,
            bytes,
            receipt,
        } if same_endpoint(receipt)
            && receipt.nonce == owner.nonce
            && receipt.owner_pid == owner.pid
            && receipt.owner_start_time.as_deref() == Some(owner.start_time.as_str()) =>
        {
            Some((path.as_str(), bytes.as_slice(), receipt))
        }
        _ => None,
    });
    let foreign: Vec<Vec<u8>> = evidence
        .iter()
        .filter_map(|ev| match ev {
            PendingTeardownEvidence::Valid { bytes, receipt, .. } if !same_endpoint(receipt) => {
                Some(bytes.clone())
            }
            _ => None,
        })
        .collect();
    if let Some((claim_path, claim_bytes, claim_receipt)) = claim
        && inherited_teardown_digest(&foreign) == claim_receipt.inherited_teardown_digest
        && verifier.reread_claim_bytes(claim_path).as_deref() == Some(claim_bytes)
        && verifier.reread_runtime().as_ref() == Some(rt)
    {
        return NativeTeardownDecision::Defer;
    }
    NativeTeardownDecision::Refuse
}
