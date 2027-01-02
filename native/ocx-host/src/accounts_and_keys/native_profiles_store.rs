use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{
    assert_not_symlink, ensure_private_dir, parse_json_object, random_uuid_v4,
    read_file_no_symlink, safe_join_child, scrub_and_remove, sha256_hex, write_file_atomic_private,
};
use crate::management::{RespBody, json_response};

pub const NATIVE_VAULT_FILE: &str = "vault.json";
pub const NATIVE_LOCK_FILE: &str = "native-main-profiles.lock";
pub const NATIVE_JOURNAL_FILE: &str = "switch-journal.json";
pub const NATIVE_STAGE_DIR: &str = "staging";
pub const DEFAULT_STAGE_LEASE_MS: i64 = 180_000;
pub const STAGE_HEARTBEAT_INTERVAL_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeSwitchBoundary {
    JournalPrepared,
    AuthReplaced,
    VaultCommitted,
    RuntimeTransitionPublished,
    JournalDeleted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeProfileVaultRecord {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub identity_hash: String,
    pub auth_json: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NativeProfileVault {
    pub version: u32,
    pub active_profile_id: Option<String>,
    pub profiles: BTreeMap<String, NativeProfileVaultRecord>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeProfilePublic {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub identity_hash: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<&NativeProfileVaultRecord> for NativeProfilePublic {
    fn from(r: &NativeProfileVaultRecord) -> Self {
        Self {
            id: r.id.clone(),
            label: r.label.clone(),
            email: r.email.clone(),
            identity_hash: r.identity_hash.clone(),
            created_at: r.created_at_ms,
            updated_at: r.updated_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSwitchJournal {
    pub version: u32,
    pub from_profile_id: Option<String>,
    pub to_profile_id: String,
    pub previous_auth_json: Option<String>,
    pub target_auth_json: String,
    pub boundary: NativeSwitchBoundary,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeStageRecord {
    pub stage_id: String,
    pub writer_token: String,
    pub staging_codex_home: String,
    pub lease_expires_at: i64,
    pub terminal: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeLockMetadata {
    pub pid: u32,
    pub lock_id: String,
    pub acquired_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeProfileError {
    pub code: &'static str,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
    pub plaintext_may_remain: Option<bool>,
}

impl NativeProfileError {
    pub fn new(code: &'static str, message: impl Into<String>, status: u16) -> Self {
        Self {
            code,
            message: message.into(),
            status,
            retryable: false,
            plaintext_may_remain: None,
        }
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }
}

pub struct NativeLockGuard {
    file: File,
}

impl Drop for NativeLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquire an OS-backed exclusive advisory lock (`File::try_lock`) on the native-profile lock file.
/// Unlike a marker file removed only in `Drop`, the kernel automatically releases this lock on
/// SIGKILL/power loss so crash recovery (`recover`/`doctor`) is never permanently wedged.
pub fn acquire_native_profile_lock(
    state_dir: &Path,
    now_ms: i64,
) -> Result<NativeLockGuard, NativeProfileError> {
    ensure_private_dir(state_dir)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
    let lock_path = state_dir.join(NATIVE_LOCK_FILE);
    assert_not_symlink(&lock_path)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&lock_path).map_err(|err| {
        NativeProfileError::new(
            "PROFILE_STORAGE_UNSAFE",
            format!("failed to open native lock: {err}"),
            409,
        )
    })?;
    if !f
        .metadata()
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e.to_string(), 409))?
        .is_file()
    {
        return Err(NativeProfileError::new(
            "PROFILE_STORAGE_UNSAFE",
            "native lock path is not a regular file",
            409,
        ));
    }
    match f.try_lock() {
        Ok(()) => {
            let meta = NativeLockMetadata {
                pid: std::process::id(),
                lock_id: random_uuid_v4(),
                acquired_at_ms: now_ms,
            };
            let payload = serde_json::to_vec(&meta)
                .map_err(|e| NativeProfileError::new("INTERNAL_ERROR", e.to_string(), 500))?;
            let _ = f.set_len(0);
            let _ = f.seek(SeekFrom::Start(0));
            let _ = f.write_all(&payload);
            let _ = f.sync_all();
            Ok(NativeLockGuard { file: f })
        }
        Err(TryLockError::WouldBlock) => Err(NativeProfileError::new(
            "LOCK_BUSY",
            "Another process holds the native-login lock; refusing to mutate CODEX_HOME/auth.json.",
            409,
        )
        .retryable()),
        Err(TryLockError::Error(err)) => Err(NativeProfileError::new(
            "PROFILE_STORAGE_UNSAFE",
            format!("failed to lock native lock: {err}"),
            409,
        )),
    }
}

/// Read `auth.json` strictly (rejecting symlinks and non-UTF-8 bytes).
pub(crate) fn read_auth_json_utf8(path: &Path) -> Result<Option<String>, NativeProfileError> {
    match read_file_no_symlink(path)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?
    {
        None => Ok(None),
        Some(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| {
            NativeProfileError::new(
                "AUTH_INVALID",
                "CODEX_HOME/auth.json is not valid UTF-8.",
                409,
            )
        }),
    }
}

/// Verify live `CODEX_HOME/auth.json` matches the active profile's `identity_hash`.
/// Fails closed whenever a live `auth.json` exists with no matching active vault profile.
pub(crate) fn verify_live_auth_matches_active(
    vault: &NativeProfileVault,
    live_raw: Option<&str>,
) -> Result<(), NativeProfileError> {
    let Some(raw) = live_raw else {
        return Ok(());
    };
    let (live_hash, _) = validate_codex_auth_json(raw)?;
    let matches = vault
        .active_profile_id
        .as_deref()
        .and_then(|id| vault.profiles.get(id))
        .is_some_and(|rec| rec.identity_hash == live_hash);
    if !matches {
        return Err(NativeProfileError::new(
            "AUTH_IDENTITY_MISMATCH",
            "CODEX_HOME/auth.json belongs to an unregistered or different account than the active profile; register it before switching.",
            409,
        ));
    }
    Ok(())
}

/// Persist refreshed `auth.json` content back into the vault record when its identity matches.
pub(crate) fn persist_refreshed_auth_into_vault(
    vault: &mut NativeProfileVault,
    profile_id: Option<&str>,
    raw_auth: Option<&str>,
    now_ms: i64,
) {
    let (Some(id), Some(raw)) = (profile_id, raw_auth) else {
        return;
    };
    let Ok((live_hash, live_email)) = validate_codex_auth_json(raw) else {
        return;
    };
    if let Some(entry) = vault.profiles.get_mut(id)
        && entry.identity_hash == live_hash
    {
        entry.auth_json = raw.to_owned();
        if live_email.is_some() {
            entry.email = live_email;
        }
        entry.updated_at_ms = now_ms;
    }
}

pub fn validate_codex_auth_json(raw: &str) -> Result<(String, Option<String>), NativeProfileError> {
    let val: serde_json::Value = serde_json::from_str(raw).map_err(|_| {
        NativeProfileError::new(
            "AUTH_INVALID",
            "CODEX_HOME/auth.json is not valid JSON.",
            409,
        )
    })?;
    let Some(obj) = val.as_object() else {
        return Err(NativeProfileError::new(
            "AUTH_INVALID",
            "CODEX_HOME/auth.json must be a JSON object.",
            409,
        ));
    };
    let tokens = obj.get("tokens").and_then(|t| t.as_object());
    let has_token = tokens
        .and_then(|t| t.get("access_token").and_then(|v| v.as_str()))
        .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get("OPENAI_API_KEY")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
    if !has_token {
        return Err(NativeProfileError::new(
            "AUTH_INVALID",
            "CODEX_HOME/auth.json contains no recognizable credential.",
            409,
        ));
    }
    let account_id = tokens
        .and_then(|t| t.get("account_id").and_then(|v| v.as_str()))
        .unwrap_or("");
    let email = tokens
        .and_then(|t| t.get("email").and_then(|v| v.as_str()))
        .map(str::to_owned);
    let identity_seed = if !account_id.is_empty() {
        format!("acct:{account_id}")
    } else {
        format!("raw:{raw}")
    };
    Ok((sha256_hex(identity_seed.as_bytes())[..24].to_owned(), email))
}

pub fn read_vault(state_dir: &Path) -> Result<Option<NativeProfileVault>, NativeProfileError> {
    let path = state_dir.join(NATIVE_VAULT_FILE);
    let bytes = read_file_no_symlink(&path)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let vault: NativeProfileVault = serde_json::from_slice(&bytes).map_err(|_| {
        NativeProfileError::new("VAULT_INVALID", "Native profile vault is corrupt.", 409)
    })?;
    Ok(Some(vault))
}

pub fn write_vault(state_dir: &Path, vault: &NativeProfileVault) -> Result<(), NativeProfileError> {
    let bytes = serde_json::to_vec_pretty(vault)
        .map_err(|e| NativeProfileError::new("INTERNAL_ERROR", e.to_string(), 500))?;
    write_file_atomic_private(&state_dir.join(NATIVE_VAULT_FILE), &bytes)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))
}

pub fn read_switch_journal(
    state_dir: &Path,
) -> Result<Option<NativeSwitchJournal>, NativeProfileError> {
    let path = state_dir.join(NATIVE_JOURNAL_FILE);
    let bytes = read_file_no_symlink(&path)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let journal: NativeSwitchJournal = serde_json::from_slice(&bytes).map_err(|_| {
        NativeProfileError::new("RECOVERY_UNREADABLE", "Switch journal is corrupt.", 409)
    })?;
    Ok(Some(journal))
}

pub fn write_switch_journal(
    state_dir: &Path,
    journal: &NativeSwitchJournal,
) -> Result<(), NativeProfileError> {
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|e| NativeProfileError::new("INTERNAL_ERROR", e.to_string(), 500))?;
    write_file_atomic_private(&state_dir.join(NATIVE_JOURNAL_FILE), &bytes)
        .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))
}

pub fn remove_switch_journal(state_dir: &Path) -> Result<(), NativeProfileError> {
    let path = state_dir.join(NATIVE_JOURNAL_FILE);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(NativeProfileError::new(
            "PROFILE_STORAGE_UNSAFE",
            format!("failed to delete switch journal: {err}"),
            409,
        )),
    }
}

pub fn stage_dir_for(state_dir: &Path, stage_id: &str) -> Result<PathBuf, NativeProfileError> {
    let root = state_dir.join(NATIVE_STAGE_DIR);
    safe_join_child(&root, stage_id).map_err(|e| NativeProfileError::new("INVALID_REQUEST", e, 400))
}

pub fn scrub_stage_dir(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    let auth_path = dir.join("auth.json");
    scrub_and_remove(&auth_path);
    fs::remove_dir_all(dir).is_ok()
}

pub fn next_free_label(vault: &NativeProfileVault) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("account-{n}");
        if !vault
            .profiles
            .values()
            .any(|p| p.label.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        n += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeAdmissionGate {
    Ready,
    Blocked { reason: String },
}

pub(crate) fn initial_admission_gate(state_dir: &Path) -> NativeAdmissionGate {
    match read_switch_journal(state_dir) {
        Ok(Some(_)) => NativeAdmissionGate::Blocked {
            reason: "recovery-pending".to_owned(),
        },
        Ok(None) => NativeAdmissionGate::Ready,
        Err(_) => NativeAdmissionGate::Blocked {
            reason: "manual-recovery".to_owned(),
        },
    }
}

pub(crate) fn append_admission_fields(val: &mut serde_json::Value, gate: &NativeAdmissionGate) {
    match gate {
        NativeAdmissionGate::Ready => {
            val["admissionStatus"] = json!("ready");
        }
        NativeAdmissionGate::Blocked { reason } => {
            val["admissionStatus"] = json!("blocked");
            val["admissionBlockReason"] = json!(reason);
        }
    }
}

pub(crate) fn native_error_response(
    err: &NativeProfileError,
    include_admission: Option<&NativeAdmissionGate>,
) -> Response<RespBody> {
    let mut payload = json!({
        "error": err.message,
        "code": err.code,
        "retryable": err.retryable,
    });
    if let Some(pmr) = err.plaintext_may_remain {
        payload["plaintextMayRemain"] = json!(pmr);
    }
    if let Some(gate) = include_admission {
        append_admission_fields(&mut payload, gate);
    }
    json_response(
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::CONFLICT),
        &payload,
    )
}

pub(crate) fn require_stage_creds(
    body: &[u8],
) -> Result<(String, String, serde_json::Map<String, serde_json::Value>), NativeProfileError> {
    let obj = parse_json_object(body).map_err(|_| {
        NativeProfileError::new("INVALID_REQUEST", "A JSON object body is required.", 400)
    })?;
    let sid = obj.get("stageId").and_then(|v| v.as_str());
    let tok = obj.get("writerToken").and_then(|v| v.as_str());
    match (sid, tok) {
        (Some(s), Some(t)) => Ok((s.to_owned(), t.to_owned(), obj)),
        _ => Err(NativeProfileError::new(
            "INVALID_REQUEST",
            "A staging identifier and writer token are required.",
            400,
        )),
    }
}

pub fn native_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(NATIVE_LOCK_FILE)
}

pub(crate) fn build_doctor_report(
    codex_home: &Path,
    state_dir: &Path,
    active_stages: usize,
    gate: &NativeAdmissionGate,
    now_ms: i64,
) -> Result<serde_json::Value, NativeProfileError> {
    let _lock = acquire_native_profile_lock(state_dir, now_ms)?;
    let auth_status = match read_file_no_symlink(&codex_home.join("auth.json")) {
        Ok(None) => "missing",
        Ok(Some(bytes)) => match std::str::from_utf8(&bytes)
            .ok()
            .and_then(|s| validate_codex_auth_json(s).ok())
        {
            Some(_) => "ok",
            None => "invalid",
        },
        Err(_) => "unreadable",
    };
    let (vault_status, profile_count, active_id) = match read_vault(state_dir) {
        Ok(None) => ("missing", Some(0usize), None),
        Ok(Some(v)) => ("ok", Some(v.profiles.len()), v.active_profile_id),
        Err(_) => ("invalid", None, None),
    };
    let (recovery_pending, recovery_state) = match read_switch_journal(state_dir) {
        Ok(None) => (false, "none"),
        Ok(Some(_)) => (true, "journal"),
        Err(_) => (true, "unreadable"),
    };
    let mut doc = json!({
        "effectiveCodexHome": codex_home.display().to_string(),
        "credentialStoreMode": "file",
        "supported": true,
        "authStatus": auth_status,
        "keyStore": "available",
        "vaultStatus": vault_status,
        "profileCount": profile_count,
        "activeProfileId": active_id,
        "recoveryPending": recovery_pending,
        "recoveryState": recovery_state,
        "stagingSweep": "ok",
        "stagingCount": active_stages,
    });
    append_admission_fields(&mut doc, gate);
    Ok(doc)
}
