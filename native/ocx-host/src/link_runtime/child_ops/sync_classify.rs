use serde_json::Value;

use super::super::validation::StrictSemver;
use super::plan_parse::SshOutput;
use super::{ChildItemState, ChildReason, ItemOutcome, SyncReport, SyncState};

const REMOTE_LINK_SYNC_MESSAGE: &str = "Remote Link Home catalog synchronized.";
const STALE_REMOTE_CATALOG_MESSAGE: &str =
    "Home unavailable; retained and applied the last-known-good remote catalog (stale).";
const RESTART_WITHHELD_MARKER: &str = "ocx-fanout:restart-withheld:codex-busy";
const OPTIONAL_CLIENT_WARNINGS_MARKER: &str = "ocx-fanout:optional-client-route-warnings";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncVerdict {
    pub state: SyncState,
    pub reason: Option<ChildReason>,
    pub executable_is_ocx_child: bool,
    pub restart_withheld: bool,
}

impl SyncVerdict {
    pub fn to_report(&self) -> SyncReport {
        SyncReport {
            state: self.state,
            reason: self.reason,
            executable: self.executable_is_ocx_child.then(|| "ocx-child".to_owned()),
        }
    }
}

/// Maps untrusted SSH output from a pinned Child sync to closed tokens only.
pub fn classify_sync_result(output: &SshOutput, expect_selected_kind: bool) -> SyncVerdict {
    let fail = |reason: ChildReason| SyncVerdict {
        state: SyncState::Failed,
        reason: Some(reason),
        executable_is_ocx_child: false,
        restart_withheld: false,
    };
    let skip = |reason: ChildReason| SyncVerdict {
        state: SyncState::Skipped,
        reason: Some(reason),
        executable_is_ocx_child: false,
        restart_withheld: false,
    };

    match output.code {
        255 => return fail(ChildReason::SshFailed),
        127 => return fail(ChildReason::ChildOcxNotFound),
        126 => return fail(ChildReason::ChildOcxNotContained),
        125 => return skip(ChildReason::ChildPlatformUnsupported),
        _ => {}
    }

    let stderr_lines: Vec<&str> = output.stderr.lines().collect();
    let last_stderr = output.stderr.trim_end().lines().last().unwrap_or("");
    if output.code == 121 {
        return match last_stderr {
            "ocx-fanout:child-ocx-lacks-overwrite" => skip(ChildReason::ChildOcxLacksOverwrite),
            "ocx-fanout:child-ephemeral-no-overwrite" => {
                skip(ChildReason::ChildEphemeralNoOverwrite)
            }
            "ocx-fanout:child-ocx-lacks-expect-link" => skip(ChildReason::ChildOcxLacksExpectLink),
            "ocx-fanout:child-ocx-version-unknown" => skip(ChildReason::ChildOcxVersionUnknown),
            _ => fail(ChildReason::ChildSyncFailed),
        };
    }

    let selected: Vec<(usize, &str)> = stderr_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            line.strip_prefix("ocx-fanout:selected:")
                .map(|ver| (idx, ver))
        })
        .collect();
    if selected.len() != 1 || StrictSemver::parse(selected[0].1).is_none() {
        return fail(ChildReason::ChildOutputInvalid);
    }
    let selected_at = selected[0].0;

    let mut is_ocx_child = false;
    if expect_selected_kind {
        let kinds: Vec<(usize, &str)> = stderr_lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                line.strip_prefix("ocx-fanout:selected-kind:")
                    .map(|kind| (idx, kind))
            })
            .collect();
        if kinds.len() > 1
            || (kinds.len() == 1 && (kinds[0].1 != "ocx-child" || kinds[0].0 < selected_at))
        {
            return fail(ChildReason::ChildOutputInvalid);
        }
        is_ocx_child = kinds.len() == 1;
    }

    let with_kind = |mut v: SyncVerdict| {
        v.executable_is_ocx_child = is_ocx_child;
        v
    };

    let stdout_lines: Vec<&str> = output.stdout.lines().collect();
    let delimiters: Vec<usize> = stdout_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| (*line == "ocx-fanout:stdout-begin").then_some(idx))
        .collect();
    if delimiters.len() != 1 {
        return fail(ChildReason::ChildOutputInvalid);
    }

    if output.code == 5 {
        return with_kind(skip(classify_mismatch_stderr(last_stderr)));
    }
    if output.code == 7 {
        return with_kind(skip(ChildReason::ChildUpdating));
    }
    if output.code != 0 {
        return with_kind(fail(ChildReason::ChildSyncFailed));
    }

    let synced = SyncVerdict {
        state: SyncState::Synced,
        reason: stderr_lines
            .contains(&OPTIONAL_CLIENT_WARNINGS_MARKER)
            .then_some(ChildReason::OptionalClientRouteWarnings),
        executable_is_ocx_child: is_ocx_child,
        restart_withheld: expect_selected_kind && stderr_lines.contains(&RESTART_WITHHELD_MARKER),
    };

    let body = stdout_lines[delimiters[0] + 1..].join("\n");
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        return match parse_sync_fanout_doc(trimmed) {
            Some("synced") => synced,
            Some("stale") => with_kind(fail(ChildReason::ChildCatalogStale)),
            _ => with_kind(fail(ChildReason::ChildOutputInvalid)),
        };
    }
    if trimmed.contains(STALE_REMOTE_CATALOG_MESSAGE) {
        return with_kind(fail(ChildReason::ChildCatalogStale));
    }
    if trimmed.contains(REMOTE_LINK_SYNC_MESSAGE) {
        return synced;
    }
    with_kind(fail(ChildReason::ChildOutputInvalid))
}

fn classify_mismatch_stderr(last_line: &str) -> ChildReason {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(last_line) else {
        return ChildReason::ChildLinkMismatch;
    };
    if map.get("phase").and_then(Value::as_str) != Some("child_link_mismatch") {
        return ChildReason::ChildLinkMismatch;
    }
    match map.get("reason").and_then(Value::as_str) {
        Some("disconnected") => ChildReason::ChildLinkMismatchDisconnected,
        Some("invalid_state") => ChildReason::ChildLinkMismatchInvalidState,
        Some("disconnect_pending") => ChildReason::ChildLinkMismatchDisconnectPending,
        Some("pending_operation") => ChildReason::ChildLinkMismatchPendingOperation,
        Some("hub_client") => ChildReason::ChildLinkMismatchHubClient,
        Some("link_client") => ChildReason::ChildLinkMismatchLinkClient,
        Some("other_link") => ChildReason::ChildLinkMismatchOtherLink,
        Some("other_key") => ChildReason::ChildLinkMismatchOtherKey,
        _ => ChildReason::ChildLinkMismatch,
    }
}

fn parse_sync_fanout_doc(text: &str) -> Option<&'static str> {
    let Value::Object(root) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
    if root.len() != 4 || root.get("schema")?.as_str()? != "ocx.sync.fanout/1" {
        return None;
    }
    let home = root.get("home")?.as_object()?;
    let fanout = root.get("fanout")?.as_object()?;
    let children = root.get("children")?.as_array()?;
    if home.len() != 2 || fanout.len() != 2 || !children.is_empty() {
        return None;
    }
    if home.get("exit")?.as_i64()? != 0 {
        return None;
    }
    if fanout.get("state")?.as_str()? != "not-applicable" || !fanout.get("reason")?.is_null() {
        return None;
    }
    match home.get("state")?.as_str()? {
        "synced" => Some("synced"),
        "stale" => Some("stale"),
        _ => None,
    }
}

pub fn pinned_sync_ran_nothing(verdict: &SyncVerdict, output: &SshOutput) -> bool {
    let selected = output
        .stderr
        .lines()
        .any(|line| line.starts_with("ocx-fanout:selected:"));
    verdict.state == SyncState::Skipped
        || (verdict.state == SyncState::Failed
            && !selected
            && matches!(output.code, 121 | 125 | 126 | 127))
}

pub fn sync_outcome(verdict: &SyncVerdict) -> ItemOutcome {
    let sync_report = Some(verdict.to_report());
    let mut base = match verdict.state {
        SyncState::Synced => {
            if verdict.reason == Some(ChildReason::OptionalClientRouteWarnings) {
                ItemOutcome::simple(
                    ChildItemState::Succeeded,
                    Some(ChildReason::OptionalClientRouteWarnings),
                )
            } else {
                ItemOutcome::simple(ChildItemState::Succeeded, None)
            }
        }
        SyncState::TimedOut => ItemOutcome::simple(
            ChildItemState::Uncertain,
            Some(ChildReason::DeadlineExceeded),
        ),
        SyncState::Skipped => {
            let reason = verdict.reason.unwrap_or(ChildReason::ChildSyncSkipped);
            let state = match reason {
                ChildReason::ChildUpdating => ChildItemState::Busy,
                ChildReason::ChildOcxLacksExpectLink => ChildItemState::OwnerAction,
                ChildReason::ChildPlatformUnsupported => ChildItemState::Unsupported,
                _ => ChildItemState::Refused,
            };
            ItemOutcome::simple(state, Some(reason))
        }
        SyncState::Failed => {
            if verdict.reason == Some(ChildReason::SshFailed) {
                ItemOutcome::simple(ChildItemState::Offline, Some(ChildReason::SshFailed))
            } else {
                ItemOutcome::simple(
                    ChildItemState::Failed,
                    Some(verdict.reason.unwrap_or(ChildReason::ChildSyncFailed)),
                )
            }
        }
    };
    base.sync = sync_report;
    base
}
