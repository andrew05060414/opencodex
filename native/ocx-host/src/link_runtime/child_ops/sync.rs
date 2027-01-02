use super::super::store::{LinkChildKind, LinkRecord, RemotePlatform};
use super::plan_parse::{SshOutput, SshTransportError};
pub use super::sync_classify::{
    SyncVerdict, classify_sync_result, pinned_sync_ran_nothing, sync_outcome,
};
use super::{
    ChildItemState, ChildReason, ChildRestart, ChildRestartOutcome, ChildTrigger, ItemOutcome,
    LinkWireState, RestartReport, SyncState,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedSyncRun {
    pub verdict: SyncVerdict,
    pub not_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartWithheld {
    Platform,
    OcxChild,
    SyncFailed,
    ActivityUnknown,
    LinkActive,
    SecondNotRun,
    ChildBusy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncThenRestartResult {
    pub sync: SyncVerdict,
    pub restart: Option<RestartReport>,
    pub restart_unknown: bool,
    pub withheld: Option<RestartWithheld>,
    pub second_reason: Option<ChildReason>,
}

/// Two-step sync-then-restart: syncs plain first, re-reads live activity immediately before
/// dispatching the restart, and returns `restart_unknown` on uncertain second-step failures.
pub fn sync_then_restart<F, A>(
    requested: ChildRestart,
    platform: RemotePlatform,
    child_kind: Option<LinkChildKind>,
    mut run_pinned: F,
    mut read_activity: A,
) -> SyncThenRestartResult
where
    F: FnMut(ChildRestart) -> PinnedSyncRun,
    A: FnMut() -> Option<usize>,
{
    let first = run_pinned(ChildRestart::None).verdict;
    if requested == ChildRestart::None {
        return SyncThenRestartResult {
            sync: first,
            restart: None,
            restart_unknown: false,
            withheld: None,
            second_reason: None,
        };
    }
    let withheld_result = |outcome: ChildRestartOutcome,
                           reason: RestartWithheld,
                           second_reason: Option<ChildReason>| {
        SyncThenRestartResult {
            sync: first.clone(),
            restart: Some(RestartReport { requested, outcome }),
            restart_unknown: false,
            withheld: Some(reason),
            second_reason,
        }
    };
    if platform != RemotePlatform::Posix {
        return withheld_result(
            ChildRestartOutcome::Unsupported,
            RestartWithheld::Platform,
            None,
        );
    }
    if child_kind == Some(LinkChildKind::Ephemeral) {
        return withheld_result(
            ChildRestartOutcome::Unsupported,
            RestartWithheld::OcxChild,
            None,
        );
    }
    if first.state != SyncState::Synced {
        return withheld_result(
            ChildRestartOutcome::NotRun,
            RestartWithheld::SyncFailed,
            None,
        );
    }

    match read_activity() {
        None => {
            return withheld_result(
                ChildRestartOutcome::Skipped,
                RestartWithheld::ActivityUnknown,
                None,
            );
        }
        Some(in_flight) if in_flight > 0 => {
            return withheld_result(
                ChildRestartOutcome::Skipped,
                RestartWithheld::LinkActive,
                None,
            );
        }
        Some(_) => {}
    }

    let second = run_pinned(requested);
    if second.verdict.executable_is_ocx_child {
        return withheld_result(
            ChildRestartOutcome::Unsupported,
            RestartWithheld::OcxChild,
            None,
        );
    }
    if second.verdict.state == SyncState::Synced && second.verdict.restart_withheld {
        return withheld_result(
            ChildRestartOutcome::Skipped,
            RestartWithheld::ChildBusy,
            None,
        );
    }
    if second.verdict.state == SyncState::Synced {
        return SyncThenRestartResult {
            sync: first,
            restart: Some(RestartReport {
                requested,
                outcome: ChildRestartOutcome::Requested,
            }),
            restart_unknown: false,
            withheld: None,
            second_reason: None,
        };
    }
    if second.not_run {
        return withheld_result(
            ChildRestartOutcome::NotRun,
            RestartWithheld::SecondNotRun,
            second.verdict.reason,
        );
    }
    SyncThenRestartResult {
        sync: second.verdict,
        restart: Some(RestartReport {
            requested,
            outcome: ChildRestartOutcome::Requested,
        }),
        restart_unknown: true,
        withheld: None,
        second_reason: None,
    }
}

pub trait SyncAndRestartPort {
    fn wire_state(&self, link_id: &str) -> Option<LinkWireState>;
    /// `None` means activity is unknown (fails closed as busy).
    fn activity(&self, link_id: &str) -> Option<(bool, usize)>;
    fn auto_sync_allowed(&self, link_id: &str) -> bool;
    fn catalog_etag(&self) -> Option<String>;
    fn record_synced_etag(&mut self, link_id: &str, etag: &str);
    fn detect_platform(&mut self, record: &LinkRecord)
    -> Result<RemotePlatform, SshTransportError>;
    fn run_pinned_sync(
        &mut self,
        record: &LinkRecord,
        platform: RemotePlatform,
        restart: ChildRestart,
    ) -> Result<SshOutput, SshTransportError>;
}

fn check_wire_reachable<P: SyncAndRestartPort>(
    record: &LinkRecord,
    port: &P,
) -> Option<ItemOutcome> {
    let reason = match port.wire_state(&record.id) {
        None => ChildReason::LinkNotInRuntime,
        Some(LinkWireState::Connected) => return None,
        Some(LinkWireState::Disconnected) => ChildReason::TunnelDisconnected,
        Some(LinkWireState::Connecting) => ChildReason::TunnelConnecting,
        Some(LinkWireState::Reconnecting) => ChildReason::TunnelReconnecting,
        Some(LinkWireState::Failed) => ChildReason::TunnelFailed,
    };
    Some(ItemOutcome::simple(ChildItemState::Offline, Some(reason)))
}

fn resolve_platform<P: SyncAndRestartPort>(
    record: &LinkRecord,
    port: &mut P,
) -> Result<RemotePlatform, (ChildItemState, ChildReason)> {
    if let Some(p) = record.remote_platform {
        return Ok(p);
    }
    port.detect_platform(record).map_err(|err| {
        if err == SshTransportError::Timeout {
            (ChildItemState::Offline, ChildReason::SshTimeout)
        } else {
            (ChildItemState::Failed, ChildReason::PlatformProbeFailed)
        }
    })
}

fn execute_pinned_sync<P: SyncAndRestartPort>(
    record: &LinkRecord,
    platform: RemotePlatform,
    restart: ChildRestart,
    port: &mut P,
) -> PinnedSyncRun {
    let etag = port.catalog_etag();
    match port.run_pinned_sync(record, platform, restart) {
        Ok(output) => {
            let verdict = classify_sync_result(&output, restart != ChildRestart::None);
            if verdict.state == SyncState::Synced
                && let Some(tag) = etag.as_deref()
            {
                port.record_synced_etag(&record.id, tag);
            }
            let not_run = pinned_sync_ran_nothing(&verdict, &output);
            PinnedSyncRun { verdict, not_run }
        }
        Err(SshTransportError::Timeout) => PinnedSyncRun {
            verdict: SyncVerdict {
                state: SyncState::TimedOut,
                reason: Some(ChildReason::DeadlineExceeded),
                executable_is_ocx_child: false,
                restart_withheld: false,
            },
            not_run: false,
        },
        Err(SshTransportError::ArgumentInvalid) => PinnedSyncRun {
            verdict: SyncVerdict {
                state: SyncState::Failed,
                reason: Some(ChildReason::SshArgumentInvalid),
                executable_is_ocx_child: false,
                restart_withheld: false,
            },
            not_run: true,
        },
        Err(SshTransportError::WindowsCommandTooLong) => PinnedSyncRun {
            verdict: SyncVerdict {
                state: SyncState::Failed,
                reason: Some(ChildReason::WindowsCommandTooLong),
                executable_is_ocx_child: false,
                restart_withheld: false,
            },
            not_run: true,
        },
        Err(err) => PinnedSyncRun {
            verdict: SyncVerdict {
                state: SyncState::Failed,
                reason: Some(ChildReason::SshRunnerFailed),
                executable_is_ocx_child: false,
                restart_withheld: false,
            },
            not_run: err == SshTransportError::Spawn,
        },
    }
}

fn run_sync_then_restart_with_port<P: SyncAndRestartPort, A>(
    record: &LinkRecord,
    platform: RemotePlatform,
    requested: ChildRestart,
    port: &mut P,
    mut read_activity: A,
) -> SyncThenRestartResult
where
    A: FnMut(&P) -> Option<usize>,
{
    let first = execute_pinned_sync(record, platform, ChildRestart::None, port).verdict;
    if requested == ChildRestart::None {
        return SyncThenRestartResult {
            sync: first,
            restart: None,
            restart_unknown: false,
            withheld: None,
            second_reason: None,
        };
    }
    let withheld_result =
        |outcome: ChildRestartOutcome, reason: RestartWithheld, err_reason: Option<ChildReason>| {
            SyncThenRestartResult {
                sync: first.clone(),
                restart: Some(RestartReport { requested, outcome }),
                restart_unknown: false,
                withheld: Some(reason),
                second_reason: err_reason,
            }
        };
    if platform != RemotePlatform::Posix {
        return withheld_result(
            ChildRestartOutcome::Unsupported,
            RestartWithheld::Platform,
            None,
        );
    }
    if record.child_kind == Some(LinkChildKind::Ephemeral) {
        return withheld_result(
            ChildRestartOutcome::Unsupported,
            RestartWithheld::OcxChild,
            None,
        );
    }
    if first.state != SyncState::Synced {
        return withheld_result(
            ChildRestartOutcome::NotRun,
            RestartWithheld::SyncFailed,
            None,
        );
    }
    match read_activity(port) {
        None => {
            return withheld_result(
                ChildRestartOutcome::Skipped,
                RestartWithheld::ActivityUnknown,
                None,
            );
        }
        Some(in_flight) if in_flight > 0 => {
            return withheld_result(
                ChildRestartOutcome::Skipped,
                RestartWithheld::LinkActive,
                None,
            );
        }
        Some(_) => {}
    }
    let second = execute_pinned_sync(record, platform, requested, port);
    if second.verdict.executable_is_ocx_child {
        return withheld_result(
            ChildRestartOutcome::Unsupported,
            RestartWithheld::OcxChild,
            None,
        );
    }
    if second.verdict.state == SyncState::Synced && second.verdict.restart_withheld {
        return withheld_result(
            ChildRestartOutcome::Skipped,
            RestartWithheld::ChildBusy,
            None,
        );
    }
    if second.verdict.state == SyncState::Synced {
        return SyncThenRestartResult {
            sync: first,
            restart: Some(RestartReport {
                requested,
                outcome: ChildRestartOutcome::Requested,
            }),
            restart_unknown: false,
            withheld: None,
            second_reason: None,
        };
    }
    if second.not_run {
        return withheld_result(
            ChildRestartOutcome::NotRun,
            RestartWithheld::SecondNotRun,
            second.verdict.reason,
        );
    }
    SyncThenRestartResult {
        sync: second.verdict,
        restart: Some(RestartReport {
            requested,
            outcome: ChildRestartOutcome::Requested,
        }),
        restart_unknown: true,
        withheld: None,
        second_reason: None,
    }
}

pub fn run_sync_item<P: SyncAndRestartPort>(
    record: &LinkRecord,
    trigger: ChildTrigger,
    restart: ChildRestart,
    ignore_activity: bool,
    port: &mut P,
) -> ItemOutcome {
    if trigger == ChildTrigger::Auto && !port.auto_sync_allowed(&record.id) {
        return ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::LinkActive));
    }
    let idle_gate = (trigger == ChildTrigger::Auto && restart != ChildRestart::None)
        .then(|| port.activity(&record.id).is_some_and(|(idle, _)| idle));
    if let Some(offline) = check_wire_reachable(record, port) {
        return offline;
    }
    let platform = match resolve_platform(record, port) {
        Ok(p) => p,
        Err((state, reason)) => return ItemOutcome::simple(state, Some(reason)),
    };
    let manual_ignore =
        restart != ChildRestart::None && ignore_activity && trigger == ChildTrigger::Manual;
    let res = run_sync_then_restart_with_port(record, platform, restart, port, |p| {
        if manual_ignore {
            return Some(0);
        }
        let (idle_now, in_flight) = p.activity(&record.id)?;
        match idle_gate {
            Some(idle_at_start) if !idle_at_start || !idle_now => Some(in_flight.max(1)),
            _ => Some(in_flight),
        }
    });
    if res.restart_unknown {
        let mut out = ItemOutcome::simple(
            ChildItemState::Uncertain,
            Some(ChildReason::RestartResultUnknown),
        );
        out.sync = Some(res.sync.to_report());
        out.restart = res.restart;
        return out;
    }
    let mut out = sync_outcome(&res.sync);
    out.restart = res.restart;
    if out
        .restart
        .as_ref()
        .is_some_and(|r| r.outcome == ChildRestartOutcome::Skipped)
        && out.state == ChildItemState::Succeeded
    {
        out.reason = Some(if res.withheld == Some(RestartWithheld::ChildBusy) {
            ChildReason::RestartSkippedChildBusy
        } else {
            ChildReason::RestartSkippedLinkActive
        });
    }
    out
}

pub fn run_restart_codex_item<P: SyncAndRestartPort>(
    record: &LinkRecord,
    trigger: ChildTrigger,
    restart: ChildRestart,
    ignore_activity: bool,
    port: &mut P,
) -> ItemOutcome {
    let requested = if restart == ChildRestart::Codex {
        ChildRestart::Codex
    } else {
        ChildRestart::AppServer
    };
    let unsupported = |reason: ChildReason| {
        let mut out = ItemOutcome::simple(ChildItemState::Unsupported, Some(reason));
        out.restart = Some(RestartReport {
            requested,
            outcome: ChildRestartOutcome::Unsupported,
        });
        out
    };
    if record.remote_platform == Some(RemotePlatform::Windows) {
        return unsupported(ChildReason::WindowsRestart);
    }
    if let Some(offline) = check_wire_reachable(record, port) {
        return offline;
    }
    let platform = match resolve_platform(record, port) {
        Ok(p) => p,
        Err((state, reason)) => return ItemOutcome::simple(state, Some(reason)),
    };
    if platform == RemotePlatform::Windows {
        return unsupported(ChildReason::WindowsRestart);
    }
    if record.child_kind == Some(LinkChildKind::Ephemeral) {
        let run = execute_pinned_sync(record, platform, ChildRestart::None, port);
        let mut out = sync_outcome(&run.verdict);
        return if out.state == ChildItemState::Succeeded {
            let mut u = unsupported(ChildReason::EphemeralRestart);
            u.sync = Some(run.verdict.to_report());
            u
        } else {
            out.restart = Some(RestartReport {
                requested,
                outcome: ChildRestartOutcome::NotRun,
            });
            out
        };
    }

    let manual_ignore = ignore_activity && trigger == ChildTrigger::Manual;
    if !manual_ignore
        && port
            .activity(&record.id)
            .is_none_or(|(_, in_flight)| in_flight > 0)
    {
        let mut out = ItemOutcome::simple(
            ChildItemState::Busy,
            Some(ChildReason::RestartSkippedLinkActive),
        );
        out.restart = Some(RestartReport {
            requested,
            outcome: ChildRestartOutcome::Skipped,
        });
        return out;
    }

    let res = run_sync_then_restart_with_port(record, platform, requested, port, |p| {
        if manual_ignore {
            return Some(0);
        }
        p.activity(&record.id).map(|(_, in_flight)| in_flight)
    });
    if res.restart_unknown {
        let mut out = ItemOutcome::simple(
            ChildItemState::Uncertain,
            Some(ChildReason::RestartResultUnknown),
        );
        out.sync = Some(res.sync.to_report());
        out.restart = res.restart;
        return out;
    }
    if res
        .restart
        .as_ref()
        .is_some_and(|r| r.outcome == ChildRestartOutcome::Unsupported)
    {
        let mut out = sync_outcome(&res.sync);
        return if out.state == ChildItemState::Succeeded {
            let mut u = unsupported(ChildReason::EphemeralRestart);
            u.sync = Some(res.sync.to_report());
            u
        } else {
            out.restart = Some(RestartReport {
                requested,
                outcome: ChildRestartOutcome::NotRun,
            });
            out
        };
    }
    if res
        .restart
        .as_ref()
        .is_some_and(|r| r.outcome == ChildRestartOutcome::Skipped)
    {
        let reason = if res.withheld == Some(RestartWithheld::ChildBusy) {
            ChildReason::RestartSkippedChildBusy
        } else {
            ChildReason::RestartSkippedLinkActive
        };
        let mut out = ItemOutcome::simple(ChildItemState::Busy, Some(reason));
        out.sync = Some(res.sync.to_report());
        out.restart = res.restart;
        return out;
    }
    if res.withheld == Some(RestartWithheld::SecondNotRun) {
        let mut out = ItemOutcome::simple(
            ChildItemState::Failed,
            res.second_reason.or(Some(ChildReason::SshRunnerFailed)),
        );
        out.sync = Some(res.sync.to_report());
        out.restart = res.restart;
        return out;
    }
    let mut out = sync_outcome(&res.sync);
    out.restart = res.restart;
    out
}
