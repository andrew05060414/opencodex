use serde_json::{Map, Value};

use super::super::store::RemotePlatform;
use super::super::validation::StrictSemver;
use super::{ChildReason, InstallKind, PlanRuntimeOwner, UpdateRoute};

pub const UPDATE_PLAN_SCHEMA: &str = "ocx.update.plan/1";
pub const CHILD_DEB_CLI_PATH: &str = "/usr/bin/ocx";
pub const UPDATE_OUTPUT_MAX_BYTES: usize = 65_536;
const MAX_MUTATION_BOUND_MS: u64 = 3_600_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshTransportError {
    Timeout,
    Spawn,
    OutputLimit,
    Decode,
    Disconnected,
    ArgumentInvalid,
    WindowsCommandTooLong,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedEntryKind {
    Pair,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedLauncherState {
    Available,
    Unavailable,
    Exec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedRefusal {
    ChildOcxLacksExpectLink,
    ChildOcxLacksOrchestratedUpdate,
    ChildOcxVersionUnknown,
    ChildOcxEphemeral,
    ChildNodeUnavailable,
    ChildGateFailed,
}

impl GatedRefusal {
    pub fn into_reason(self) -> ChildReason {
        match self {
            Self::ChildOcxLacksExpectLink => ChildReason::ChildOcxLacksExpectLink,
            Self::ChildOcxLacksOrchestratedUpdate => ChildReason::ChildOcxLacksOrchestratedUpdate,
            Self::ChildOcxVersionUnknown => ChildReason::ChildOcxVersionUnknown,
            Self::ChildOcxEphemeral => ChildReason::ChildOcxEphemeral,
            Self::ChildNodeUnavailable => ChildReason::ChildNodeUnavailable,
            Self::ChildGateFailed => ChildReason::ChildGateFailed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatedFraming {
    Transport(ChildReason),
    Refused(GatedRefusal),
    Ran {
        code: i32,
        selected_version: String,
        entry: Option<GatedEntryKind>,
        child_now_ms: Option<i64>,
        launcher: Option<GatedLauncherState>,
        payload: String,
    },
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanInstaller {
    Npm,
    Pnpm,
    Bun,
    Mise,
    DesktopApp,
    Source,
    Unknown,
}

impl PlanInstaller {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "npm" => Some(Self::Npm),
            "pnpm" => Some(Self::Pnpm),
            "bun" => Some(Self::Bun),
            "mise" => Some(Self::Mise),
            "desktop-app" => Some(Self::DesktopApp),
            "source" => Some(Self::Source),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    fn as_install_kind(self) -> InstallKind {
        match self {
            Self::Npm => InstallKind::Npm,
            Self::Pnpm => InstallKind::Pnpm,
            Self::Bun => InstallKind::Bun,
            Self::Mise => InstallKind::Mise,
            Self::DesktopApp => InstallKind::DesktopApp,
            Self::Source => InstallKind::Source,
            Self::Unknown => InstallKind::Unknown,
        }
    }

    fn can_apply_installer(self) -> bool {
        matches!(self, Self::Npm | Self::Pnpm | Self::Bun)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReason {
    DesktopAppOwned,
    SourceCheckout,
    MiseManaged,
    InstallerUnknown,
    PlanUnavailable,
    ServingInstallUnknown,
    CliNotServingInstall,
    RuntimeOwnershipRefused,
    TargetUnresolved,
    DowngradeRefused,
    UpToDate,
}

impl PlanReason {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "desktop-app-owned" => Some(Self::DesktopAppOwned),
            "source-checkout" => Some(Self::SourceCheckout),
            "mise-managed" => Some(Self::MiseManaged),
            "installer-unknown" => Some(Self::InstallerUnknown),
            "plan-unavailable" => Some(Self::PlanUnavailable),
            "serving-install-unknown" => Some(Self::ServingInstallUnknown),
            "cli-not-serving-install" => Some(Self::CliNotServingInstall),
            "runtime-ownership-refused" => Some(Self::RuntimeOwnershipRefused),
            "target-unresolved" => Some(Self::TargetUnresolved),
            "downgrade-refused" => Some(Self::DowngradeRefused),
            "up-to-date" => Some(Self::UpToDate),
            _ => None,
        }
    }

    pub(crate) fn into_refused_reason(self) -> ChildReason {
        match self {
            Self::DesktopAppOwned => ChildReason::DesktopAppOwned,
            Self::SourceCheckout => ChildReason::SourceCheckout,
            Self::MiseManaged => ChildReason::MiseManaged,
            Self::InstallerUnknown => ChildReason::InstallerUnknown,
            Self::PlanUnavailable => ChildReason::RefusedPlanUnavailable,
            Self::ServingInstallUnknown => ChildReason::RefusedServingInstallUnknown,
            Self::CliNotServingInstall => ChildReason::RefusedCliNotServingInstall,
            Self::RuntimeOwnershipRefused => ChildReason::RefusedRuntimeOwnershipRefused,
            Self::TargetUnresolved => ChildReason::RefusedTargetUnresolved,
            Self::DowngradeRefused => ChildReason::RefusedDowngradeRefused,
            Self::UpToDate => ChildReason::UpToDate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildUpdatePlan {
    pub current_version: String,
    pub target_version: Option<String>,
    pub installer: PlanInstaller,
    pub runtime_owner: PlanRuntimeOwner,
    pub serving_path: Option<String>,
    pub cli_path: String,
    pub can_apply: bool,
    pub reason: Option<PlanReason>,
    pub restart_required: bool,
    pub plan_token: String,
    pub update_in_flight: bool,
    pub mutation_bound_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanClassification {
    pub install_kind: InstallKind,
    pub update_route: UpdateRoute,
    pub update_reason: Option<ChildReason>,
    pub installed_version: Option<String>,
    pub target_version: Option<String>,
    pub runtime_owner: PlanRuntimeOwner,
    pub plan_token: Option<String>,
    pub update_in_flight: bool,
    pub mutation_bound_ms: u64,
}

/// Strict framing parser shared across update --plan, update --yes, and desktop checks.
pub fn read_gated_framing(output: &SshOutput) -> GatedFraming {
    let stderr_lines: Vec<&str> = output.stderr.lines().collect();
    let last_stderr = output.stderr.trim_end().lines().last();
    let selected: Vec<&str> = stderr_lines
        .iter()
        .filter_map(|line| line.strip_prefix("ocx-fanout:selected:"))
        .collect();
    let stdout_lines: Vec<&str> = output.stdout.lines().collect();
    let delimiters: Vec<usize> = stdout_lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| (*line == "ocx-fanout:stdout-begin").then_some(i))
        .collect();

    if selected.len() != 1 || delimiters.len() != 1 {
        return match output.code {
            255 => GatedFraming::Transport(ChildReason::SshFailed),
            127 => GatedFraming::Transport(ChildReason::ChildOcxNotFound),
            126 => GatedFraming::Transport(ChildReason::ChildOcxNotContained),
            125 => GatedFraming::Transport(ChildReason::ChildPlatformUnsupported),
            121 => GatedFraming::Refused(parse_gated_refusal(last_stderr)),
            _ => GatedFraming::Invalid,
        };
    }

    let selected_version = selected[0];
    if selected_version.is_empty() || StrictSemver::parse(selected_version).is_none() {
        return GatedFraming::Invalid;
    }

    let entries: Vec<GatedEntryKind> = stderr_lines
        .iter()
        .filter_map(|line| match *line {
            "ocx-fanout:entry:pair" => Some(GatedEntryKind::Pair),
            "ocx-fanout:entry:binary" => Some(GatedEntryKind::Binary),
            _ => None,
        })
        .collect();
    if entries.len() > 1 {
        return GatedFraming::Invalid;
    }

    let clocks: Vec<&str> = stderr_lines
        .iter()
        .filter_map(|line| line.strip_prefix("ocx-fanout:child-now:"))
        .collect();
    if clocks.len() > 1 {
        return GatedFraming::Invalid;
    }
    let child_now_ms = if let Some(&raw_clock) = clocks.first() {
        if !(10..=16).contains(&raw_clock.len()) || !raw_clock.bytes().all(|b| b.is_ascii_digit()) {
            return GatedFraming::Invalid;
        }
        let Ok(ms) = raw_clock.parse::<i64>() else {
            return GatedFraming::Invalid;
        };
        if !(0..=9_007_199_254_740_991).contains(&ms) {
            return GatedFraming::Invalid;
        }
        Some(ms)
    } else {
        None
    };

    let launchers: Vec<&str> = stderr_lines
        .iter()
        .filter_map(|line| line.strip_prefix("ocx-fanout:launcher:"))
        .collect();
    if launchers.len() > 1 {
        return GatedFraming::Invalid;
    }
    let launcher = if let Some(&raw_launcher) = launchers.first() {
        match raw_launcher {
            "available" => Some(GatedLauncherState::Available),
            "unavailable" => Some(GatedLauncherState::Unavailable),
            "exec" => Some(GatedLauncherState::Exec),
            _ => return GatedFraming::Invalid,
        }
    } else {
        None
    };

    let payload = stdout_lines[delimiters[0] + 1..]
        .join("\n")
        .trim()
        .to_owned();
    GatedFraming::Ran {
        code: output.code,
        selected_version: selected_version.to_owned(),
        entry: entries.first().copied(),
        child_now_ms,
        launcher,
        payload,
    }
}

fn parse_gated_refusal(last_line: Option<&str>) -> GatedRefusal {
    match last_line.unwrap_or("") {
        "ocx-fanout:child-ocx-lacks-expect-link" => GatedRefusal::ChildOcxLacksExpectLink,
        "ocx-fanout:child-ocx-lacks-orchestrated-update" => {
            GatedRefusal::ChildOcxLacksOrchestratedUpdate
        }
        "ocx-fanout:child-ocx-version-unknown" => GatedRefusal::ChildOcxVersionUnknown,
        "ocx-fanout:child-ocx-ephemeral" => GatedRefusal::ChildOcxEphemeral,
        "ocx-fanout:child-node-unavailable" => GatedRefusal::ChildNodeUnavailable,
        _ => GatedRefusal::ChildGateFailed,
    }
}

pub(crate) fn read_single_line_json_object(
    payload: &str,
    expected_schema: &str,
) -> Result<Map<String, Value>, ChildReason> {
    if payload.len() > UPDATE_OUTPUT_MAX_BYTES {
        return Err(ChildReason::ContractOutputTooLarge);
    }
    let text = payload.trim();
    if text.is_empty() || text.contains('\n') || text.contains('\r') {
        return Err(ChildReason::ContractOutputInvalid);
    }
    let Value::Object(map) =
        serde_json::from_str::<Value>(text).map_err(|_| ChildReason::ContractOutputInvalid)?
    else {
        return Err(ChildReason::ContractOutputInvalid);
    };
    match map.get("schema").and_then(Value::as_str) {
        Some(s) if s == expected_schema => Ok(map),
        Some(_) => Err(ChildReason::ContractUnknown),
        None => Err(ChildReason::ContractOutputInvalid),
    }
}

fn is_valid_plan_token(token: &str) -> bool {
    (16..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_path_field(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && !value.contains('\0')
}

pub fn parse_child_update_plan(payload: &str) -> Result<ChildUpdatePlan, ChildReason> {
    const REQUIRED: &[&str] = &[
        "schema",
        "currentVersion",
        "targetVersion",
        "installer",
        "runtimeOwner",
        "servingPath",
        "cliPath",
        "canApply",
        "restartRequired",
        "planToken",
        "updateInFlight",
        "mutationBoundMs",
    ];
    let map = read_single_line_json_object(payload, UPDATE_PLAN_SCHEMA)?;
    let expected = REQUIRED.len() + usize::from(map.contains_key("reason"));
    if map.len() != expected || !REQUIRED.iter().all(|k| map.contains_key(*k)) {
        return Err(ChildReason::ContractOutputInvalid);
    }
    let current = map
        .get("currentVersion")
        .and_then(Value::as_str)
        .filter(|v| *v == "unknown" || StrictSemver::parse(v).is_some())
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let target_version = match map.get("targetVersion") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if StrictSemver::parse(s).is_some() => Some(s.clone()),
        _ => return Err(ChildReason::ContractOutputInvalid),
    };
    let installer = map
        .get("installer")
        .and_then(Value::as_str)
        .and_then(PlanInstaller::parse)
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let runtime_owner = match map.get("runtimeOwner").and_then(Value::as_str) {
        Some("service") => PlanRuntimeOwner::Service,
        Some("desktop-app") => PlanRuntimeOwner::DesktopApp,
        Some("unmanaged") => PlanRuntimeOwner::Unmanaged,
        Some("none") => PlanRuntimeOwner::None,
        Some("unknown") => PlanRuntimeOwner::Unknown,
        _ => return Err(ChildReason::ContractOutputInvalid),
    };
    let serving_path = match map.get("servingPath") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if is_valid_path_field(s) => Some(s.clone()),
        _ => return Err(ChildReason::ContractOutputInvalid),
    };
    let cli_path = map
        .get("cliPath")
        .and_then(Value::as_str)
        .filter(|s| is_valid_path_field(s))
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let can_apply = map
        .get("canApply")
        .and_then(Value::as_bool)
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let restart_required = map
        .get("restartRequired")
        .and_then(Value::as_bool)
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let update_in_flight = map
        .get("updateInFlight")
        .and_then(Value::as_bool)
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let reason = match map.get("reason") {
        None => None,
        Some(Value::String(s)) => {
            Some(PlanReason::parse(s).ok_or(ChildReason::ContractOutputInvalid)?)
        }
        _ => return Err(ChildReason::ContractOutputInvalid),
    };
    let plan_token = map
        .get("planToken")
        .and_then(Value::as_str)
        .filter(|t| is_valid_plan_token(t))
        .ok_or(ChildReason::ContractOutputInvalid)?;
    let mutation_bound_ms = map
        .get("mutationBoundMs")
        .and_then(Value::as_u64)
        .filter(|b| (1..=MAX_MUTATION_BOUND_MS).contains(b))
        .ok_or(ChildReason::ContractOutputInvalid)?;

    if can_apply != reason.is_none()
        || (can_apply && (!installer.can_apply_installer() || target_version.is_none()))
    {
        return Err(ChildReason::ContractOutputInvalid);
    }

    Ok(ChildUpdatePlan {
        current_version: current.to_owned(),
        target_version,
        installer,
        runtime_owner,
        serving_path,
        cli_path: cli_path.to_owned(),
        can_apply,
        reason,
        restart_required,
        plan_token: plan_token.to_owned(),
        update_in_flight,
        mutation_bound_ms,
    })
}

pub fn classify_child_update_plan(
    plan: &ChildUpdatePlan,
    home_version: &str,
    desktop_update_request: bool,
    entry: Option<GatedEntryKind>,
    launcher: Option<GatedLauncherState>,
) -> PlanClassification {
    let row = |install_kind: InstallKind,
               update_route: UpdateRoute,
               update_reason: Option<ChildReason>| PlanClassification {
        install_kind,
        update_route,
        update_reason,
        installed_version: (plan.current_version != "unknown")
            .then(|| plan.current_version.clone()),
        target_version: plan.target_version.clone(),
        runtime_owner: plan.runtime_owner,
        plan_token: Some(plan.plan_token.clone()),
        update_in_flight: plan.update_in_flight,
        mutation_bound_ms: plan.mutation_bound_ms,
    };

    let kind = plan.installer.as_install_kind();
    let check_path = if !plan.cli_path.is_empty() {
        plan.cli_path.as_str()
    } else {
        plan.serving_path.as_deref().unwrap_or("")
    };
    if plan.installer == PlanInstaller::Unknown
        && (check_path.contains("/.local/share/goat/opencodex/")
            || check_path.contains("\\.local\\share\\goat\\opencodex\\"))
    {
        return row(
            InstallKind::Goat,
            UpdateRoute::OwnerAction,
            Some(ChildReason::Goat),
        );
    }
    if plan.reason == Some(PlanReason::UpToDate) {
        return row(kind, UpdateRoute::None, Some(ChildReason::UpToDate));
    }
    if plan.can_apply && plan.target_version.as_deref() != Some(home_version) {
        return row(kind, UpdateRoute::None, Some(ChildReason::TargetMismatch));
    }
    if plan.can_apply
        && matches!(plan.installer, PlanInstaller::Npm | PlanInstaller::Pnpm)
        && entry == Some(GatedEntryKind::Pair)
    {
        return match launcher {
            Some(GatedLauncherState::Available) => row(kind, UpdateRoute::Orchestrated, None),
            Some(GatedLauncherState::Unavailable) => row(
                kind,
                UpdateRoute::OwnerAction,
                Some(ChildReason::LauncherNodeMissing),
            ),
            _ => row(
                kind,
                UpdateRoute::OwnerAction,
                Some(ChildReason::LauncherBypassed),
            ),
        };
    }
    if plan.can_apply {
        return row(kind, UpdateRoute::Orchestrated, None);
    }
    match plan.reason {
        Some(PlanReason::DesktopAppOwned) => row(
            InstallKind::DesktopApp,
            if desktop_update_request {
                UpdateRoute::DesktopRequest
            } else {
                UpdateRoute::OwnerAction
            },
            Some(ChildReason::DesktopAppOwned),
        ),
        Some(PlanReason::MiseManaged) => row(
            InstallKind::Mise,
            UpdateRoute::OwnerAction,
            Some(ChildReason::MiseManaged),
        ),
        Some(PlanReason::InstallerUnknown) if plan.cli_path == CHILD_DEB_CLI_PATH => row(
            InstallKind::Standalone,
            UpdateRoute::OwnerAction,
            Some(ChildReason::DebManaged),
        ),
        Some(PlanReason::InstallerUnknown) if is_standalone_cli_name(&plan.cli_path) => row(
            InstallKind::Standalone,
            UpdateRoute::OwnerAction,
            Some(ChildReason::StandaloneBinary),
        ),
        Some(PlanReason::SourceCheckout) => row(
            InstallKind::Source,
            UpdateRoute::OwnerAction,
            Some(ChildReason::SourceCheckout),
        ),
        Some(PlanReason::InstallerUnknown) => row(
            InstallKind::Unknown,
            UpdateRoute::OwnerAction,
            Some(ChildReason::InstallerUnknown),
        ),
        other => row(
            kind,
            UpdateRoute::None,
            Some(
                other
                    .unwrap_or(PlanReason::PlanUnavailable)
                    .into_refused_reason(),
            ),
        ),
    }
}

fn is_standalone_cli_name(cli_path: &str) -> bool {
    let base = cli_path.rsplit(['/', '\\']).next().unwrap_or("");
    base.eq_ignore_ascii_case("ocx") || base.eq_ignore_ascii_case("ocx.exe")
}

/// Windows Children never run Home-orchestrated apply; clamp orchestrated routes to owner-action.
pub fn windows_local_update_route(
    platform: Option<RemotePlatform>,
    update_route: UpdateRoute,
    update_reason: Option<ChildReason>,
) -> (UpdateRoute, Option<ChildReason>) {
    if update_route != UpdateRoute::Orchestrated || platform == Some(RemotePlatform::Posix) {
        return (update_route, update_reason);
    }
    let reason = if platform == Some(RemotePlatform::Windows) {
        ChildReason::WindowsApply
    } else {
        ChildReason::RecheckRequired
    };
    (UpdateRoute::OwnerAction, Some(reason))
}
