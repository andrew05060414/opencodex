use serde_json::Value;

use super::super::store::{LinkChildKind, LinkRecord, RemotePlatform};
use super::super::validation::{StrictSemver, is_valid_ssh_alias};
use super::desktop_update::{DesktopApplyVerdict, classify_desktop_apply};
use super::observe::{ObserveOutcome, ObserveProbe};
pub use super::plan_parse::UPDATE_OUTPUT_MAX_BYTES;
use super::plan_parse::{
    GatedFraming, GatedRefusal, PlanClassification, PlanInstaller, SshOutput, SshTransportError,
    read_gated_framing, read_single_line_json_object,
};
use super::replant::forget_recorded_build;
use super::sync_classify::{SyncVerdict, sync_outcome};
use super::{
    ChildItemState, ChildReason, ChildTrigger, ItemOutcome, LinkWireState, PendingUpdateRecovery,
    SyncState, UpdateRoute, check_link_wire_offline, format_iso8601_utc_ms,
};

pub const UPDATE_RESULT_SCHEMA: &str = "ocx.update.result/1";
pub const UNCERTAIN_RECOVERY_WINDOW_MS: i64 = 3_600_000;
const APPLY_NOT_AFTER_MS: i64 = 120_000;
const APPLY_MIN_REMAINING_MS: i64 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildUpdateResultDoc {
    pub applied: bool,
    pub from_version: String,
    pub to_version: Option<String>,
    pub installer: PlanInstaller,
    pub restarted: bool,
    pub healthy: bool,
    pub rolled_back: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateApplyVerdict {
    pub state: ChildItemState,
    pub reason: Option<ChildReason>,
    pub from_version: Option<String>,
    pub to_version: Option<String>,
    pub suppress_target: bool,
    pub reobserve: bool,
}

pub fn parse_child_update_result(payload: &str) -> Result<ChildUpdateResultDoc, ChildReason> {
    const REQUIRED: &[&str] = &[
        "schema",
        "applied",
        "fromVersion",
        "toVersion",
        "installer",
        "restarted",
        "healthy",
        "rolledBack",
    ];
    let map = read_single_line_json_object(payload, UPDATE_RESULT_SCHEMA)?;
    let expected = REQUIRED.len() + usize::from(map.contains_key("error"));
    if map.len() != expected || !REQUIRED.iter().all(|k| map.contains_key(*k)) {
        return Err(ChildReason::ContractOutputInvalid);
    }
    let from_version = map
        .get("fromVersion")
        .and_then(Value::as_str)
        .filter(|v| *v == "unknown" || StrictSemver::parse(v).is_some())
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let to_version = match map.get("toVersion") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if StrictSemver::parse(s).is_some() => Some(s.clone()),
        _ => return Err(ChildReason::ContractOutputInvalid),
    };
    let installer = map
        .get("installer")
        .and_then(Value::as_str)
        .and_then(PlanInstaller::parse)
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let req_bool = |k: &str| {
        map.get(k)
            .and_then(Value::as_bool)
            .ok_or(ChildReason::ContractOutputInvalid)
    };
    let applied = req_bool("applied")?;
    let restarted = req_bool("restarted")?;
    let healthy = req_bool("healthy")?;
    let rolled_back = req_bool("rolledBack")?;
    let error = match map.get("error") {
        None => None,
        Some(Value::String(s)) if is_error_token(s) => Some(s.clone()),
        _ => return Err(ChildReason::ContractOutputInvalid),
    };
    Ok(ChildUpdateResultDoc {
        applied,
        from_version: from_version.to_owned(),
        to_version,
        installer,
        restarted,
        healthy,
        rolled_back,
        error,
    })
}

fn is_error_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn map_closed_result_error(token: &str) -> ChildReason {
    match token {
        "update-in-flight" => ChildReason::UpdateInFlight,
        "deadline-passed" => ChildReason::DeadlinePassed,
        "downgrade-refused" => ChildReason::DowngradeRefused,
        "target-mismatch" => ChildReason::TargetMismatch,
        "plan-unavailable" => ChildReason::PlanUnavailable,
        "plan-changed" => ChildReason::PlanChanged,
        "sync-in-progress" => ChildReason::SyncInProgress,
        "overrun" => ChildReason::Overrun,
        "runtime-unverified" => ChildReason::RuntimeUnverified,
        "state-restore-failed" => ChildReason::StateRestoreFailed,
        "installer-termination-unconfirmed" => ChildReason::InstallerTerminationUnconfirmed,
        "desktop-app-owned" => ChildReason::DesktopAppOwned,
        "source-checkout" => ChildReason::SourceCheckout,
        "mise-managed" => ChildReason::MiseManaged,
        "installer-unknown" => ChildReason::InstallerUnknown,
        "serving-install-unknown" => ChildReason::ServingInstallUnknown,
        "cli-not-serving-install" => ChildReason::CliNotServingInstall,
        "runtime-ownership-refused" => ChildReason::RuntimeOwnershipRefused,
        "target-unresolved" => ChildReason::TargetUnresolved,
        "rolled-back" => ChildReason::RolledBack,
        "outcome-unverified" => ChildReason::OutcomeUnverified,
        "launcher-node-missing" => ChildReason::LauncherNodeMissing,
        _ => ChildReason::ContractOutputInvalid,
    }
}

fn is_valid_plan_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    (16..=128).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// Maps orchestrated CLI apply exit codes `{0, 10, 11, 12, 64}` and any unexpected exit to closed
/// verdicts. Unexpected exits and code 12 are always `Uncertain` (reobserve, never blind retry).
pub fn map_update_apply_exit(code: i32, payload: &str) -> UpdateApplyVerdict {
    let parsed = parse_child_update_result(payload).ok();
    let verdict = |state: ChildItemState,
                   reason: Option<ChildReason>,
                   suppress_target: bool,
                   reobserve: bool| UpdateApplyVerdict {
        state,
        reason,
        from_version: None,
        to_version: None,
        suppress_target,
        reobserve,
    };

    match code {
        0 => match parsed {
            Some(res) if res.applied && res.healthy => UpdateApplyVerdict {
                state: ChildItemState::Succeeded,
                reason: None,
                from_version: Some(res.from_version),
                to_version: res.to_version,
                suppress_target: false,
                reobserve: false,
            },
            Some(res) if !res.applied && res.error.is_none() => UpdateApplyVerdict {
                state: ChildItemState::UpToDate,
                reason: None,
                from_version: Some(res.from_version),
                to_version: res.to_version,
                suppress_target: false,
                reobserve: false,
            },
            _ => verdict(
                ChildItemState::Uncertain,
                Some(ChildReason::ContractOutputInvalid),
                false,
                true,
            ),
        },
        10 => match parsed {
            None => verdict(
                ChildItemState::Refused,
                Some(ChildReason::ContractOutputInvalid),
                false,
                false,
            ),
            Some(res) if res.error.as_deref() == Some("update-in-flight") => verdict(
                ChildItemState::Busy,
                Some(ChildReason::UpdateInFlight),
                false,
                false,
            ),
            Some(res) => verdict(
                ChildItemState::Refused,
                Some(
                    res.error
                        .as_deref()
                        .map_or(ChildReason::ContractOutputInvalid, map_closed_result_error),
                ),
                false,
                false,
            ),
        },
        11 => {
            let reason = if parsed.as_ref().is_some_and(|r| r.rolled_back) {
                ChildReason::RolledBack
            } else {
                ChildReason::UpdateFailed
            };
            verdict(ChildItemState::Failed, Some(reason), true, false)
        }
        12 => {
            let reason = parsed
                .as_ref()
                .and_then(|r| r.error.as_deref())
                .map_or(ChildReason::OutcomeUnverified, map_closed_result_error);
            verdict(ChildItemState::Uncertain, Some(reason), false, true)
        }
        64 => verdict(
            ChildItemState::Refused,
            Some(ChildReason::ContractUsage),
            false,
            false,
        ),
        _ => verdict(
            ChildItemState::Uncertain,
            Some(ChildReason::UnexpectedExit),
            false,
            true,
        ),
    }
}

pub fn classify_update_apply(output: &SshOutput) -> UpdateApplyVerdict {
    let simple = |state: ChildItemState, reason: ChildReason, reobserve: bool| UpdateApplyVerdict {
        state,
        reason: Some(reason),
        from_version: None,
        to_version: None,
        suppress_target: false,
        reobserve,
    };
    match read_gated_framing(output) {
        GatedFraming::Transport(ChildReason::SshFailed) => {
            simple(ChildItemState::Uncertain, ChildReason::SshFailed, true)
        }
        GatedFraming::Transport(reason) => simple(ChildItemState::Failed, reason, false),
        GatedFraming::Refused(GatedRefusal::ChildOcxEphemeral) => {
            simple(ChildItemState::Unsupported, ChildReason::Ephemeral, false)
        }
        GatedFraming::Refused(GatedRefusal::ChildNodeUnavailable) => simple(
            ChildItemState::OwnerAction,
            ChildReason::LauncherNodeMissing,
            false,
        ),
        GatedFraming::Refused(other) => simple(
            ChildItemState::OwnerAction,
            if other == GatedRefusal::ChildGateFailed {
                ChildReason::ChildGateFailed
            } else {
                ChildReason::LegacyOcx
            },
            false,
        ),
        GatedFraming::Invalid => simple(
            ChildItemState::Uncertain,
            ChildReason::ChildOutputInvalid,
            true,
        ),
        GatedFraming::Ran { code, payload, .. } => map_update_apply_exit(code, &payload),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySshRequest<'a> {
    pub desktop: bool,
    pub via_launcher: bool,
    pub target_version: &'a str,
    /// `None` when the validated base64url `planToken` begins with `'-'` (omits `--expect-plan`).
    pub plan_token: Option<&'a str>,
    pub not_after_ms: i64,
    pub timeout_ms: u64,
}

pub trait FullUpdatePort {
    fn now_ms(&self) -> i64;
    fn home_version(&self) -> &str;
    fn wire_state(&self, _link_id: &str) -> Option<LinkWireState> {
        Some(LinkWireState::Connected)
    }
    fn detect_platform(
        &mut self,
        record: &LinkRecord,
    ) -> Result<RemotePlatform, SshTransportError> {
        Ok(record.remote_platform.unwrap_or(RemotePlatform::Posix))
    }
    fn is_idle(&self, link_id: &str) -> bool;
    fn suppressed_target(&self, link_id: &str) -> Option<String>;
    fn set_suppressed_target(&mut self, link_id: &str, target: Option<&str>);
    fn record_pending_recovery(&mut self, link_id: &str, recovery: PendingUpdateRecovery);
    fn record_installed_version(&mut self, link_id: &str, version: &str);
    fn forget_build(&mut self, link_id: &str) -> bool;
    fn observe_fresh(&mut self, record: &LinkRecord) -> Option<ObserveOutcome>;
    fn run_identity_sync(&mut self, record: &LinkRecord, platform: RemotePlatform) -> SyncVerdict;
    fn run_apply_ssh(
        &mut self,
        record: &LinkRecord,
        req: &ApplySshRequest<'_>,
    ) -> Result<SshOutput, SshTransportError>;
    fn run_post_update_sync(&mut self, record: &LinkRecord) -> SyncVerdict;
    fn wait_post_update_retry(&mut self, _wait_ms: u64) {}
}

/// Orchestrates a full-install CLI or Desktop update enforcing wire/ephemeral/Windows manual-only
/// gates, pre-apply argument validation & `forget_build`, mid-flight SSH disconnect -> `Uncertain`,
/// verified-only `installed_version` recording, and post-update resync.
pub fn run_full_install_update<P: FullUpdatePort>(
    record: &LinkRecord,
    trigger: ChildTrigger,
    port: &mut P,
) -> ItemOutcome {
    if record.child_kind == Some(LinkChildKind::Ephemeral) {
        return ItemOutcome::simple(ChildItemState::Unsupported, Some(ChildReason::Ephemeral));
    }
    if let Some(offline) = check_link_wire_offline(port.wire_state(&record.id)) {
        return offline;
    }
    let platform = match record.remote_platform {
        Some(p) => p,
        None => match port.detect_platform(record) {
            Ok(p) => p,
            Err(SshTransportError::Timeout) => {
                return ItemOutcome::simple(ChildItemState::Offline, Some(ChildReason::SshTimeout));
            }
            Err(_) => {
                return ItemOutcome::simple(
                    ChildItemState::Failed,
                    Some(ChildReason::PlatformProbeFailed),
                );
            }
        },
    };
    if trigger == ChildTrigger::Auto && platform == RemotePlatform::Windows {
        return ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::WindowsManualOnly),
        );
    }
    let identity = port.run_identity_sync(record, platform);
    if identity.state != SyncState::Synced {
        return sync_outcome(&identity);
    }
    let Some(observed) = port.observe_fresh(record) else {
        return ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::RecordNotCleared));
    };
    if observed.state != ChildItemState::Succeeded {
        return ItemOutcome::simple(observed.state, observed.reason);
    }
    let Some(probe) = observed.probe else {
        return ItemOutcome::simple(ChildItemState::Unsupported, Some(ChildReason::Ephemeral));
    };
    if trigger == ChildTrigger::Auto && probe.platform == RemotePlatform::Windows {
        return ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::WindowsManualOnly),
        );
    }

    let plan = &probe.classification;
    let target = port.home_version().to_owned();
    let mut out = match plan.update_route {
        UpdateRoute::None => {
            if plan.update_reason == Some(ChildReason::UpToDate) {
                let mut o = ItemOutcome::simple(ChildItemState::UpToDate, None);
                o.from_version = plan.installed_version.clone();
                o.to_version = plan.installed_version.clone();
                return o;
            }
            ItemOutcome::simple(
                ChildItemState::Refused,
                Some(plan.update_reason.unwrap_or(ChildReason::PlanUnavailable)),
            )
        }
        UpdateRoute::OwnerAction | UpdateRoute::Replant => {
            ItemOutcome::simple(ChildItemState::OwnerAction, plan.update_reason)
        }
        UpdateRoute::Orchestrated | UpdateRoute::DesktopRequest => {
            if plan.update_in_flight {
                ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::UpdateInFlight))
            } else {
                return apply_verified_plan(record, trigger, &target, plan, &probe, port);
            }
        }
    };
    out.from_version = plan.installed_version.clone();
    out.to_version = Some(target);
    out
}

fn apply_verified_plan<P: FullUpdatePort>(
    record: &LinkRecord,
    trigger: ChildTrigger,
    target: &str,
    plan: &PlanClassification,
    probe: &ObserveProbe,
    port: &mut P,
) -> ItemOutcome {
    let from_version = plan.installed_version.clone();
    let with_versions = |mut o: ItemOutcome| {
        o.from_version = from_version.clone();
        o.to_version = Some(target.to_owned());
        o
    };

    let suppressed = port.suppressed_target(&record.id);
    if trigger == ChildTrigger::Auto {
        if suppressed.as_deref() == Some(target) {
            return with_versions(ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::TargetFailedBefore),
            ));
        }
        if !port.is_idle(&record.id) {
            return with_versions(ItemOutcome::simple(
                ChildItemState::Busy,
                Some(ChildReason::LinkActive),
            ));
        }
    } else if suppressed.is_some() {
        port.set_suppressed_target(&record.id, None);
    }

    let desktop = plan.update_route == UpdateRoute::DesktopRequest;
    if desktop && probe.platform == RemotePlatform::Windows {
        return with_versions(ItemOutcome::simple(
            ChildItemState::OwnerAction,
            Some(ChildReason::DesktopApp),
        ));
    }
    if probe.platform == RemotePlatform::Windows {
        return with_versions(ItemOutcome::simple(
            ChildItemState::Unsupported,
            Some(ChildReason::WindowsApply),
        ));
    }

    let now_ms = port.now_ms();
    let remaining = APPLY_NOT_AFTER_MS.saturating_sub(now_ms.saturating_sub(probe.started_at_ms));
    if !desktop && remaining < APPLY_MIN_REMAINING_MS {
        return with_versions(ItemOutcome::simple(
            ChildItemState::Busy,
            Some(ChildReason::PlanExpired),
        ));
    }
    let not_after = match probe.child_now_ms {
        Some(child_now) => child_now.saturating_add(APPLY_NOT_AFTER_MS),
        None => now_ms.saturating_add(remaining),
    };
    let Some(plan_token) = plan.plan_token.as_deref() else {
        return with_versions(ItemOutcome::simple(
            ChildItemState::Failed,
            Some(ChildReason::SshArgumentInvalid),
        ));
    };
    if StrictSemver::parse(target).is_none()
        || !is_valid_plan_token(plan_token)
        || not_after <= 0
        || !is_valid_ssh_alias(&record.alias)
    {
        return with_versions(ItemOutcome::simple(
            ChildItemState::Failed,
            Some(ChildReason::SshArgumentInvalid),
        ));
    }

    if !forget_recorded_build(|| port.forget_build(&record.id)) {
        return with_versions(ItemOutcome::simple(
            ChildItemState::Busy,
            Some(ChildReason::RecordNotCleared),
        ));
    }

    let apply_req = ApplySshRequest {
        desktop,
        via_launcher: matches!(
            plan.install_kind,
            super::InstallKind::Npm | super::InstallKind::Pnpm
        ),
        target_version: target,
        plan_token: (!plan_token.starts_with('-')).then_some(plan_token),
        not_after_ms: not_after,
        timeout_ms: plan.mutation_bound_ms.clamp(60_000, 3_600_000),
    };
    let ssh_out = match port.run_apply_ssh(record, &apply_req) {
        Ok(out) => out,
        Err(SshTransportError::Spawn) => {
            return with_versions(ItemOutcome::simple(
                ChildItemState::Failed,
                Some(ChildReason::SshSpawnFailed),
            ));
        }
        Err(err) => {
            let at = port.now_ms();
            port.record_pending_recovery(
                &record.id,
                PendingUpdateRecovery {
                    target: target.to_owned(),
                    since: format_iso8601_utc_ms(at),
                    until: format_iso8601_utc_ms(at.saturating_add(UNCERTAIN_RECOVERY_WINDOW_MS)),
                },
            );
            let reason = if err == SshTransportError::Timeout {
                ChildReason::DeadlineExceeded
            } else {
                ChildReason::SshRunnerFailed
            };
            return with_versions(ItemOutcome::simple(ChildItemState::Uncertain, Some(reason)));
        }
    };

    let verdict = if desktop {
        classify_desktop_apply(&ssh_out, target)
    } else {
        DesktopApplyVerdict {
            base: classify_update_apply(&ssh_out),
            desktop: None,
        }
    };
    if verdict.base.suppress_target {
        port.set_suppressed_target(&record.id, Some(target));
    }
    if verdict.base.state == ChildItemState::Uncertain {
        let at = port.now_ms();
        port.record_pending_recovery(
            &record.id,
            PendingUpdateRecovery {
                target: target.to_owned(),
                since: format_iso8601_utc_ms(at),
                until: format_iso8601_utc_ms(at.saturating_add(UNCERTAIN_RECOVERY_WINDOW_MS)),
            },
        );
    }

    let proven_version = match verdict.base.state {
        ChildItemState::UpToDate => verdict
            .base
            .to_version
            .clone()
            .or_else(|| verdict.base.from_version.clone()),
        _ => verdict.base.to_version.clone(),
    };
    let mut result = ItemOutcome::simple(verdict.base.state, verdict.base.reason);
    result.from_version = verdict.base.from_version.or(from_version);
    result.to_version = verdict.base.to_version.or_else(|| Some(target.to_owned()));
    result.desktop = verdict.desktop;

    if result.state == ChildItemState::Failed {
        result.sync = Some(port.run_post_update_sync(record).to_report());
        return result;
    }
    if matches!(
        result.state,
        ChildItemState::Succeeded | ChildItemState::UpToDate
    ) {
        if let Some(ver) = proven_version.as_deref()
            && !ver.ends_with("+source")
            && StrictSemver::parse(ver).is_some()
        {
            port.record_installed_version(&record.id, ver);
        }
        if result.state == ChildItemState::Succeeded {
            let mut post_sync = port.run_post_update_sync(record);
            if post_sync.state != SyncState::Synced
                && post_sync.reason == Some(ChildReason::ChildUpdating)
            {
                port.wait_post_update_retry(30_000);
                post_sync = port.run_post_update_sync(record);
            }
            result.sync = Some(post_sync.to_report());
            if post_sync.state != SyncState::Synced {
                result.reason = Some(ChildReason::PostUpdateSyncFailed);
            } else if post_sync.reason == Some(ChildReason::OptionalClientRouteWarnings) {
                result.reason = Some(ChildReason::OptionalClientRouteWarnings);
            }
        }
    }
    result
}
