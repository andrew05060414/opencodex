use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::clock::LinkClock;
use super::super::crypto_codec::{base64url_encode_no_pad, hex_decode_lower, hmac_sha256_hex};
use super::super::fs_io::{PrivateFsError, sha256_bytes, write_private_file_atomic};
use super::teardown::{DisconnectPhase, read_disconnect_receipt};

pub const HUB_SESSION_FILE_NAME: &str = "hub-management-session.json";
pub const MAX_HUB_SESSION_BYTES: u64 = 4096;
pub const HUB_RELAY_TOKEN_PREFIX: &str = "ocx_hub_relay_";
/// Passive refresh interval (60s), well inside the 5-minute Hub relay idle TTL.
pub const DEFAULT_RENEWAL_INTERVAL_MS: u64 = 60_000;
pub const HUB_RELAY_READ_PREFIX: &str = "/api/hub-relay/read";
pub const HUB_RELAY_REFRESH_METHOD: &str = "HEAD";
pub const HUB_RELAY_REFRESH_TARGET: &str = "/api/codex-auth/active";

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const O_NOFOLLOW: i32 = 0x0100;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const O_NONBLOCK: i32 = 0x0004;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    )
))]
const O_NOFOLLOW: i32 = 0x8000;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    ))
))]
const O_NOFOLLOW: i32 = 0x2_0000;

#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NONBLOCK: i32 = 0x0800;

#[cfg(any(target_os = "solaris", target_os = "illumos"))]
const O_NOFOLLOW: i32 = 0x2_0000;
#[cfg(any(target_os = "solaris", target_os = "illumos"))]
const O_NONBLOCK: i32 = 0x0080;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HubRelayCredential {
    pub kind: String,
    pub token: String,
}

impl HubRelayCredential {
    pub fn new(token: impl Into<String>) -> Option<Self> {
        let token = token.into();
        if !is_valid_hub_relay_token(&token) {
            return None;
        }
        Some(Self {
            kind: "relay".to_owned(),
            token,
        })
    }
}

impl fmt::Debug for HubRelayCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubRelayCredential")
            .field("kind", &self.kind)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubCredentialOwner {
    pub management_url: String,
    pub api_key_id: String,
    pub connected_at: String,
    pub token_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubCredentialState {
    Absent,
    Unsafe,
    Present(HubRelayCredential),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubRelayOperation {
    Issue,
    Read,
    Revoke,
}

impl HubRelayOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Read => "read",
            Self::Revoke => "revoke",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HubRelayAdmission {
    pub token: String,
    pub key_id: String,
    pub proof: String,
    pub at: String,
}

impl fmt::Debug for HubRelayAdmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubRelayAdmission")
            .field("token", &"<redacted>")
            .field("key_id", &self.key_id)
            .field("proof", &"<redacted>")
            .field("at", &self.at)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HubAdmissionFences {
    pub pending_operation: bool,
    pub is_link_connection: bool,
}

pub fn hub_session_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(HUB_SESSION_FILE_NAME)
}

/// Validates exact TS token format: `^ocx_hub_relay_[A-Za-z0-9_-]{43}$`.
pub fn is_valid_hub_relay_token(token: &str) -> bool {
    let Some(rest) = token.strip_prefix(HUB_RELAY_TOKEN_PREFIX) else {
        return false;
    };
    rest.len() == 43
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Exact TS `hubRelayReadAllowed`: strict method, path, and query allowlist.
pub fn hub_relay_read_allowed(method: &str, target: &str) -> bool {
    if (method != "GET" && method != "HEAD")
        || target
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'\\' || b == b'#')
    {
        return false;
    }
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let allowed_keys: &[&str] = match path {
        "/api/codex-auth/accounts"
        | "/api/codex-auth/active"
        | "/api/oauth/providers"
        | "/api/provider-quotas" => &[],
        "/api/oauth/accounts" => &["provider"],
        "/api/providers/keys" => &["name"],
        "/api/quota-pool" => &["refresh"],
        "/api/usage" => &["range", "surface", "provider", "model", "since", "until"],
        _ => return false,
    };
    let mut seen: HashSet<&str> = HashSet::new();
    let mut required_value: Option<&str> = None;
    if let Some(q) = raw_query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if !allowed_keys.contains(&k) || !seen.insert(k) {
                return false;
            }
            if (path == "/api/oauth/accounts" && k == "provider")
                || (path == "/api/providers/keys" && k == "name")
            {
                required_value = Some(v);
            }
        }
    }
    if path == "/api/oauth/accounts" || path == "/api/providers/keys" {
        return required_value
            .and_then(percent_decode_query_value)
            .is_some_and(|v| !v.trim().is_empty());
    }
    true
}

fn percent_decode_query_value(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Exact TS `hubRelayDigest`: unpadded base64url SHA-256 of the secret.
pub fn hub_relay_digest(secret: &str) -> String {
    base64url_encode_no_pad(&sha256_bytes(secret.as_bytes()))
}

/// Exact TS owner fingerprint: `base64url(SHA256(JSON.stringify([managementUrl, apiKeyId, connectedAt, tokenFingerprint])))`.
pub fn owner_fingerprint(owner: &HubCredentialOwner) -> String {
    let canonical = json!([
        owner.management_url,
        owner.api_key_id,
        owner.connected_at,
        owner.token_fingerprint,
    ])
    .to_string();
    base64url_encode_no_pad(&sha256_bytes(canonical.as_bytes()))
}

/// Exact TS `hubRelayEnrollmentProof`: places `credential` verbatim into the compact JSON tuple
/// `["ocx-hub-relay/1", keyId, op, credential, at, method, target]` (absent read fields serialize as `null`).
pub fn hub_relay_enrollment_proof(
    raw_data_key: &str,
    key_id: &str,
    operation: HubRelayOperation,
    credential: &str,
    read_ctx: Option<(&str, &str, &str)>,
) -> String {
    let (at, method, target) = match read_ctx {
        Some((at, method, target)) => (
            Value::String(at.to_owned()),
            Value::String(method.to_owned()),
            Value::String(target.to_owned()),
        ),
        None => (Value::Null, Value::Null, Value::Null),
    };
    let payload = json!([
        "ocx-hub-relay/1",
        key_id,
        operation.as_str(),
        credential,
        at,
        method,
        target,
    ])
    .to_string();
    let hex_mac = hmac_sha256_hex(raw_data_key.as_bytes(), &[payload.as_bytes()]);
    let raw_mac = hex_decode_lower(&hex_mac).unwrap_or_default();
    base64url_encode_no_pad(&raw_mac)
}

/// Convenience helper for clients holding a raw relay token that need the `revoke` proof
/// (pre-digests the token once before calling `hub_relay_enrollment_proof`).
pub fn hub_relay_revoke_proof_for_token(
    raw_data_key: &str,
    key_id: &str,
    raw_relay_token: &str,
) -> String {
    let digest = hub_relay_digest(raw_relay_token);
    hub_relay_enrollment_proof(
        raw_data_key,
        key_id,
        HubRelayOperation::Revoke,
        &digest,
        None,
    )
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    ctime_ns: i128,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
    }
}

#[cfg(target_os = "linux")]
fn current_uid(_probe_dir: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_uid(probe_dir: &Path) -> Option<u32> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).ok()?;
    let probe_path = probe_dir.join(format!(
        ".ocx-uid-probe-{}-{}",
        std::process::id(),
        u64::from_le_bytes(rnd)
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe_path)
        .ok()?;
    let uid = file.metadata().ok().map(|m| m.uid());
    drop(file);
    let _ = fs::remove_file(&probe_path);
    uid
}

#[cfg(unix)]
fn read_hardened_session_bytes(config_dir: &Path, path: &Path) -> Result<Option<Vec<u8>>, ()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let initial = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if !initial.file_type().is_file()
        || initial.file_type().is_symlink()
        || initial.len() > MAX_HUB_SESSION_BYTES
        || (initial.permissions().mode() & 0o777) != 0o600
    {
        return Err(());
    }
    let uid = current_uid(config_dir).ok_or(())?;
    if initial.uid() != uid {
        return Err(());
    }
    let init_id = file_identity(&initial);

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|_| ())?;
    let fd_meta = file.metadata().map_err(|_| ())?;
    if !fd_meta.file_type().is_file()
        || fd_meta.len() > MAX_HUB_SESSION_BYTES
        || (fd_meta.permissions().mode() & 0o777) != 0o600
        || fd_meta.uid() != uid
        || file_identity(&fd_meta) != init_id
    {
        return Err(());
    }

    let mut bytes = Vec::with_capacity(fd_meta.len().min(MAX_HUB_SESSION_BYTES) as usize);
    file.take(MAX_HUB_SESSION_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > MAX_HUB_SESSION_BYTES {
        return Err(());
    }

    let after = fs::symlink_metadata(path).map_err(|_| ())?;
    if file_identity(&after) != init_id {
        return Err(());
    }
    Ok(Some(bytes))
}

/// On non-Unix platforms (Windows), fail closed unless a dedicated OS ACL verifier is supplied.
#[cfg(not(unix))]
fn read_hardened_session_bytes(_config_dir: &Path, path: &Path) -> Result<Option<Vec<u8>>, ()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// Hardened read verifying regular non-symlink file <= 4 KiB, `O_NOFOLLOW | O_NONBLOCK`,
/// 0600 mode, process UID (fail-closed), pre/fd/post `(dev, ino, ctime_ns)` TOCTOU stability,
/// exact JSON keys, and matching owner fingerprint.
pub fn read_hub_credential(config_dir: &Path, owner: &HubCredentialOwner) -> HubCredentialState {
    let path = hub_session_file_path(config_dir);
    let bytes = match read_hardened_session_bytes(config_dir, &path) {
        Ok(Some(b)) => b,
        Ok(None) => return HubCredentialState::Absent,
        Err(()) => return HubCredentialState::Unsafe,
    };
    parse_hub_credential_bytes(&bytes, owner)
}

pub fn parse_hub_credential_bytes(bytes: &[u8], owner: &HubCredentialOwner) -> HubCredentialState {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return HubCredentialState::Unsafe;
    };
    if root.len() != 2 || !root.contains_key("owner") || !root.contains_key("credential") {
        return HubCredentialState::Unsafe;
    }
    if root.get("owner").and_then(Value::as_str) != Some(owner_fingerprint(owner).as_str()) {
        return HubCredentialState::Unsafe;
    }
    let Some(Value::Object(cred_map)) = root.get("credential") else {
        return HubCredentialState::Unsafe;
    };
    if cred_map.len() != 2 || cred_map.get("kind").and_then(Value::as_str) != Some("relay") {
        return HubCredentialState::Unsafe;
    }
    let Some(token) = cred_map.get("token").and_then(Value::as_str) else {
        return HubCredentialState::Unsafe;
    };
    match HubRelayCredential::new(token) {
        Some(cred) => HubCredentialState::Present(cred),
        None => HubCredentialState::Unsafe,
    }
}

pub fn write_hub_credential(
    config_dir: &Path,
    credential: &HubRelayCredential,
    owner: &HubCredentialOwner,
) -> Result<(), PrivateFsError> {
    if credential.kind != "relay" || !is_valid_hub_relay_token(&credential.token) {
        return Err(PrivateFsError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to persist invalid hub relay credential",
        )));
    }
    let mut payload = json!({
        "owner": owner_fingerprint(owner),
        "credential": {
            "kind": "relay",
            "token": credential.token,
        },
    })
    .to_string();
    payload.push('\n');
    write_private_file_atomic(&hub_session_file_path(config_dir), payload.as_bytes())?;
    Ok(())
}

pub fn remove_hub_credential(config_dir: &Path) -> Result<(), PrivateFsError> {
    let path = hub_session_file_path(config_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(PrivateFsError::Io(err)),
    }
}

/// Builds a signed read admission header set, refusing if disconnect/pending/link fences block,
/// read target is outside the allowlist, or token fingerprint mismatches owner.
pub fn build_hub_relay_admission(
    config_dir: &Path,
    owner: &HubCredentialOwner,
    service_token: &str,
    method: &str,
    target: &str,
    now_ms: i64,
    fences: HubAdmissionFences,
) -> Option<HubRelayAdmission> {
    if fences.pending_operation || fences.is_link_connection {
        return None;
    }
    if !hub_relay_read_allowed(method, target) {
        return None;
    }
    match read_disconnect_receipt(config_dir) {
        Ok(Some(r)) if r.phase != DisconnectPhase::Complete => return None,
        Err(_) => return None,
        Ok(_) => {}
    }
    let HubCredentialState::Present(cred) = read_hub_credential(config_dir, owner) else {
        return None;
    };
    if super::token_sha256_hex(service_token) != owner.token_fingerprint {
        return None;
    }
    let at = now_ms.to_string();
    let proof = hub_relay_enrollment_proof(
        service_token,
        &owner.api_key_id,
        HubRelayOperation::Read,
        &cred.token,
        Some((&at, method, target)),
    );
    Some(HubRelayAdmission {
        token: cred.token,
        key_id: owner.api_key_id.clone(),
        proof,
        at,
    })
}

/// Tracks passive Hub relay keepalive/refresh schedule on an injectable monotonic clock (60s).
pub struct HubSessionRenewer {
    clock: Arc<dyn LinkClock>,
    renewal_interval_ms: u64,
    last_owner_fp: Option<String>,
    last_refreshed_mono_ms: Option<u64>,
}

impl HubSessionRenewer {
    pub fn new(clock: Arc<dyn LinkClock>) -> Self {
        Self::with_interval(clock, DEFAULT_RENEWAL_INTERVAL_MS)
    }

    pub fn with_interval(clock: Arc<dyn LinkClock>, renewal_interval_ms: u64) -> Self {
        Self {
            clock,
            renewal_interval_ms: renewal_interval_ms.max(1_000),
            last_owner_fp: None,
            last_refreshed_mono_ms: None,
        }
    }

    pub fn interval_ms(&self) -> u64 {
        self.renewal_interval_ms
    }

    pub fn record_issued(&mut self, owner: &HubCredentialOwner) {
        self.last_owner_fp = Some(owner_fingerprint(owner));
        self.last_refreshed_mono_ms = Some(self.clock.monotonic_ms());
    }

    pub fn record_refreshed(&mut self, owner: &HubCredentialOwner) {
        self.record_issued(owner);
    }

    pub fn needs_renewal(&self, owner: &HubCredentialOwner) -> bool {
        let fp = owner_fingerprint(owner);
        if self.last_owner_fp.as_deref() != Some(fp.as_str()) {
            return true;
        }
        let Some(last) = self.last_refreshed_mono_ms else {
            return true;
        };
        self.clock.monotonic_ms().saturating_sub(last) >= self.renewal_interval_ms
    }

    pub fn clear(&mut self) {
        self.last_owner_fp = None;
        self.last_refreshed_mono_ms = None;
    }
}
