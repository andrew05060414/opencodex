pub mod activity;
pub mod desktop_update;
pub mod engine;
pub mod observe;
pub mod plan_parse;
pub mod reasons;
pub mod replant;
pub mod replant_contract;
pub mod scheduler;
pub mod sync;
pub mod sync_classify;
pub mod update_apply;

use serde::{Deserialize, Serialize};

pub use activity::{
    DEFAULT_IDLE_AFTER_MS, LinkActivityBook, LinkActivityGuard, LinkActivitySnapshot,
    LinkSocketActivity, is_link_idle,
};
pub use desktop_update::{
    DEB_UNCHANGED, DESKTOP_OUTPUT_MAX_BYTES, DESKTOP_UNCHANGED, DesktopApplyVerdict,
    DesktopCapability, DesktopDocument, DesktopPlatform, DesktopRoute, classify_desktop_apply,
    classify_desktop_check, parse_desktop_document,
};
pub use engine::{
    CHILD_JOB_RETENTION_COUNT, CHILD_JOB_RETENTION_MS, CHILD_OPS_CONCURRENCY,
    CHILD_OPS_UPDATE_CONCURRENCY, ChildOpsEngine, HINT_MAX,
};
pub use observe::{
    ObserveInput, ObserveOutcome, ObservePort, ObserveProbe, PeerReport, observe_child,
};
pub use plan_parse::{
    CHILD_DEB_CLI_PATH, ChildUpdatePlan, GatedEntryKind, GatedFraming, GatedLauncherState,
    GatedRefusal, PlanClassification, PlanInstaller, PlanReason, SshOutput, SshTransportError,
    UPDATE_PLAN_SCHEMA, classify_child_update_plan, parse_child_update_plan, read_gated_framing,
    windows_local_update_route,
};
pub use reasons::ChildReason;
pub use replant::{
    REPLANT_EXIT_BUSY, REPLANT_EXIT_DIGEST, REPLANT_EXIT_FAILED, REPLANT_EXIT_LINK,
    REPLANT_EXIT_OK, REPLANT_EXIT_RECORDS, REPLANT_EXIT_ROLLED_BACK, REPLANT_EXIT_UNSAFE,
    REPLANT_EXIT_USAGE, REPLANT_SCHEMA, ReplantArtifact, ReplantContractPort, ReplantOutcome,
    ReplantReport, classify_replant, forget_recorded_build, parse_replant_report, run_replant_item,
};
pub use replant_contract::{
    DOWNGRADE_CHECK_MAX_AGE_MS, DowngradeChild, HomeDowngradeGuard, ReplantSwapResult,
    execute_replant_contract, guard_home_downgrade,
};
pub use scheduler::{
    BACKOFF_MAX_MS, BACKOFF_MIN_MS, CATALOG_BACKOFF_KEY, CATALOG_POLL_MS, CatalogFanoutPolicy,
    ChildCodexRestartPolicy, ChildOpsPolicy, ChildOpsScheduler, LinkBackoff, QUIET_MAX_DEFER_MS,
    QUIET_PERIOD_MS, SchedulerContext, SchedulerPassResult,
};
pub use sync::{
    PinnedSyncRun, RestartWithheld, SyncAndRestartPort, SyncThenRestartResult,
    run_restart_codex_item, run_sync_item, sync_then_restart,
};
pub use sync_classify::{SyncVerdict, classify_sync_result, pinned_sync_ran_nothing, sync_outcome};
pub use update_apply::{
    ApplySshRequest, ChildUpdateResultDoc, FullUpdatePort, UPDATE_OUTPUT_MAX_BYTES,
    UpdateApplyVerdict, classify_update_apply, map_update_apply_exit, parse_child_update_result,
    run_full_install_update,
};

pub const CHILD_JOB_SCHEMA: &str = "ocx.link.child-job/1";
pub const CHILD_OPS_MAX_LINK_IDS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkSelectionTarget {
    All,
    Ids(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOpRequest {
    pub op: ChildOp,
    pub links: LinkSelectionTarget,
    pub restart: ChildRestart,
    pub trigger: ChildTrigger,
    pub ignore_activity: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitRefusal {
    LinkNotFound,
    LinkNotHomeInitiated,
    LinkOperationInProgress,
    NoEligibleLinks,
    TooManyLinks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitResult {
    Accepted(ChildJob),
    Refused {
        code: SubmitRefusal,
        link_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildJobHold {
    pub job_id: String,
    pub op: ChildOp,
    pub state: ChildJobState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationToken {
    pub(crate) link_id: String,
    pub(crate) token_id: u64,
}

impl ReservationToken {
    pub fn link_id(&self) -> &str {
        &self.link_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchedItem {
    pub job_id: String,
    pub op: ChildOp,
    pub trigger: ChildTrigger,
    pub restart: ChildRestart,
    pub ignore_activity: bool,
    pub link_id: String,
    pub alias: String,
}

pub(crate) fn check_link_wire_offline(state: Option<LinkWireState>) -> Option<ItemOutcome> {
    let reason = match state {
        None => ChildReason::LinkNotInRuntime,
        Some(LinkWireState::Connected) => return None,
        Some(LinkWireState::Disconnected) => ChildReason::TunnelDisconnected,
        Some(LinkWireState::Connecting) => ChildReason::TunnelConnecting,
        Some(LinkWireState::Reconnecting) => ChildReason::TunnelReconnecting,
        Some(LinkWireState::Failed) => ChildReason::TunnelFailed,
    };
    Some(ItemOutcome::simple(ChildItemState::Offline, Some(reason)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildOp {
    Observe,
    Sync,
    RestartCodex,
    Update,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildRestart {
    None,
    AppServer,
    Codex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildTrigger {
    Manual,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildItemState {
    Queued,
    Running,
    Succeeded,
    UpToDate,
    Busy,
    Offline,
    Refused,
    OwnerAction,
    Unsupported,
    Failed,
    Uncertain,
}

impl ChildItemState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkWireState {
    Connected,
    Disconnected,
    Connecting,
    Reconnecting,
    Failed,
}

impl From<super::liveness::LinkHealthState> for LinkWireState {
    fn from(health: super::liveness::LinkHealthState) -> Self {
        match health {
            super::liveness::LinkHealthState::Healthy { .. }
            | super::liveness::LinkHealthState::GraceProbe { .. } => Self::Connected,
            super::liveness::LinkHealthState::Degraded { .. } => Self::Reconnecting,
            super::liveness::LinkHealthState::Offline { .. } => Self::Disconnected,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildRestartOutcome {
    Requested,
    Unsupported,
    NotRun,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncState {
    Synced,
    Skipped,
    Failed,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservationSource {
    Plan,
    Inspect,
    Peer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallKind {
    Npm,
    Pnpm,
    Bun,
    Source,
    Mise,
    DesktopApp,
    Goat,
    Standalone,
    OcxChild,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateRoute {
    Orchestrated,
    DesktopRequest,
    OwnerAction,
    Replant,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanRuntimeOwner {
    Service,
    DesktopApp,
    Unmanaged,
    None,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopOutcome {
    UpToDate,
    Available,
    Updated,
    RuntimeReplaced,
    InstalledStopped,
    InstalledRestartRequired,
    Refused,
    Failed,
    Busy,
    ElevationRequired,
    InstallerFailed,
    InstallerUncertain,
    RebootRequired,
    InstalledVersionMismatch,
    RolledBack,
    RecoveryRequired,
    OldRuntimeServing,
    UnsupportedInstallation,
    Usage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub state: SyncState,
    pub reason: Option<ChildReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartReport {
    pub requested: ChildRestart,
    pub outcome: ChildRestartOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopEvidence {
    pub outcome: DesktopOutcome,
    pub artifact_sha256: Option<String>,
    pub runtime_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemOutcome {
    pub state: ChildItemState,
    pub reason: Option<ChildReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<RestartReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopEvidence>,
}

impl ItemOutcome {
    pub fn simple(state: ChildItemState, reason: Option<ChildReason>) -> Self {
        Self {
            state,
            reason,
            hint: None,
            from_version: None,
            to_version: None,
            sync: None,
            restart: None,
            desktop: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildJobItem {
    pub link_id: String,
    pub alias: String,
    pub state: ChildItemState,
    pub reason: Option<ChildReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<RestartReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopEvidence>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildJobState {
    Queued,
    Running,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildJob {
    pub schema: String,
    pub job_id: String,
    pub op: ChildOp,
    pub trigger: ChildTrigger,
    pub restart: ChildRestart,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_activity: Option<bool>,
    pub state: ChildJobState,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub items: Vec<ChildJobItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildOperationSummary {
    pub op: ChildOp,
    pub job_id: String,
    pub state: ChildItemState,
    pub reason: Option<ChildReason>,
    pub finished_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingUpdateRecovery {
    pub target: String,
    pub since: String,
    pub until: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildObservation {
    pub observed_at: String,
    pub source: ObservationSource,
    pub installed_version: Option<String>,
    pub install_kind: InstallKind,
    pub runtime_owner: Option<PlanRuntimeOwner>,
    pub update_route: UpdateRoute,
    pub update_reason: Option<ChildReason>,
    pub target_version: Option<String>,
    pub update_in_flight: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<super::store::RemotePlatform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_version: Option<String>,
    pub catalog_synced_etag: Option<String>,
    pub last_operation: Option<ChildOperationSummary>,
    pub suppressed_target: Option<String>,
    pub pending_update_recovery: Option<PendingUpdateRecovery>,
}

/// Formats Unix milliseconds into ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub(crate) fn format_iso8601_utc_ms(unix_ms: i64) -> String {
    let clamped = unix_ms.max(0);
    let secs = clamped / 1_000;
    let millis = clamped % 1_000;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}
