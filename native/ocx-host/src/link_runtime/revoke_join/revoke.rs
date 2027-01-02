use std::path::Path;

use super::super::child_ops::format_iso8601_utc_ms;
use super::super::store::{LinkDirection, LinkRecord, LinkStoreHandle};
use super::super::tombstones::{RecordTombstoneOutcome, TombstoneStoreHandle};
use super::retirement::{
    LinkRetirement, LinkRetirementMode, claim_link_retirement, clear_link_retirement,
    disown_link_retirement, read_link_retirement, reown_link_retirement,
};
pub use super::revoke_types::{
    RemoteCleanupOutcome, RevokeCrashPoint, RevokeError, RevokeOutcome, RevokePort, RevokeRequest,
};
use super::revoke_types::{
    TombstoneGuard, build_needed_tombstone, ensure_open_journal_entry,
    fence_displaced_owner_to_unknown, merge_and_persist_operation, recover_crashed_open_revoke,
    replay_non_open_operation, settle_journal_failure,
};
use super::{
    EffectPhase, LINK_WS_REVOKED_CLOSE_CODE, LINK_WS_REVOKED_CLOSE_REASON, LinkOperation,
    OperationEffect, OperationKind, OperationState, OperationsJournal, PurgeReceipt,
    operations_journal_path, read_operations_journal, revoke_suspends_link,
};

/// Crash-safe revocation across every journal boundary:
/// snapshot + tombstone + journal open -> stop tunnel -> remote cleanup -> atomic receipt claim ->
/// key revoke -> delete link record -> WS 4401 close -> settle journal -> clear receipt.
pub fn execute_revoke_transaction<P: RevokePort>(
    link_dir: &Path,
    store_handle: &LinkStoreHandle,
    tombstones: &TombstoneStoreHandle,
    req: &RevokeRequest,
    port: &mut P,
) -> Result<RevokeOutcome, RevokeError> {
    if req.force && req.purge {
        return Err(RevokeError::InvalidRequest(
            "force and purge cannot be combined",
        ));
    }

    let journal_path = operations_journal_path(link_dir);
    let now_ms = port.now_ms();
    let digest = req.digest();

    let mut journal = read_operations_journal(&journal_path)?;
    let existing_receipt = read_link_retirement(link_dir, &req.link_id)?;

    if let Some(op_id) = req.operation_id.as_deref()
        && let Some(existing_op) = journal.operations.iter().find(|o| o.operation_id == op_id)
    {
        if existing_op.digest != digest
            || existing_op.kind != OperationKind::Revoke
            || existing_op.link_id.as_deref() != Some(req.link_id.as_str())
        {
            return Err(RevokeError::OperationMismatch);
        }
        let owns_receipt = existing_receipt.as_ref().is_some_and(|r| {
            r.operation_id.as_deref() == Some(op_id) || r.former_owner.as_deref() == Some(op_id)
        });
        if existing_op.state != OperationState::Open && !owns_receipt {
            return replay_non_open_operation(existing_op);
        }
        if existing_op.state == OperationState::Open && !owns_receipt {
            return recover_crashed_open_revoke(link_dir, existing_op, now_ms);
        }
    }

    // Refuse if another distinct Open revoke is active for this link.
    if journal.operations.iter().any(|o| {
        o.kind == OperationKind::Revoke
            && o.state == OperationState::Open
            && o.link_id.as_deref() == Some(req.link_id.as_str())
            && req.operation_id.as_deref() != Some(o.operation_id.as_str())
    }) && !(req.force && req.operation_id.is_none() && existing_receipt.is_some())
    {
        return Err(RevokeError::OperationInProgress);
    }

    let rev_before = store_handle.load()?;
    let active_record = rev_before
        .store
        .links
        .iter()
        .find(|l| l.id == req.link_id)
        .cloned();
    let record_was_listed = active_record.is_some();

    let ResolvedTarget {
        record,
        mut receipt,
        displaced_owner,
        newly_disowned,
    } = resolve_target_and_receipt(link_dir, active_record, existing_receipt, req, port)?;

    let mut displaced_guard = DisplacedOwnerGuard {
        link_dir,
        receipt: newly_disowned.then(|| receipt.clone()).flatten(),
        owner: newly_disowned.then(|| displaced_owner.clone()).flatten(),
    };

    if req.purge && record.lease.is_some() {
        return Err(RevokeError::InvalidRequest("cannot purge ephemeral lease"));
    }

    let mut ts_guard = TombstoneGuard::new(tombstones, store_handle);
    let needed_tombstone = build_needed_tombstone(&record, req.force, record_was_listed, now_ms);
    if let Some(ref ts) = needed_tombstone
        && tombstones.record_tombstone(ts.clone())? == RecordTombstoneOutcome::Recorded
    {
        ts_guard.track(ts.clone());
    }

    let cleanup_already_recorded =
        cleanup_recorded_for_receipt(&journal, req.operation_id.as_deref(), receipt.as_ref());
    let cleanup_done = receipt.is_some() && (!record_was_listed || cleanup_already_recorded);
    let cleanup_needed =
        !req.force && record.direction == LinkDirection::HubInitiated && !cleanup_done;

    let mut active_op = ensure_open_journal_entry(&mut journal, req, &record, &digest, now_ms)?;
    if let Some(ref mut op) = active_op {
        let first_effect = if cleanup_needed {
            OperationEffect::RemoteCleanup
        } else {
            OperationEffect::KeyRevoked
        };
        op.push_effect(first_effect, EffectPhase::Intent, now_ms);
        merge_and_persist_operation(link_dir, op, now_ms)?;
    }
    if port.crash_point() == Some(RevokeCrashPoint::AfterJournalOpen) {
        displaced_guard.leave_disowned();
        return Err(RevokeError::SimulatedCrash(
            RevokeCrashPoint::AfterJournalOpen,
        ));
    }

    port.stop_tunnel(&record.id);
    if port.crash_point() == Some(RevokeCrashPoint::AfterTunnelStop) {
        displaced_guard.leave_disowned();
        return Err(RevokeError::SimulatedCrash(
            RevokeCrashPoint::AfterTunnelStop,
        ));
    }

    let mut purge_receipt: Option<PurgeReceipt> =
        active_op.as_ref().and_then(|o| o.receipt.clone());
    if cleanup_needed {
        purge_receipt = run_cleanup_phase(link_dir, active_op.as_mut(), &record, req, port)?;
    }
    maybe_crash(port, RevokeCrashPoint::AfterRemoteCleanup)?;

    if receipt.is_none() {
        let rev_now = store_handle.load()?;
        match claim_link_retirement(
            link_dir,
            &record,
            &rev_now.store,
            Some(req.mode()),
            req.operation_id.as_deref(),
        ) {
            Ok(claimed) => receipt = Some(claimed),
            Err(err) => {
                if req.operation_id.is_none() || !cleanup_needed {
                    port.restart_tunnel(&record.id);
                }
                if let Some(ref mut op) = active_op {
                    let state = if cleanup_needed {
                        OperationState::Unknown
                    } else {
                        OperationState::FailedClean
                    };
                    settle_journal_failure(
                        op,
                        state,
                        "retirement_claim_failed",
                        409,
                        port.now_ms(),
                    );
                    let _ = merge_and_persist_operation(link_dir, op, port.now_ms());
                }
                return Err(RevokeError::Retirement(err));
            }
        }
    }
    let owner_receipt = receipt.clone().expect("claimed or resumed");
    maybe_crash(port, RevokeCrashPoint::AfterReceiptClaim)?;

    // Commit boundary: verify receipt + tombstone -> key revoke -> record delete -> WS 4401.
    let current_receipt = read_link_retirement(link_dir, &record.id)?;
    if current_receipt
        .as_ref()
        .is_none_or(|c| c.nonce != owner_receipt.nonce || c.link != owner_receipt.link)
    {
        if let Some(ref mut op) = active_op {
            settle_journal_failure(
                op,
                OperationState::Unknown,
                "receipt_changed",
                409,
                port.now_ms(),
            );
            let _ = merge_and_persist_operation(link_dir, op, port.now_ms());
        }
        return Err(RevokeError::LinkChanged);
    }

    let rev_commit = store_handle.load()?;
    let still_present = rev_commit.store.links.iter().find(|l| l.id == record.id);
    if let Some(active) = still_present
        && active != &record
    {
        if req.operation_id.is_none() || !cleanup_needed {
            port.restart_tunnel(&record.id);
        }
        if let Some(ref mut op) = active_op {
            let state = if cleanup_needed {
                OperationState::Unknown
            } else {
                OperationState::FailedClean
            };
            settle_journal_failure(op, state, "link_changed", 409, port.now_ms());
            let _ = merge_and_persist_operation(link_dir, op, port.now_ms());
        }
        return Err(RevokeError::LinkChanged);
    }

    if still_present.is_some()
        && let Some(ref ts) = needed_tombstone
        && !tombstones
            .load()?
            .store
            .tombstones
            .iter()
            .any(|t| t.link_id == record.id)
        && tombstones.record_tombstone(ts.clone())? == RecordTombstoneOutcome::Recorded
    {
        ts_guard.track(ts.clone());
    }

    if let Some(ref mut op) = active_op {
        op.push_effect(
            OperationEffect::KeyRevoked,
            EffectPhase::Intent,
            port.now_ms(),
        );
        merge_and_persist_operation(link_dir, op, port.now_ms())?;
    }

    let key_goes_with_record = still_present.is_some() && record.lease.is_some();
    if still_present.is_some() && !key_goes_with_record && !port.revoke_api_key(&record.api_key_id)
    {
        if let Some(ref mut op) = active_op {
            settle_journal_failure(
                op,
                OperationState::Unknown,
                "key_revoke_failed",
                500,
                port.now_ms(),
            );
            let _ = merge_and_persist_operation(link_dir, op, port.now_ms());
        }
        return Err(RevokeError::KeyRevokeFailed);
    }
    // Past this point the key is revoked (or record is about to be deleted): never reown!
    displaced_guard.leave_disowned();
    if !key_goes_with_record && let Some(ref mut op) = active_op {
        op.push_effect(
            OperationEffect::KeyRevoked,
            EffectPhase::Done,
            port.now_ms(),
        );
        merge_and_persist_operation(link_dir, op, port.now_ms())?;
    }
    maybe_crash(port, RevokeCrashPoint::AfterKeyRevoke)?;

    if let Some(ref mut op) = active_op {
        op.push_effect(
            OperationEffect::RecordRemoved,
            EffectPhase::Intent,
            port.now_ms(),
        );
        merge_and_persist_operation(link_dir, op, port.now_ms())?;
    }

    // Delete link record BEFORE closing WS 4401 so ephemeral leases cannot reconnect in the gap.
    if still_present.is_some() {
        let mut next_store = rev_commit.store;
        next_store.links.retain(|l| l.id != record.id);
        store_handle.compare_and_swap(rev_commit.revision, &next_store)?;
    }
    ts_guard.commit();
    maybe_crash(port, RevokeCrashPoint::AfterRecordDelete)?;

    // Close all active WebSockets for this link with 4401 strictly AFTER record deletion.
    port.close_link_websockets(
        &record.id,
        LINK_WS_REVOKED_CLOSE_CODE,
        LINK_WS_REVOKED_CLOSE_REASON,
    );
    maybe_crash(port, RevokeCrashPoint::AfterWsClose)?;

    if let Some(displaced_id) = displaced_owner.as_deref() {
        fence_displaced_owner_to_unknown(link_dir, displaced_id, port.now_ms())?;
    }

    if let Some(ref mut op) = active_op {
        if key_goes_with_record {
            op.push_effect(
                OperationEffect::KeyRevoked,
                EffectPhase::Done,
                port.now_ms(),
            );
        }
        op.push_effect(
            OperationEffect::RecordRemoved,
            EffectPhase::Done,
            port.now_ms(),
        );
        let done_ts = format_iso8601_utc_ms(port.now_ms());
        op.state = OperationState::Committed;
        op.finished_at = Some(done_ts.clone());
        op.updated_at = done_ts;
        merge_and_persist_operation(link_dir, op, port.now_ms())?;
    }

    let cleared = clear_link_retirement(link_dir, &owner_receipt, || {
        store_handle
            .load()
            .is_ok_and(|rev| !rev.store.links.iter().any(|l| l.id == record.id))
    })?;
    if !cleared {
        return Err(RevokeError::ReceiptConflict);
    }

    Ok(RevokeOutcome {
        link_id: record.id,
        replayed: false,
        ws_closed_code: Some(LINK_WS_REVOKED_CLOSE_CODE),
        purge_receipt,
    })
}

/// Ensures a revoked, expired-lease, tombstoned, or revoke-suspended device cannot resurrect.
/// Matches tombstones by `link_id` so newly enrolled links reusing an alias are not blocked.
pub fn is_revoked_device_blocked(
    link_id: &str,
    now_ms: i64,
    store_handle: &LinkStoreHandle,
    tombstones: &TombstoneStoreHandle,
    journal: &OperationsJournal,
) -> bool {
    if revoke_suspends_link(journal, link_id) {
        return true;
    }
    let Ok(ts_rev) = tombstones.load() else {
        return true;
    };
    if ts_rev.store.tombstones.iter().any(|t| t.link_id == link_id) {
        return true;
    }
    let Ok(store_rev) = store_handle.load() else {
        return true;
    };
    match store_rev.store.links.iter().find(|l| l.id == link_id) {
        None => true,
        Some(record) => record.is_lease_expired(now_ms),
    }
}

struct ResolvedTarget {
    record: LinkRecord,
    receipt: Option<LinkRetirement>,
    displaced_owner: Option<String>,
    newly_disowned: bool,
}

struct DisplacedOwnerGuard<'a> {
    link_dir: &'a Path,
    receipt: Option<LinkRetirement>,
    owner: Option<String>,
}

impl DisplacedOwnerGuard<'_> {
    fn leave_disowned(&mut self) {
        self.receipt = None;
        self.owner = None;
    }
}

impl Drop for DisplacedOwnerGuard<'_> {
    fn drop(&mut self) {
        if let (Some(rec), Some(owner)) = (&self.receipt, &self.owner) {
            let _ = reown_link_retirement(self.link_dir, rec, owner);
        }
    }
}

fn resolve_target_and_receipt<P: RevokePort>(
    link_dir: &Path,
    active_record: Option<LinkRecord>,
    existing_receipt: Option<LinkRetirement>,
    req: &RevokeRequest,
    port: &P,
) -> Result<ResolvedTarget, RevokeError> {
    let mode_matches =
        |r: &LinkRetirement| r.mode.unwrap_or(LinkRetirementMode::Force) == req.mode();
    match (active_record, existing_receipt) {
        (Some(rec), None) => Ok(ResolvedTarget {
            record: rec,
            receipt: None,
            displaced_owner: None,
            newly_disowned: false,
        }),
        (Some(rec), Some(existing)) => {
            if existing.link != rec {
                return Err(RevokeError::LinkChanged);
            }
            if existing.operation_id == req.operation_id {
                if !mode_matches(&existing) && !req.force {
                    return Err(RevokeError::ReceiptConflict);
                }
                let displaced = (req.force && req.operation_id.is_none())
                    .then(|| existing.former_owner.clone())
                    .flatten();
                return Ok(ResolvedTarget {
                    record: rec,
                    receipt: Some(existing),
                    displaced_owner: displaced,
                    newly_disowned: false,
                });
            }
            // Former owner may reown ONLY while record is listed, key is intact, and mode matches.
            if let Some(op_id) = req.operation_id.as_deref()
                && existing.former_owner.as_deref() == Some(op_id)
                && mode_matches(&existing)
                && port.key_intact(&rec)
                && reown_link_retirement(link_dir, &existing, op_id)?
            {
                let reowned = read_link_retirement(link_dir, &req.link_id)?
                    .ok_or(RevokeError::ReceiptConflict)?;
                return Ok(ResolvedTarget {
                    record: rec,
                    receipt: Some(reowned),
                    displaced_owner: None,
                    newly_disowned: false,
                });
            }
            if req.force && req.operation_id.is_none() && existing.operation_id.is_some() {
                let displaced = existing.operation_id.clone();
                let disowned = disown_link_retirement(link_dir, &existing)?
                    .ok_or(RevokeError::ReceiptConflict)?;
                return Ok(ResolvedTarget {
                    record: rec,
                    receipt: Some(disowned),
                    displaced_owner: displaced,
                    newly_disowned: true,
                });
            }
            Err(RevokeError::ReceiptConflict)
        }
        (None, Some(existing)) => {
            // Once the record is deleted, former_owner may NEVER reown; only the active owner or
            // plain --force may finish clearing the receipt.
            if existing.operation_id == req.operation_id {
                if !mode_matches(&existing) && !req.force {
                    return Err(RevokeError::ReceiptConflict);
                }
                let displaced = (req.force && req.operation_id.is_none())
                    .then(|| existing.former_owner.clone())
                    .flatten();
                return Ok(ResolvedTarget {
                    record: existing.link.clone(),
                    receipt: Some(existing),
                    displaced_owner: displaced,
                    newly_disowned: false,
                });
            }
            if req.force && req.operation_id.is_none() && existing.operation_id.is_some() {
                let displaced = existing.operation_id.clone();
                let disowned = disown_link_retirement(link_dir, &existing)?
                    .ok_or(RevokeError::ReceiptConflict)?;
                return Ok(ResolvedTarget {
                    record: disowned.link.clone(),
                    receipt: Some(disowned),
                    displaced_owner: displaced,
                    newly_disowned: true,
                });
            }
            Err(RevokeError::ReceiptConflict)
        }
        (None, None) => Err(RevokeError::LinkNotFound),
    }
}

fn cleanup_recorded_for_receipt(
    journal: &OperationsJournal,
    req_op_id: Option<&str>,
    receipt: Option<&LinkRetirement>,
) -> bool {
    if let Some(r) = receipt
        && r.mode == Some(LinkRetirementMode::Force)
    {
        return true;
    }
    let op_id = req_op_id.or_else(|| receipt.and_then(|r| r.operation_id.as_deref()));
    let Some(op_id) = op_id else {
        return false;
    };
    journal.operations.iter().any(|op| {
        op.operation_id == op_id
            && (op.has_effect(OperationEffect::RemoteCleanup, EffectPhase::Done)
                || op.receipt.as_ref().is_some_and(|pr| pr.purged))
    })
}

fn run_cleanup_phase<P: RevokePort>(
    link_dir: &Path,
    active_op: Option<&mut LinkOperation>,
    record: &LinkRecord,
    req: &RevokeRequest,
    port: &mut P,
) -> Result<Option<PurgeReceipt>, RevokeError> {
    match port.run_remote_cleanup(record, req.purge) {
        RemoteCleanupOutcome::Succeeded { purged } => {
            let pr = (req.purge && purged).then(|| PurgeReceipt {
                purged: true,
                link_id: record.id.clone(),
            });
            if let Some(op) = active_op {
                op.push_effect(
                    OperationEffect::RemoteCleanup,
                    EffectPhase::Done,
                    port.now_ms(),
                );
                op.receipt = pr.clone();
                merge_and_persist_operation(link_dir, op, port.now_ms())?;
            }
            Ok(pr)
        }
        RemoteCleanupOutcome::FailedUntouched { code } => {
            port.restart_tunnel(&record.id);
            if let Some(op) = active_op {
                settle_journal_failure(op, OperationState::FailedClean, &code, 502, port.now_ms());
                merge_and_persist_operation(link_dir, op, port.now_ms())?;
            }
            Err(RevokeError::RemoteCleanupFailed {
                code,
                tunnel_restored: true,
            })
        }
        RemoteCleanupOutcome::FailedAttempted { code } => {
            let tunnel_restored = req.operation_id.is_none();
            if tunnel_restored {
                port.restart_tunnel(&record.id);
            }
            if let Some(op) = active_op {
                settle_journal_failure(op, OperationState::Unknown, &code, 502, port.now_ms());
                merge_and_persist_operation(link_dir, op, port.now_ms())?;
            }
            Err(RevokeError::RemoteCleanupFailed {
                code,
                tunnel_restored,
            })
        }
    }
}

fn maybe_crash<P: RevokePort>(port: &P, point: RevokeCrashPoint) -> Result<(), RevokeError> {
    if port.crash_point() == Some(point) {
        Err(RevokeError::SimulatedCrash(point))
    } else {
        Ok(())
    }
}
