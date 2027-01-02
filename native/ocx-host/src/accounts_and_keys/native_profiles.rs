use std::collections::HashMap;
use std::path::PathBuf;

use hyper::{Method, Response, StatusCode};
use serde_json::json;

use crate::accounts_and_keys::atomic_io::{
    ensure_private_dir, parse_json_object, random_uuid_v4, read_file_no_symlink,
    write_file_atomic_private,
};
use crate::accounts_and_keys::login_flow::normalize_optional_label;
use crate::accounts_and_keys::native_profiles_store::{
    DEFAULT_STAGE_LEASE_MS, NativeProfileError, NativeProfilePublic, NativeProfileVault,
    NativeProfileVaultRecord, NativeStageRecord, NativeSwitchBoundary, NativeSwitchJournal,
    STAGE_HEARTBEAT_INTERVAL_MS, acquire_native_profile_lock, append_admission_fields,
    build_doctor_report, initial_admission_gate, native_error_response, next_free_label,
    persist_refreshed_auth_into_vault, read_auth_json_utf8, read_switch_journal, read_vault,
    remove_switch_journal, require_stage_creds, scrub_stage_dir, stage_dir_for,
    validate_codex_auth_json, verify_live_auth_matches_active, write_switch_journal, write_vault,
};
pub use crate::accounts_and_keys::native_profiles_store::{NativeAdmissionGate, native_lock_path};
use crate::management::{RespBody, json_response};
use crate::secret::constant_time_eq_bytes;

pub struct NativeProfileManager {
    pub codex_home: PathBuf,
    pub state_dir: PathBuf,
    pub admission_gate: NativeAdmissionGate,
    pub stages: HashMap<String, NativeStageRecord>,
}

impl NativeProfileManager {
    pub fn new(codex_home: PathBuf, state_dir: PathBuf) -> Self {
        let admission_gate = initial_admission_gate(&state_dir);
        Self {
            codex_home,
            state_dir,
            admission_gate,
            stages: HashMap::new(),
        }
    }

    pub fn auth_json_path(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    pub fn list_profiles(
        &self,
    ) -> Result<(Option<String>, Vec<NativeProfilePublic>), NativeProfileError> {
        let vault = read_vault(&self.state_dir)?.unwrap_or_default();
        let profiles = vault
            .profiles
            .values()
            .map(NativeProfilePublic::from)
            .collect();
        Ok((vault.active_profile_id, profiles))
    }

    pub fn doctor(&self, now_ms: i64) -> Result<serde_json::Value, NativeProfileError> {
        let active_stages = self
            .stages
            .values()
            .filter(|s| !s.terminal && s.lease_expires_at > now_ms)
            .count();
        build_doctor_report(
            &self.codex_home,
            &self.state_dir,
            active_stages,
            &self.admission_gate,
            now_ms,
        )
    }

    pub fn register_active(
        &mut self,
        raw_label: Option<&str>,
        now_ms: i64,
    ) -> Result<NativeProfilePublic, NativeProfileError> {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        let Some(bytes) = read_file_no_symlink(&self.auth_json_path())
            .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?
        else {
            return Err(NativeProfileError::new(
                "AUTH_MISSING",
                "CODEX_HOME/auth.json was not found.",
                409,
            ));
        };
        let raw_auth = String::from_utf8(bytes)
            .map_err(|_| NativeProfileError::new("AUTH_INVALID", "auth.json is not UTF-8", 409))?;
        let (identity_hash, email) = validate_codex_auth_json(&raw_auth)?;

        let mut vault = read_vault(&self.state_dir)?.unwrap_or(NativeProfileVault {
            version: 1,
            active_profile_id: None,
            profiles: Default::default(),
        });

        let parsed_label = match raw_label {
            Some(l) => normalize_optional_label(l)
                .map_err(|e| NativeProfileError::new("INVALID_REQUEST", e, 400))?,
            None => None,
        };

        let existing_id = vault
            .profiles
            .values()
            .find(|p| p.identity_hash == identity_hash)
            .map(|p| p.id.clone());

        let record = if let Some(id) = existing_id {
            let entry = vault.profiles.get_mut(&id).expect("existing profile");
            if let Some(new_label) = parsed_label {
                entry.label = new_label;
            }
            entry.email = email;
            entry.auth_json = raw_auth;
            entry.updated_at_ms = now_ms;
            entry.clone()
        } else {
            let id = random_uuid_v4();
            let label = parsed_label.unwrap_or_else(|| next_free_label(&vault));
            let rec = NativeProfileVaultRecord {
                id: id.clone(),
                label,
                email,
                identity_hash,
                auth_json: raw_auth,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            vault.profiles.insert(id, rec.clone());
            rec
        };

        vault.active_profile_id = Some(record.id.clone());
        write_vault(&self.state_dir, &vault)?;
        Ok(NativeProfilePublic::from(&record))
    }

    pub fn prepare_stage(&mut self, now_ms: i64) -> Result<NativeStageRecord, NativeProfileError> {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        let stage_id = random_uuid_v4();
        let writer_token = random_uuid_v4();
        let stage_dir = stage_dir_for(&self.state_dir, &stage_id)?;
        ensure_private_dir(&stage_dir)
            .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
        let record = NativeStageRecord {
            stage_id: stage_id.clone(),
            writer_token,
            staging_codex_home: stage_dir.display().to_string(),
            lease_expires_at: now_ms.saturating_add(DEFAULT_STAGE_LEASE_MS),
            terminal: false,
        };
        self.stages.insert(stage_id, record.clone());
        Ok(record)
    }

    pub fn heartbeat_stage(
        &mut self,
        stage_id: &str,
        writer_token: &str,
        now_ms: i64,
    ) -> Result<i64, NativeProfileError> {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        let rec = self.require_stage_mut(stage_id, writer_token, now_ms)?;
        rec.lease_expires_at = now_ms.saturating_add(DEFAULT_STAGE_LEASE_MS);
        Ok(rec.lease_expires_at)
    }

    pub fn finish_stage(
        &mut self,
        stage_id: &str,
        writer_token: &str,
        raw_label: Option<&str>,
        now_ms: i64,
    ) -> Result<(NativeProfilePublic, bool), NativeProfileError> {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        let staging_home = {
            let rec = self.require_stage_mut(stage_id, writer_token, now_ms)?;
            PathBuf::from(&rec.staging_codex_home)
        };
        let staged_auth_path = staging_home.join("auth.json");
        let Some(bytes) = read_file_no_symlink(&staged_auth_path)
            .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?
        else {
            return Err(NativeProfileError::new(
                "STAGING_AUTH_MISSING",
                "Staged CODEX_HOME/auth.json was not written.",
                409,
            ));
        };
        let raw_auth = String::from_utf8(bytes).map_err(|_| {
            NativeProfileError::new("AUTH_INVALID", "Staged auth.json is not UTF-8", 409)
        })?;
        let (identity_hash, email) = validate_codex_auth_json(&raw_auth)?;

        let mut vault = read_vault(&self.state_dir)?.unwrap_or(NativeProfileVault {
            version: 1,
            active_profile_id: None,
            profiles: Default::default(),
        });
        let parsed_label = match raw_label {
            Some(l) => normalize_optional_label(l)
                .map_err(|e| NativeProfileError::new("INVALID_REQUEST", e, 400))?,
            None => None,
        };
        let id = random_uuid_v4();
        let label = parsed_label.unwrap_or_else(|| next_free_label(&vault));
        let rec = NativeProfileVaultRecord {
            id: id.clone(),
            label,
            email,
            identity_hash,
            auth_json: raw_auth,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        vault.profiles.insert(id, rec.clone());
        write_vault(&self.state_dir, &vault)?;
        let removed = scrub_stage_dir(&staging_home);
        if let Some(st) = self.stages.get_mut(stage_id) {
            st.terminal = true;
        }
        Ok((NativeProfilePublic::from(&rec), !removed))
    }

    pub fn cancel_stage(
        &mut self,
        stage_id: &str,
        writer_token: &str,
        now_ms: i64,
    ) -> Result<(bool, bool), NativeProfileError> {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        let Some(rec) = self.stages.get_mut(stage_id) else {
            return Err(NativeProfileError::new(
                "STAGING_NOT_FOUND",
                "Unknown staging session.",
                404,
            ));
        };
        if !constant_time_eq_bytes(rec.writer_token.as_bytes(), writer_token.as_bytes()) {
            return Err(NativeProfileError::new(
                "STAGING_NOT_FOUND",
                "Unknown staging session.",
                404,
            ));
        }
        if rec.terminal {
            return Ok((false, false));
        }
        let dir = PathBuf::from(&rec.staging_codex_home);
        let removed = scrub_stage_dir(&dir);
        rec.terminal = true;
        Ok((removed, !removed))
    }

    /// Crash-safe journaled atomic `CODEX_HOME/auth.json` switch respecting the native login lock.
    pub fn switch_profile_with_hook<F>(
        &mut self,
        target: &str,
        now_ms: i64,
        mut on_boundary: F,
    ) -> Result<NativeProfilePublic, NativeProfileError>
    where
        F: FnMut(NativeSwitchBoundary) -> Result<(), NativeProfileError>,
    {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        if read_switch_journal(&self.state_dir)?.is_some() {
            self.admission_gate = NativeAdmissionGate::Blocked {
                reason: "recovery-pending".to_owned(),
            };
            return Err(NativeProfileError::new(
                "RECOVERY_PENDING",
                "A prior native-profile switch was interrupted; run recover first.",
                409,
            ));
        }
        let mut vault = read_vault(&self.state_dir)?.ok_or_else(|| {
            NativeProfileError::new("PROFILE_NOT_FOUND", "No registered native profiles.", 404)
        })?;
        let target_trimmed = target.trim();
        let target_record = vault
            .profiles
            .values()
            .find(|p| p.id == target_trimmed || p.label.eq_ignore_ascii_case(target_trimmed))
            .cloned()
            .ok_or_else(|| {
                NativeProfileError::new("PROFILE_NOT_FOUND", "Target profile was not found.", 404)
            })?;

        let previous_auth_json = read_auth_json_utf8(&self.auth_json_path())?;
        verify_live_auth_matches_active(&vault, previous_auth_json.as_deref())?;

        let mut journal = NativeSwitchJournal {
            version: 1,
            from_profile_id: vault.active_profile_id.clone(),
            to_profile_id: target_record.id.clone(),
            previous_auth_json: previous_auth_json.clone(),
            target_auth_json: target_record.auth_json.clone(),
            boundary: NativeSwitchBoundary::JournalPrepared,
            started_at_ms: now_ms,
        };
        write_switch_journal(&self.state_dir, &journal)?;
        if let Err(err) = on_boundary(NativeSwitchBoundary::JournalPrepared) {
            self.admission_gate = NativeAdmissionGate::Blocked {
                reason: "recovery-pending".to_owned(),
            };
            return Err(err);
        }

        write_file_atomic_private(&self.auth_json_path(), target_record.auth_json.as_bytes())
            .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
        journal.boundary = NativeSwitchBoundary::AuthReplaced;
        write_switch_journal(&self.state_dir, &journal)?;
        if let Err(err) = on_boundary(NativeSwitchBoundary::AuthReplaced) {
            self.admission_gate = NativeAdmissionGate::Blocked {
                reason: "recovery-pending".to_owned(),
            };
            return Err(err);
        }

        persist_refreshed_auth_into_vault(
            &mut vault,
            journal.from_profile_id.as_deref(),
            previous_auth_json.as_deref(),
            now_ms,
        );
        vault.active_profile_id = Some(target_record.id.clone());
        write_vault(&self.state_dir, &vault)?;
        journal.boundary = NativeSwitchBoundary::VaultCommitted;
        write_switch_journal(&self.state_dir, &journal)?;
        if let Err(err) = on_boundary(NativeSwitchBoundary::VaultCommitted) {
            self.admission_gate = NativeAdmissionGate::Blocked {
                reason: "recovery-pending".to_owned(),
            };
            return Err(err);
        }

        journal.boundary = NativeSwitchBoundary::RuntimeTransitionPublished;
        write_switch_journal(&self.state_dir, &journal)?;
        if let Err(err) = on_boundary(NativeSwitchBoundary::RuntimeTransitionPublished) {
            self.admission_gate = NativeAdmissionGate::Blocked {
                reason: "recovery-pending".to_owned(),
            };
            return Err(err);
        }

        remove_switch_journal(&self.state_dir)?;
        let _ = on_boundary(NativeSwitchBoundary::JournalDeleted);
        self.admission_gate = NativeAdmissionGate::Ready;
        Ok(NativeProfilePublic::from(&target_record))
    }

    pub fn recover(
        &mut self,
        rollback: bool,
        now_ms: i64,
    ) -> Result<serde_json::Value, NativeProfileError> {
        let _lock = acquire_native_profile_lock(&self.state_dir, now_ms)?;
        let Some(journal) = read_switch_journal(&self.state_dir)? else {
            self.admission_gate = NativeAdmissionGate::Ready;
            let active = read_vault(&self.state_dir)?.and_then(|v| v.active_profile_id);
            return Ok(json!({
                "ok": true,
                "action": "noop",
                "activeProfileId": active,
            }));
        };
        let mut vault = read_vault(&self.state_dir)?.unwrap_or(NativeProfileVault {
            version: 1,
            active_profile_id: None,
            profiles: Default::default(),
        });

        let (action, active_id) = if rollback {
            let live_auth = read_file_no_symlink(&self.auth_json_path())
                .ok()
                .flatten()
                .and_then(|b| String::from_utf8(b).ok());
            persist_refreshed_auth_into_vault(
                &mut vault,
                Some(journal.to_profile_id.as_str()),
                live_auth.as_deref(),
                now_ms,
            );
            if let Some(prev_auth) = journal.previous_auth_json.as_deref() {
                write_file_atomic_private(&self.auth_json_path(), prev_auth.as_bytes())
                    .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
            }
            vault.active_profile_id = journal.from_profile_id.clone();
            write_vault(&self.state_dir, &vault)?;
            ("rolled-back", vault.active_profile_id)
        } else {
            persist_refreshed_auth_into_vault(
                &mut vault,
                journal.from_profile_id.as_deref(),
                journal.previous_auth_json.as_deref(),
                now_ms,
            );
            write_file_atomic_private(&self.auth_json_path(), journal.target_auth_json.as_bytes())
                .map_err(|e| NativeProfileError::new("PROFILE_STORAGE_UNSAFE", e, 409))?;
            vault.active_profile_id = Some(journal.to_profile_id.clone());
            write_vault(&self.state_dir, &vault)?;
            ("rolled-forward", vault.active_profile_id)
        };

        remove_switch_journal(&self.state_dir)?;
        self.admission_gate = NativeAdmissionGate::Ready;
        Ok(json!({
            "ok": true,
            "action": action,
            "activeProfileId": active_id,
        }))
    }

    fn require_stage_mut(
        &mut self,
        stage_id: &str,
        writer_token: &str,
        now_ms: i64,
    ) -> Result<&mut NativeStageRecord, NativeProfileError> {
        let Some(rec) = self.stages.get_mut(stage_id) else {
            return Err(NativeProfileError::new(
                "STAGING_NOT_FOUND",
                "Unknown staging session.",
                404,
            ));
        };
        if !constant_time_eq_bytes(rec.writer_token.as_bytes(), writer_token.as_bytes()) {
            return Err(NativeProfileError::new(
                "STAGING_NOT_FOUND",
                "Unknown staging session.",
                404,
            ));
        }
        if rec.terminal {
            return Err(NativeProfileError::new(
                "STAGING_TERMINAL",
                "Staging session is already finished or cancelled.",
                409,
            ));
        }
        if now_ms > rec.lease_expires_at {
            return Err(NativeProfileError::new(
                "STAGING_EXPIRED",
                "Staging lease expired.",
                410,
            ));
        }
        Ok(rec)
    }
}

/// Complete 10-route dispatcher under `/api/native-main-profiles`.
/// Zero tokens are ever serialized into responses.
pub fn handle_native_main_profiles_route(
    method: &Method,
    path: &str,
    body: &[u8],
    manager: &mut NativeProfileManager,
    now_ms: i64,
) -> Option<Response<RespBody>> {
    if !path.starts_with("/api/native-main-profiles") {
        return None;
    }

    let result = match (method, path) {
        (&Method::GET, "/api/native-main-profiles/admission") => {
            let mut payload = json!({});
            append_admission_fields(&mut payload, &manager.admission_gate);
            return Some(json_response(StatusCode::OK, &payload));
        }
        (&Method::GET, "/api/native-main-profiles") => {
            manager.list_profiles().map(|(active, list)| {
                json!({
                    "effectiveCodexHome": manager.codex_home.display().to_string(),
                    "activeProfileId": active,
                    "profiles": list,
                })
            })
        }
        (&Method::GET, "/api/native-main-profiles/doctor") => match manager.doctor(now_ms) {
            Ok(doc) => return Some(json_response(StatusCode::OK, &doc)),
            Err(err) => return Some(native_error_response(&err, Some(&manager.admission_gate))),
        },
        (&Method::POST, "/api/native-main-profiles/register") => parse_json_object(body)
            .map_err(|_| {
                NativeProfileError::new("INVALID_REQUEST", "A JSON object body is required.", 400)
            })
            .and_then(|obj| {
                let label = match obj.get("label") {
                    None => None,
                    Some(v) => Some(v.as_str().ok_or_else(|| {
                        NativeProfileError::new(
                            "INVALID_REQUEST",
                            "A profile label must be text.",
                            400,
                        )
                    })?),
                };
                let profile = manager.register_active(label, now_ms)?;
                Ok(json!({
                    "effectiveCodexHome": manager.codex_home.display().to_string(),
                    "profile": profile,
                }))
            }),
        (&Method::POST, "/api/native-main-profiles/stage") => {
            manager.prepare_stage(now_ms).map(|s| {
                json!({
                    "stageId": s.stage_id,
                    "writerToken": s.writer_token,
                    "stagingCodexHome": s.staging_codex_home,
                    "effectiveCodexHome": manager.codex_home.display().to_string(),
                    "leaseExpiresAt": s.lease_expires_at,
                    "heartbeatIntervalMs": STAGE_HEARTBEAT_INTERVAL_MS,
                })
            })
        }
        (&Method::POST, "/api/native-main-profiles/stage/heartbeat") => require_stage_creds(body)
            .and_then(|(sid, tok, _)| {
                let lease = manager.heartbeat_stage(&sid, &tok, now_ms)?;
                Ok(json!({ "ok": true, "leaseExpiresAt": lease }))
            }),
        (&Method::POST, "/api/native-main-profiles/stage/finish") => require_stage_creds(body)
            .and_then(|(sid, tok, obj)| {
                let label = match obj.get("label") {
                    None => None,
                    Some(v) => Some(v.as_str().ok_or_else(|| {
                        NativeProfileError::new(
                            "INVALID_REQUEST",
                            "A profile label must be text.",
                            400,
                        )
                    })?),
                };
                let (profile, plaintext_may_remain) =
                    manager.finish_stage(&sid, &tok, label, now_ms)?;
                Ok(json!({
                    "effectiveCodexHome": manager.codex_home.display().to_string(),
                    "profile": profile,
                    "plaintextMayRemain": plaintext_may_remain,
                }))
            }),
        (&Method::POST, "/api/native-main-profiles/stage/cancel") => require_stage_creds(body)
            .and_then(|(sid, tok, _)| {
                let (removed, pmr) = manager.cancel_stage(&sid, &tok, now_ms)?;
                Ok(json!({ "ok": true, "removed": removed, "plaintextMayRemain": pmr }))
            }),
        (&Method::POST, "/api/native-main-profiles/switch") => parse_json_object(body)
            .map_err(|_| {
                NativeProfileError::new("INVALID_REQUEST", "A JSON object body is required.", 400)
            })
            .and_then(|obj| {
                let target = obj.get("target").and_then(|v| v.as_str()).ok_or_else(|| {
                    NativeProfileError::new("INVALID_REQUEST", "A target profile is required.", 400)
                })?;
                let active = manager.switch_profile_with_hook(target, now_ms, |_| Ok(()))?;
                Ok(json!({
                    "ok": true,
                    "effectiveCodexHome": manager.codex_home.display().to_string(),
                    "activeProfile": active,
                    "restartRequired": true,
                }))
            }),
        (&Method::POST, "/api/native-main-profiles/recover") => parse_json_object(body)
            .map_err(|_| {
                NativeProfileError::new("INVALID_REQUEST", "A JSON object body is required.", 400)
            })
            .and_then(|obj| {
                let rollback = obj
                    .get("rollback")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                manager.recover(rollback, now_ms)
            }),
        _ => {
            return Some(json_response(
                StatusCode::NOT_FOUND,
                &json!({
                    "error": "Unknown native-profile operation",
                    "code": "INVALID_REQUEST",
                }),
            ));
        }
    };

    match result {
        Ok(payload) => Some(json_response(StatusCode::OK, &payload)),
        Err(err) => Some(native_error_response(&err, None)),
    }
}
