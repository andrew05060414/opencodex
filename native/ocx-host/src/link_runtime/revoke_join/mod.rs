pub mod join;
pub mod lease;
pub mod retirement;
pub mod revoke;
pub mod revoke_types;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::child_ops::format_iso8601_utc_ms;
use super::crypto_codec::hex_encode_lower;
use super::fs_io::{
    PrivateFsError, read_private_utf8_bounded, sha256_bytes, write_private_file_atomic,
};
use super::validation::{
    ExplicitRoute, is_valid_api_key_id, is_valid_link_id, is_valid_link_port, is_valid_sha256_hex,
    is_valid_ssh_alias, parse_iso8601_timestamp_ms, validate_explicit_route,
};

pub use join::{
    ClientLinkState, IssuedLinkPayload, JOIN_CONFIRM_TTL_MS, JOIN_TUNNEL_PORT_MAX,
    JOIN_TUNNEL_PORT_MIN, JOIN_TUNNEL_READY_TIMEOUT_MS, JoinConfirmedHost, JoinError,
    JoinFailureCode, JoinPort, JoinSuccess, ListenPidOwnership, join_home, parse_issued_link,
};
pub use lease::{
    EphemeralIssuePlan, EphemeralIssueRefusal, IssuedEphemeralLease, LEASE_SWEEP_INTERVAL_MS,
    LEASE_TTL_MAX_SECONDS, LEASE_TTL_MIN_SECONDS, LeaseError, LinkLeaseStatus,
    MAX_EPHEMERAL_LEASES, OneTimeLeaseKey, RenewedEphemeralLease, issue_ephemeral_lease,
    issue_ephemeral_lease_with_hooks, lease_key_fingerprint, plan_ephemeral_issue,
    renew_ephemeral_lease, sweep_expired_ephemeral_links, verify_lease_key,
};
pub use retirement::{
    LinkRetirement, LinkRetirementError, LinkRetirementMode, claim_link_retirement,
    clear_link_retirement, disown_link_retirement, list_retirement_receipts, read_link_retirement,
    reown_link_retirement, retirement_path_for,
};
pub use revoke::{
    RemoteCleanupOutcome, RevokeCrashPoint, RevokeError, RevokeOutcome, RevokePort, RevokeRequest,
    execute_revoke_transaction, is_revoked_device_blocked,
};

pub const LINK_WS_REVOKED_CLOSE_CODE: u16 = 4401;
pub const LINK_WS_REVOKED_CLOSE_REASON: &str = "link revoked";

pub const OPERATIONS_JOURNAL_VERSION: u32 = 1;
pub const MAX_OPERATIONS_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;
pub const OPERATION_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
pub const OPERATION_JOURNAL_MAX_UNSETTLED: usize = 256;
pub const OPERATION_JOURNAL_MAX_SETTLED: usize = 256;
pub const OPERATION_REPLAY_MIN_MS: i64 = 2 * 60 * 60 * 1_000;
pub const OPERATION_PRUNE_FLOOR_MS: i64 = OPERATION_REPLAY_MIN_MS + 180_000;
pub const OPERATION_JOURNAL_MAX_RECENT_SETTLED: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Enroll,
    Revoke,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Open,
    Committed,
    FailedClean,
    Residual,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationEffect {
    Plant,
    KeyIssued,
    LinkRecorded,
    ChildEnrolled,
    RelayVerified,
    RemoteCleanup,
    KeyRevoked,
    RecordRemoved,
}

impl OperationEffect {
    fn valid_for(self, kind: OperationKind) -> bool {
        match kind {
            OperationKind::Enroll => matches!(
                self,
                Self::Plant
                    | Self::KeyIssued
                    | Self::LinkRecorded
                    | Self::ChildEnrolled
                    | Self::RelayVerified
            ),
            OperationKind::Revoke => {
                matches!(
                    self,
                    Self::RemoteCleanup | Self::KeyRevoked | Self::RecordRemoved
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectPhase {
    Intent,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EffectMark {
    pub effect: OperationEffect,
    pub phase: EffectPhase,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnrollReservation {
    pub link_id: String,
    pub api_key_id: String,
    pub tunnel_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_route: Option<ExplicitRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationErrorRecord {
    pub code: String,
    pub status: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PurgeReceipt {
    pub purged: bool,
    pub link_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinkOperation {
    pub operation_id: String,
    pub kind: OperationKind,
    pub alias: String,
    pub digest: String,
    pub created_at: String,
    pub updated_at: String,
    pub state: OperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<EnrollReservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_id: Option<String>,
    pub effects: Vec<EffectMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<OperationErrorRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<PurgeReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_residual: Option<bool>,
}

impl LinkOperation {
    pub fn has_effect(&self, effect: OperationEffect, phase: EffectPhase) -> bool {
        self.effects
            .iter()
            .any(|m| m.effect == effect && m.phase == phase)
    }

    pub fn push_effect(&mut self, effect: OperationEffect, phase: EffectPhase, now_ms: i64) {
        if !self.has_effect(effect, phase) {
            let at = format_iso8601_utc_ms(now_ms);
            self.effects.push(EffectMark {
                effect,
                phase,
                at: at.clone(),
            });
            self.updated_at = at;
        }
    }

    pub fn is_settled(&self) -> bool {
        matches!(
            self.state,
            OperationState::Committed | OperationState::FailedClean
        ) || (matches!(
            self.state,
            OperationState::Residual | OperationState::Unknown
        ) && self.resolved_at.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationsJournal {
    pub version: u32,
    pub operations: Vec<LinkOperation>,
}

impl Default for OperationsJournal {
    fn default() -> Self {
        Self::empty()
    }
}

impl OperationsJournal {
    pub fn empty() -> Self {
        Self {
            version: OPERATIONS_JOURNAL_VERSION,
            operations: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub enum OperationsJournalError {
    InvalidSchema(String),
    FullUnsettled,
    FullRecentSettled,
    Fs(PrivateFsError),
}

impl fmt::Display for OperationsJournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema(msg) => write!(f, "invalid operations.json: {msg}"),
            Self::FullUnsettled => write!(
                f,
                "operations.json reached {OPERATION_JOURNAL_MAX_UNSETTLED} unsettled entries"
            ),
            Self::FullRecentSettled => write!(
                f,
                "operations.json reached {OPERATION_JOURNAL_MAX_RECENT_SETTLED} recent settled entries"
            ),
            Self::Fs(err) => write!(f, "operations.json I/O error: {err}"),
        }
    }
}

impl std::error::Error for OperationsJournalError {}

impl From<PrivateFsError> for OperationsJournalError {
    fn from(err: PrivateFsError) -> Self {
        Self::Fs(err)
    }
}

pub fn operations_journal_path(link_dir: &Path) -> PathBuf {
    link_dir.join("operations.json")
}

pub fn is_valid_operation_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn is_valid_error_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b':')
        })
}

pub fn canonical_operation_digest(value: &Value) -> String {
    let canonical = canonicalize_json(value);
    let encoded = serde_json::to_string(&canonical).unwrap_or_default();
    hex_encode_lower(&sha256_bytes(encoded.as_bytes()))
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn validate_operations_journal(
    journal: &OperationsJournal,
) -> Result<(), OperationsJournalError> {
    if journal.version != OPERATIONS_JOURNAL_VERSION {
        return Err(OperationsJournalError::InvalidSchema(
            "unsupported operations.json version".to_owned(),
        ));
    }
    let mut seen = HashSet::with_capacity(journal.operations.len());
    for (idx, op) in journal.operations.iter().enumerate() {
        validate_operation(op, idx)?;
        if !seen.insert(op.operation_id.as_str()) {
            return Err(OperationsJournalError::InvalidSchema(
                "duplicate operation ids".to_owned(),
            ));
        }
    }
    Ok(())
}

fn validate_operation(op: &LinkOperation, idx: usize) -> Result<(), OperationsJournalError> {
    let fail = |field: &str| {
        OperationsJournalError::InvalidSchema(format!("operations[{idx}].{field} is invalid"))
    };
    if !is_valid_operation_id(&op.operation_id) {
        return Err(fail("operationId"));
    }
    if !is_valid_ssh_alias(&op.alias) {
        return Err(fail("alias"));
    }
    if !is_valid_sha256_hex(&op.digest) {
        return Err(fail("digest"));
    }
    if parse_iso8601_timestamp_ms(&op.created_at).is_none()
        || parse_iso8601_timestamp_ms(&op.updated_at).is_none()
    {
        return Err(fail("timestamp"));
    }
    match op.kind {
        OperationKind::Enroll => {
            let Some(res) = &op.reserved else {
                return Err(fail("reserved"));
            };
            if !is_valid_link_id(&res.link_id)
                || !is_valid_api_key_id(&res.api_key_id)
                || res.tunnel_port.is_some_and(|p| !is_valid_link_port(p))
                || res.exclusive.is_some_and(|e| !e)
                || res
                    .explicit_route
                    .as_ref()
                    .is_some_and(|r| !validate_explicit_route(r) || res.exclusive != Some(true))
                || op.link_id.is_some()
                || op.receipt.is_some()
                || op.child_residual == Some(false)
            {
                return Err(fail("reserved"));
            }
        }
        OperationKind::Revoke => {
            if op.reserved.is_some()
                || !op.link_id.as_deref().is_some_and(is_valid_link_id)
                || op.child_residual.is_some()
            {
                return Err(fail("linkId"));
            }
        }
    }
    for mark in &op.effects {
        if !mark.effect.valid_for(op.kind) || parse_iso8601_timestamp_ms(&mark.at).is_none() {
            return Err(fail("effects"));
        }
    }
    if let Some(err) = &op.error
        && (!is_valid_error_code(&err.code) || !(400..=599).contains(&err.status))
    {
        return Err(fail("error"));
    }
    if let Some(receipt) = &op.receipt
        && (!receipt.purged || op.link_id.as_deref() != Some(receipt.link_id.as_str()))
    {
        return Err(fail("receipt"));
    }
    if (op.state == OperationState::Open) != op.finished_at.is_none() {
        return Err(fail("finishedAt"));
    }
    if op
        .finished_at
        .as_deref()
        .is_some_and(|ts| parse_iso8601_timestamp_ms(ts).is_none())
    {
        return Err(fail("finishedAt"));
    }
    if let Some(resolved) = &op.resolved_at
        && (parse_iso8601_timestamp_ms(resolved).is_none()
            || !matches!(op.state, OperationState::Residual | OperationState::Unknown))
    {
        return Err(fail("resolvedAt"));
    }
    Ok(())
}

pub fn read_operations_journal(path: &Path) -> Result<OperationsJournal, OperationsJournalError> {
    let Some((text, _)) = read_private_utf8_bounded(path, MAX_OPERATIONS_JOURNAL_BYTES)? else {
        return Ok(OperationsJournal::empty());
    };
    let journal: OperationsJournal = serde_json::from_str(&text)
        .map_err(|err| OperationsJournalError::InvalidSchema(err.to_string()))?;
    validate_operations_journal(&journal)?;
    Ok(journal)
}

pub fn write_operations_journal(
    path: &Path,
    journal: &OperationsJournal,
) -> Result<(), OperationsJournalError> {
    validate_operations_journal(journal)?;
    let mut json = serde_json::to_string_pretty(journal)
        .map_err(|err| OperationsJournalError::InvalidSchema(err.to_string()))?;
    json.push('\n');
    write_private_file_atomic(path, json.as_bytes())?;
    Ok(())
}

pub fn prune_operations<F>(journal: &OperationsJournal, now_ms: i64, keep: F) -> OperationsJournal
where
    F: Fn(&LinkOperation) -> bool,
{
    let expired = |at: Option<&str>| {
        at.and_then(parse_iso8601_timestamp_ms)
            .is_some_and(|ts| now_ms.saturating_sub(ts) > OPERATION_RETENTION_MS)
    };
    let retained: Vec<LinkOperation> = journal
        .operations
        .iter()
        .filter(|op| {
            if keep(op) {
                return true;
            }
            match op.state {
                OperationState::Committed | OperationState::FailedClean => {
                    !expired(op.finished_at.as_deref())
                }
                OperationState::Residual | OperationState::Unknown => {
                    !expired(op.resolved_at.as_deref())
                }
                OperationState::Open => true,
            }
        })
        .cloned()
        .collect();

    let settled_count = retained.iter().filter(|op| op.is_settled()).count();
    if settled_count <= OPERATION_JOURNAL_MAX_SETTLED {
        return OperationsJournal {
            version: OPERATIONS_JOURNAL_VERSION,
            operations: retained,
        };
    }
    let mut candidates: Vec<(usize, i64)> = retained
        .iter()
        .enumerate()
        .filter(|(_, op)| {
            op.is_settled()
                && !keep(op)
                && parse_iso8601_timestamp_ms(settled_timestamp(op))
                    .is_some_and(|ts| now_ms.saturating_sub(ts) > OPERATION_PRUNE_FLOOR_MS)
        })
        .map(|(i, op)| {
            (
                i,
                parse_iso8601_timestamp_ms(settled_timestamp(op)).unwrap_or(0),
            )
        })
        .collect();
    candidates.sort_by_key(|(idx, ts)| (*ts, *idx));
    let drop_n = settled_count - OPERATION_JOURNAL_MAX_SETTLED;
    let dropped: HashSet<usize> = candidates
        .into_iter()
        .take(drop_n)
        .map(|(i, _)| i)
        .collect();
    let operations = retained
        .into_iter()
        .enumerate()
        .filter_map(|(i, op)| (!dropped.contains(&i)).then_some(op))
        .collect();
    OperationsJournal {
        version: OPERATIONS_JOURNAL_VERSION,
        operations,
    }
}

pub fn assert_room_for_new_operation(
    journal: &OperationsJournal,
    now_ms: i64,
) -> Result<(), OperationsJournalError> {
    let kept = prune_operations(journal, now_ms, |_| false);
    if kept.operations.iter().filter(|op| !op.is_settled()).count()
        >= OPERATION_JOURNAL_MAX_UNSETTLED
    {
        return Err(OperationsJournalError::FullUnsettled);
    }
    let recent_settled = kept
        .operations
        .iter()
        .filter(|op| {
            op.is_settled()
                && op
                    .resolved_at
                    .as_deref()
                    .or(op.finished_at.as_deref())
                    .and_then(parse_iso8601_timestamp_ms)
                    .is_some_and(|ts| now_ms.saturating_sub(ts) <= OPERATION_PRUNE_FLOOR_MS)
        })
        .count();
    if recent_settled >= OPERATION_JOURNAL_MAX_RECENT_SETTLED {
        return Err(OperationsJournalError::FullRecentSettled);
    }
    Ok(())
}

fn settled_timestamp(op: &LinkOperation) -> &str {
    op.resolved_at
        .as_deref()
        .or(op.finished_at.as_deref())
        .unwrap_or(&op.updated_at)
}

/// Exact port of TS `revokeSuspendsLink`: suspends only when an unresolved `Revoke` for `link_id`
/// reached `RemoteCleanup:Intent` and is either `Unknown` or a dead (`!is_live`) `Open` entry.
pub fn revoke_suspends_link(journal: &OperationsJournal, link_id: &str) -> bool {
    revoke_suspends_link_with_live(journal, link_id, |_| false)
}

pub fn revoke_suspends_link_with_live<F>(
    journal: &OperationsJournal,
    link_id: &str,
    is_live: F,
) -> bool
where
    F: Fn(&str) -> bool,
{
    journal.operations.iter().any(|op| {
        op.kind == OperationKind::Revoke
            && op.link_id.as_deref() == Some(link_id)
            && op.resolved_at.is_none()
            && op.has_effect(OperationEffect::RemoteCleanup, EffectPhase::Intent)
            && match op.state {
                OperationState::Open => !is_live(&op.operation_id),
                OperationState::Unknown => true,
                _ => false,
            }
    })
}
