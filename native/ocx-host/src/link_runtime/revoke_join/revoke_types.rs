use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use serde_json::json;

use super::super::child_ops::format_iso8601_utc_ms;
use super::super::fs_io::csprng_hex;
use super::super::store::{
    LinkChildKind, LinkDirection, LinkRecord, LinkStoreError, LinkStoreHandle,
};
use super::super::tombstones::{LinkTombstone, TombstoneStoreError, TombstoneStoreHandle};
use super::retirement::{LinkRetirementError, LinkRetirementMode, list_retirement_receipts};
use super::{
    LinkOperation, OperationErrorRecord, OperationKind, OperationState, OperationsJournal,
    OperationsJournalError, PurgeReceipt, assert_room_for_new_operation,
    canonical_operation_digest, operations_journal_path, prune_operations, read_operations_journal,
    write_operations_journal,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeRequest {
    pub link_id: String,
    pub force: bool,
    pub purge: bool,
    pub operation_id: Option<String>,
}

impl RevokeRequest {
    pub fn mode(&self) -> LinkRetirementMode {
        if self.force {
            LinkRetirementMode::Force
        } else if self.purge {
            LinkRetirementMode::Purge
        } else {
            LinkRetirementMode::Disconnect
        }
    }

    pub fn digest(&self) -> String {
        canonical_operation_digest(&json!({
            "kind": "revoke",
            "linkId": self.link_id,
            "force": self.force,
            "purge": self.purge,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCleanupOutcome {
    Succeeded {
        purged: bool,
    },
    /// Cleanup provably did not mutate the Child (e.g., platform probe fail, mismatch, residual).
    FailedUntouched {
        code: String,
    },
    /// Cleanup may have started or partially mutated the Child (e.g., timeout, nonzero exit).
    FailedAttempted {
        code: String,
    },
}

/// Optional fault-injection point to prove crash-resumability across every journal boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeCrashPoint {
    AfterJournalOpen,
    AfterTunnelStop,
    AfterRemoteCleanup,
    AfterReceiptClaim,
    AfterKeyRevoke,
    AfterRecordDelete,
    AfterWsClose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeOutcome {
    pub link_id: String,
    pub replayed: bool,
    pub ws_closed_code: Option<u16>,
    pub purge_receipt: Option<PurgeReceipt>,
}

#[derive(Debug)]
pub enum RevokeError {
    InvalidRequest(&'static str),
    LinkNotFound,
    LinkChanged,
    OperationMismatch,
    OperationInProgress,
    OperationRecoveredUnknown,
    RemoteCleanupFailed { code: String, tunnel_restored: bool },
    KeyRevokeFailed,
    ReceiptConflict,
    SimulatedCrash(RevokeCrashPoint),
    Store(LinkStoreError),
    Tombstone(TombstoneStoreError),
    Journal(OperationsJournalError),
    Retirement(LinkRetirementError),
}

impl fmt::Display for RevokeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(msg) => write!(f, "invalid revoke request: {msg}"),
            Self::LinkNotFound => write!(f, "link not found"),
            Self::LinkChanged => write!(f, "link changed during removal"),
            Self::OperationMismatch => write!(f, "operationId reused with different parameters"),
            Self::OperationInProgress => {
                write!(f, "another open revoke operation exists for this link")
            }
            Self::OperationRecoveredUnknown => {
                write!(
                    f,
                    "crashed open revoke settled to unknown; operator resolution required"
                )
            }
            Self::RemoteCleanupFailed {
                code,
                tunnel_restored,
            } => write!(
                f,
                "remote cleanup failed ({code}, tunnel_restored={tunnel_restored})"
            ),
            Self::KeyRevokeFailed => write!(f, "failed to revoke link API key"),
            Self::ReceiptConflict => write!(f, "retirement receipt conflict"),
            Self::SimulatedCrash(pt) => write!(f, "simulated crash at {pt:?}"),
            Self::Store(err) => write!(f, "{err}"),
            Self::Tombstone(err) => write!(f, "{err}"),
            Self::Journal(err) => write!(f, "{err}"),
            Self::Retirement(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RevokeError {}

impl From<LinkStoreError> for RevokeError {
    fn from(e: LinkStoreError) -> Self {
        Self::Store(e)
    }
}

impl From<TombstoneStoreError> for RevokeError {
    fn from(e: TombstoneStoreError) -> Self {
        Self::Tombstone(e)
    }
}

impl From<OperationsJournalError> for RevokeError {
    fn from(e: OperationsJournalError) -> Self {
        Self::Journal(e)
    }
}

impl From<LinkRetirementError> for RevokeError {
    fn from(e: LinkRetirementError) -> Self {
        Self::Retirement(e)
    }
}

pub trait RevokePort {
    fn now_ms(&self) -> i64;
    fn stop_tunnel(&mut self, link_id: &str);
    fn restart_tunnel(&mut self, link_id: &str);
    fn run_remote_cleanup(&mut self, record: &LinkRecord, purge: bool) -> RemoteCleanupOutcome;
    fn revoke_api_key(&mut self, api_key_id: &str) -> bool;
    /// Returns true if the link's API key is still intact (used for former-owner receipt reown).
    fn key_intact(&self, _record: &LinkRecord) -> bool {
        true
    }
    fn close_link_websockets(&mut self, link_id: &str, code: u16, reason: &str);
    fn crash_point(&self) -> Option<RevokeCrashPoint> {
        None
    }
}

/// Reloads `operations.json`, merges the updated `op` entry (preventing lost concurrent writes),
/// and prunes while pinning owners & formerOwners of ALL retirement receipts in `link_dir`
/// (failing closed if any receipt on disk is unreadable).
pub(crate) fn merge_and_persist_operation(
    link_dir: &Path,
    updated_op: &LinkOperation,
    now_ms: i64,
) -> Result<(), OperationsJournalError> {
    let journal_path = operations_journal_path(link_dir);
    let mut fresh = read_operations_journal(&journal_path)?;
    if let Some(existing) = fresh
        .operations
        .iter_mut()
        .find(|o| o.operation_id == updated_op.operation_id)
    {
        *existing = updated_op.clone();
    } else {
        fresh.operations.push(updated_op.clone());
    }
    persist_journal_pinning_all_receipts(link_dir, &fresh, now_ms)
}

pub(crate) fn persist_journal_pinning_all_receipts(
    link_dir: &Path,
    journal: &OperationsJournal,
    now_ms: i64,
) -> Result<(), OperationsJournalError> {
    let (receipts, had_unreadable) = list_retirement_receipts(link_dir);
    let mut pinned = HashSet::new();
    for r in &receipts {
        if let Some(id) = &r.operation_id {
            pinned.insert(id.clone());
        }
        if let Some(id) = &r.former_owner {
            pinned.insert(id.clone());
        }
    }
    let pruned = prune_operations(journal, now_ms, |op| {
        had_unreadable || pinned.contains(&op.operation_id)
    });
    write_operations_journal(&operations_journal_path(link_dir), &pruned)
}

pub(crate) fn settle_journal_failure(
    op: &mut LinkOperation,
    state: OperationState,
    code: &str,
    status: u16,
    now_ms: i64,
) {
    let ts = format_iso8601_utc_ms(now_ms);
    op.state = state;
    op.error = Some(OperationErrorRecord {
        code: code.to_owned(),
        status,
    });
    op.finished_at = Some(ts.clone());
    op.updated_at = ts;
}

/// Fences a displaced journal owner to `Unknown` on plain `--force` takeover before receipt clear.
pub(crate) fn fence_displaced_owner_to_unknown(
    link_dir: &Path,
    displaced_owner_id: &str,
    now_ms: i64,
) -> Result<(), OperationsJournalError> {
    let journal_path = operations_journal_path(link_dir);
    let mut fresh = read_operations_journal(&journal_path)?;
    if let Some(op) = fresh
        .operations
        .iter_mut()
        .find(|o| o.operation_id == displaced_owner_id)
        && matches!(op.state, OperationState::Open | OperationState::Unknown)
    {
        let ts = format_iso8601_utc_ms(now_ms);
        op.state = OperationState::Unknown;
        op.error.get_or_insert(OperationErrorRecord {
            code: "force_takeover".to_owned(),
            status: 409,
        });
        op.finished_at.get_or_insert_with(|| ts.clone());
        op.updated_at = ts;
        persist_journal_pinning_all_receipts(link_dir, &fresh, now_ms)?;
    }
    Ok(())
}

/// RAII guard that removes our freshly written tombstone on any non-committed error path.
pub(crate) struct TombstoneGuard<'a> {
    tombstones: &'a TombstoneStoreHandle,
    store_handle: &'a LinkStoreHandle,
    written: Option<LinkTombstone>,
    committed: bool,
}

impl<'a> TombstoneGuard<'a> {
    pub fn new(tombstones: &'a TombstoneStoreHandle, store_handle: &'a LinkStoreHandle) -> Self {
        Self {
            tombstones,
            store_handle,
            written: None,
            committed: false,
        }
    }

    pub fn track(&mut self, ts: LinkTombstone) {
        self.written = Some(ts);
    }

    pub fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for TombstoneGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(ts) = &self.written {
            let link_exists = self
                .store_handle
                .load()
                .is_ok_and(|rev| rev.store.links.iter().any(|l| l.id == ts.link_id));
            let _ = self.tombstones.remove_own_tombstone(ts, link_exists);
        }
    }
}

pub(crate) fn replay_non_open_operation(op: &LinkOperation) -> Result<RevokeOutcome, RevokeError> {
    match op.state {
        OperationState::Committed => Ok(RevokeOutcome {
            link_id: op.link_id.clone().unwrap_or_default(),
            replayed: true,
            ws_closed_code: None,
            purge_receipt: op.receipt.clone(),
        }),
        OperationState::FailedClean => Err(RevokeError::RemoteCleanupFailed {
            code: op
                .error
                .as_ref()
                .map_or_else(|| "failed".to_owned(), |e| e.code.clone()),
            tunnel_restored: true,
        }),
        OperationState::Unknown | OperationState::Residual => {
            Err(RevokeError::RemoteCleanupFailed {
                code: op
                    .error
                    .as_ref()
                    .map_or_else(|| "unknown".to_owned(), |e| e.code.clone()),
                tunnel_restored: false,
            })
        }
        OperationState::Open => Err(RevokeError::OperationInProgress),
    }
}

/// Exact port of `recoverRevoke`: a crashed `Open` revoke without a retirement receipt NEVER
/// re-runs remote cleanup if any intent was already written — it settles to `Unknown`.
pub(crate) fn recover_crashed_open_revoke(
    link_dir: &Path,
    existing_op: &LinkOperation,
    now_ms: i64,
) -> Result<RevokeOutcome, RevokeError> {
    let mut op = existing_op.clone();
    if op.effects.is_empty() {
        settle_journal_failure(
            &mut op,
            OperationState::FailedClean,
            "crashed_before_intent",
            500,
            now_ms,
        );
        merge_and_persist_operation(link_dir, &op, now_ms)?;
        return Err(RevokeError::RemoteCleanupFailed {
            code: "crashed_before_intent".to_owned(),
            tunnel_restored: true,
        });
    }
    settle_journal_failure(
        &mut op,
        OperationState::Unknown,
        "recovered_after_crash",
        500,
        now_ms,
    );
    merge_and_persist_operation(link_dir, &op, now_ms)?;
    Err(RevokeError::OperationRecoveredUnknown)
}

pub(crate) fn build_needed_tombstone(
    record: &LinkRecord,
    force: bool,
    record_was_listed: bool,
    now_ms: i64,
) -> Option<LinkTombstone> {
    if !force
        || !record_was_listed
        || record.direction != LinkDirection::HubInitiated
        || record.child_kind != Some(LinkChildKind::Ephemeral)
    {
        return None;
    }
    let fp = record.host_key_fingerprint.clone()?;
    Some(LinkTombstone {
        link_id: record.id.clone(),
        alias: record.alias.clone(),
        host_key_fingerprint: fp,
        remote_platform: record.remote_platform,
        routes: record.routes.clone(),
        explicit_route: record.explicit_route.clone(),
        exclusive: record.exclusive,
        revoked_at: format_iso8601_utc_ms(now_ms),
        attempt: csprng_hex(8).ok(),
        ext: None,
    })
}

pub(crate) fn ensure_open_journal_entry(
    journal: &mut OperationsJournal,
    req: &RevokeRequest,
    record: &LinkRecord,
    digest: &str,
    now_ms: i64,
) -> Result<Option<LinkOperation>, RevokeError> {
    let Some(op_id) = req.operation_id.as_deref() else {
        return Ok(None);
    };
    if let Some(existing) = journal.operations.iter().find(|o| o.operation_id == op_id) {
        return Ok(Some(existing.clone()));
    }
    assert_room_for_new_operation(journal, now_ms)?;
    let ts = format_iso8601_utc_ms(now_ms);
    Ok(Some(LinkOperation {
        operation_id: op_id.to_owned(),
        kind: OperationKind::Revoke,
        alias: record.alias.clone(),
        digest: digest.to_owned(),
        created_at: ts.clone(),
        updated_at: ts,
        state: OperationState::Open,
        reserved: None,
        link_id: Some(record.id.clone()),
        effects: Vec::new(),
        error: None,
        receipt: None,
        finished_at: None,
        resolved_at: None,
        child_residual: None,
    }))
}
