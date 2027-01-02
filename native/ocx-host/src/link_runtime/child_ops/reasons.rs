use serde::{Deserialize, Serialize};

/// Closed reason vocabulary for child jobs. Remote text and secrets never cross this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChildReason {
    #[serde(rename = "link-operation-in-progress")]
    LinkOperationInProgress,
    #[serde(rename = "child-initiated")]
    ChildInitiated,
    #[serde(rename = "link-removed")]
    LinkRemoved,
    #[serde(rename = "internal-error")]
    InternalError,
    #[serde(rename = "observe-error")]
    ObserveError,
    #[serde(rename = "record-not-cleared")]
    RecordNotCleared,
    #[serde(rename = "link-not-in-runtime")]
    LinkNotInRuntime,
    #[serde(rename = "tunnel-disconnected")]
    TunnelDisconnected,
    #[serde(rename = "tunnel-connecting")]
    TunnelConnecting,
    #[serde(rename = "tunnel-reconnecting")]
    TunnelReconnecting,
    #[serde(rename = "tunnel-failed")]
    TunnelFailed,
    #[serde(rename = "link-active")]
    LinkActive,
    #[serde(rename = "restart-skipped:link-active")]
    RestartSkippedLinkActive,
    #[serde(rename = "restart-skipped:child-busy")]
    RestartSkippedChildBusy,
    #[serde(rename = "restart-result-unknown")]
    RestartResultUnknown,
    #[serde(rename = "windows-restart")]
    WindowsRestart,
    #[serde(rename = "ephemeral-restart")]
    EphemeralRestart,
    #[serde(rename = "ephemeral")]
    Ephemeral,
    #[serde(rename = "ocx-child")]
    OcxChild,
    #[serde(rename = "windows-manual-only")]
    WindowsManualOnly,
    #[serde(rename = "windows-apply")]
    WindowsApply,
    #[serde(rename = "recheck-required")]
    RecheckRequired,
    #[serde(rename = "platform-unknown")]
    PlatformUnknown,
    #[serde(rename = "platform-probe-failed")]
    PlatformProbeFailed,
    #[serde(rename = "ssh-failed")]
    SshFailed,
    #[serde(rename = "ssh-error")]
    SshError,
    #[serde(rename = "ssh-timeout")]
    SshTimeout,
    #[serde(rename = "ssh-spawn-failed")]
    SshSpawnFailed,
    #[serde(rename = "ssh-runner-failed")]
    SshRunnerFailed,
    #[serde(rename = "ssh-output-limit")]
    SshOutputLimit,
    #[serde(rename = "ssh-output-decode")]
    SshOutputDecode,
    #[serde(rename = "ssh-argument-invalid")]
    SshArgumentInvalid,
    #[serde(rename = "windows-command-too-long")]
    WindowsCommandTooLong,
    #[serde(rename = "home-version-invalid")]
    HomeVersionInvalid,
    #[serde(rename = "deadline-exceeded")]
    DeadlineExceeded,
    #[serde(rename = "deadline-passed")]
    DeadlinePassed,
    #[serde(rename = "plan-expired")]
    PlanExpired,
    #[serde(rename = "plan-unavailable")]
    PlanUnavailable,
    #[serde(rename = "refused:plan-unavailable")]
    RefusedPlanUnavailable,
    #[serde(rename = "refused:serving-install-unknown")]
    RefusedServingInstallUnknown,
    #[serde(rename = "refused:cli-not-serving-install")]
    RefusedCliNotServingInstall,
    #[serde(rename = "refused:runtime-ownership-refused")]
    RefusedRuntimeOwnershipRefused,
    #[serde(rename = "refused:target-unresolved")]
    RefusedTargetUnresolved,
    #[serde(rename = "refused:downgrade-refused")]
    RefusedDowngradeRefused,
    #[serde(rename = "plan-changed")]
    PlanChanged,
    #[serde(rename = "sync-in-progress")]
    SyncInProgress,
    #[serde(rename = "overrun")]
    Overrun,
    #[serde(rename = "runtime-unverified")]
    RuntimeUnverified,
    #[serde(rename = "state-restore-failed")]
    StateRestoreFailed,
    #[serde(rename = "installer-termination-unconfirmed")]
    InstallerTerminationUnconfirmed,
    #[serde(rename = "up-to-date")]
    UpToDate,
    #[serde(rename = "target-mismatch")]
    TargetMismatch,
    #[serde(rename = "target-failed-before")]
    TargetFailedBefore,
    #[serde(rename = "downgrade-refused")]
    DowngradeRefused,
    #[serde(rename = "update-in-flight")]
    UpdateInFlight,
    #[serde(rename = "legacy-ocx")]
    LegacyOcx,
    #[serde(rename = "child-gate-failed")]
    ChildGateFailed,
    #[serde(rename = "child-ocx-not-found")]
    ChildOcxNotFound,
    #[serde(rename = "child-ocx-not-contained")]
    ChildOcxNotContained,
    #[serde(rename = "child-platform-unsupported")]
    ChildPlatformUnsupported,
    #[serde(rename = "child-ocx-lacks-expect-link")]
    ChildOcxLacksExpectLink,
    #[serde(rename = "child-ocx-lacks-overwrite")]
    ChildOcxLacksOverwrite,
    #[serde(rename = "child-ephemeral-no-overwrite")]
    ChildEphemeralNoOverwrite,
    #[serde(rename = "child-ocx-lacks-orchestrated-update")]
    ChildOcxLacksOrchestratedUpdate,
    #[serde(rename = "child-ocx-version-unknown")]
    ChildOcxVersionUnknown,
    #[serde(rename = "child-ocx-ephemeral")]
    ChildOcxEphemeral,
    #[serde(rename = "child-node-unavailable")]
    ChildNodeUnavailable,
    #[serde(rename = "child-output-invalid")]
    ChildOutputInvalid,
    #[serde(rename = "child-plan-failed")]
    ChildPlanFailed,
    #[serde(rename = "child-catalog-stale")]
    ChildCatalogStale,
    #[serde(rename = "child-sync-failed")]
    ChildSyncFailed,
    #[serde(rename = "child-sync-skipped")]
    ChildSyncSkipped,
    #[serde(rename = "child-updating")]
    ChildUpdating,
    #[serde(rename = "child-link-mismatch")]
    ChildLinkMismatch,
    #[serde(rename = "child-link-mismatch:disconnected")]
    ChildLinkMismatchDisconnected,
    #[serde(rename = "child-link-mismatch:invalid_state")]
    ChildLinkMismatchInvalidState,
    #[serde(rename = "child-link-mismatch:disconnect_pending")]
    ChildLinkMismatchDisconnectPending,
    #[serde(rename = "child-link-mismatch:pending_operation")]
    ChildLinkMismatchPendingOperation,
    #[serde(rename = "child-link-mismatch:hub_client")]
    ChildLinkMismatchHubClient,
    #[serde(rename = "child-link-mismatch:link_client")]
    ChildLinkMismatchLinkClient,
    #[serde(rename = "child-link-mismatch:other_link")]
    ChildLinkMismatchOtherLink,
    #[serde(rename = "child-link-mismatch:other_key")]
    ChildLinkMismatchOtherKey,
    #[serde(rename = "optional-client-route-warnings")]
    OptionalClientRouteWarnings,
    #[serde(rename = "contract-unknown")]
    ContractUnknown,
    #[serde(rename = "contract-output-invalid")]
    ContractOutputInvalid,
    #[serde(rename = "contract-output-too-large")]
    ContractOutputTooLarge,
    #[serde(rename = "contract-usage")]
    ContractUsage,
    #[serde(rename = "launcher-node-missing")]
    LauncherNodeMissing,
    #[serde(rename = "launcher-bypassed")]
    LauncherBypassed,
    #[serde(rename = "goat")]
    Goat,
    #[serde(rename = "desktop-app")]
    DesktopApp,
    #[serde(rename = "desktop-app-owned")]
    DesktopAppOwned,
    #[serde(rename = "deb-managed")]
    DebManaged,
    #[serde(rename = "standalone-binary")]
    StandaloneBinary,
    #[serde(rename = "mise-managed")]
    MiseManaged,
    #[serde(rename = "source-checkout")]
    SourceCheckout,
    #[serde(rename = "installer-unknown")]
    InstallerUnknown,
    #[serde(rename = "serving-install-unknown")]
    ServingInstallUnknown,
    #[serde(rename = "cli-not-serving-install")]
    CliNotServingInstall,
    #[serde(rename = "runtime-ownership-refused")]
    RuntimeOwnershipRefused,
    #[serde(rename = "target-unresolved")]
    TargetUnresolved,
    #[serde(rename = "rolled-back")]
    RolledBack,
    #[serde(rename = "update-failed")]
    UpdateFailed,
    #[serde(rename = "outcome-unverified")]
    OutcomeUnverified,
    #[serde(rename = "unexpected-exit")]
    UnexpectedExit,
    #[serde(rename = "post-update-sync-failed")]
    PostUpdateSyncFailed,
    #[serde(rename = "desktop-headless-unsupported")]
    DesktopHeadlessUnsupported,
    #[serde(rename = "desktop-elevation-required")]
    DesktopElevationRequired,
    #[serde(rename = "desktop-runtime-stale")]
    DesktopRuntimeStale,
    #[serde(rename = "desktop-runtime-not-running")]
    DesktopRuntimeNotRunning,
    #[serde(rename = "desktop-swap-unsupported")]
    DesktopSwapUnsupported,
    #[serde(rename = "desktop-recovery-required")]
    DesktopRecoveryRequired,
    #[serde(rename = "desktop-version-mismatch")]
    DesktopVersionMismatch,
    #[serde(rename = "desktop-version-unknown")]
    DesktopVersionUnknown,
    #[serde(rename = "desktop-verification-refused")]
    DesktopVerificationRefused,
    #[serde(rename = "desktop-interrupted-update-undone")]
    DesktopInterruptedUpdateUndone,
    #[serde(rename = "desktop-installed-version-mismatch")]
    DesktopInstalledVersionMismatch,
    #[serde(rename = "desktop-update-failed")]
    DesktopUpdateFailed,
    #[serde(rename = "desktop-check-failed")]
    DesktopCheckFailed,
    #[serde(rename = "desktop-outcome-unverified")]
    DesktopOutcomeUnverified,
    #[serde(rename = "replant:no-idle-recheck")]
    ReplantNoIdleRecheck,
    #[serde(rename = "replant:hash-tool-unavailable")]
    ReplantHashToolUnavailable,
    #[serde(rename = "replant:unsupported-build")]
    ReplantUnsupportedBuild,
    #[serde(rename = "replant:staging-failed")]
    ReplantStagingFailed,
    #[serde(rename = "replant:unverified")]
    ReplantUnverified,
    #[serde(rename = "replant:relay-busy")]
    ReplantRelayBusy,
    #[serde(rename = "replant:activity-unknown")]
    ReplantActivityUnknown,
    #[serde(rename = "replant:plant-in-use")]
    ReplantPlantInUse,
    #[serde(rename = "replant:child-state-unreadable")]
    ReplantChildStateUnreadable,
    #[serde(rename = "replant:child-journal-unreadable")]
    ReplantChildJournalUnreadable,
    #[serde(rename = "replant:replant-record-unreadable")]
    ReplantRecordUnreadable,
    #[serde(rename = "replant:staged-digest-mismatch")]
    ReplantStagedDigestMismatch,
    #[serde(rename = "replant:refused")]
    ReplantRefused,
    #[serde(rename = "replant:rolled-back")]
    ReplantRolledBack,
    #[serde(rename = "replant:relay-down")]
    ReplantRelayDown,
    #[serde(rename = "replant:failed")]
    ReplantFailed,
    #[serde(rename = "replant:inspect-failed")]
    ReplantInspectFailed,
    #[serde(rename = "replant:not-ocx-child")]
    ReplantNotOcxChild,
    #[serde(rename = "replant:unsupported-target")]
    ReplantUnsupportedTarget,
    #[serde(rename = "replant:build-unavailable")]
    ReplantBuildUnavailable,
    #[serde(rename = "replant:record-not-cleared")]
    ReplantRecordNotCleared,
}
