use std::fs;
use std::path::Path;

use super::super::crypto_codec::hex_encode_lower;
use super::super::fs_io::sha256_bytes;
use super::super::store::{LinkChildKind, LinkDirection, LinkRecord, RemotePlatform};
use super::super::validation::{StrictSemver, is_valid_sha256_hex, parse_iso8601_timestamp_ms};
use super::replant::{REPLANT_EXIT_BUSY, REPLANT_EXIT_DIGEST, REPLANT_EXIT_UNSAFE};
use super::{ChildObservation, ChildReason, InstallKind};

pub const DOWNGRADE_CHECK_MAX_AGE_MS: i64 = 15 * 60_000;
const MAX_REPLANT_BINARY_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplantSwapResult {
    Replanted { sha256: String },
    UpToDate { sha256: String },
    Refused { exit_code: i32, reason: ChildReason },
    RolledBack { restored_sha256: String },
    Failed { reason: ChildReason },
}

fn ensure_regular_non_symlink(path: &Path, must_exist: bool) -> Result<bool, ()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.file_type().is_file()
                || meta.len() > MAX_REPLANT_BINARY_BYTES
            {
                Err(())
            } else {
                Ok(true)
            }
        }
        Err(err) if !must_exist && err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(()),
    }
}

/// Local swap-and-rollback contract: rejects symlinks on all three paths, verifies staged hash
/// and idle lock before swap, preserves and verifies backup digest, verifies post-swap health,
/// and rolls back with post-rollback health verification if post-swap verify fails.
pub fn execute_replant_contract<V>(
    plant_path: &Path,
    staged_path: &Path,
    backup_path: &Path,
    expected_sha256: &str,
    idle_lock_held: bool,
    mut verify_post_swap: V,
) -> ReplantSwapResult
where
    V: FnMut(&Path, &str) -> bool,
{
    if !is_valid_sha256_hex(expected_sha256) {
        return ReplantSwapResult::Refused {
            exit_code: REPLANT_EXIT_DIGEST,
            reason: ChildReason::ReplantStagedDigestMismatch,
        };
    }
    if !idle_lock_held {
        return ReplantSwapResult::Refused {
            exit_code: REPLANT_EXIT_BUSY,
            reason: ChildReason::ReplantRelayBusy,
        };
    }
    if ensure_regular_non_symlink(staged_path, true).is_err()
        || ensure_regular_non_symlink(plant_path, true).is_err()
        || ensure_regular_non_symlink(backup_path, false).is_err()
    {
        return ReplantSwapResult::Refused {
            exit_code: REPLANT_EXIT_UNSAFE,
            reason: ChildReason::ReplantRefused,
        };
    }

    let Ok(staged_bytes) = fs::read(staged_path) else {
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantStagingFailed,
        };
    };
    let staged_sha = hex_encode_lower(&sha256_bytes(&staged_bytes));
    if staged_sha != expected_sha256 {
        return ReplantSwapResult::Refused {
            exit_code: REPLANT_EXIT_DIGEST,
            reason: ChildReason::ReplantStagedDigestMismatch,
        };
    }
    let Ok(old_perms) = fs::metadata(plant_path).map(|m| m.permissions()) else {
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantFailed,
        };
    };
    let Ok(old_bytes) = fs::read(plant_path) else {
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantFailed,
        };
    };
    let old_sha = hex_encode_lower(&sha256_bytes(&old_bytes));
    if old_sha == expected_sha256 {
        let _ = fs::remove_file(staged_path);
        return if verify_post_swap(plant_path, expected_sha256) {
            ReplantSwapResult::UpToDate {
                sha256: expected_sha256.to_owned(),
            }
        } else {
            ReplantSwapResult::Failed {
                reason: ChildReason::ReplantRelayDown,
            }
        };
    }
    if fs::write(backup_path, &old_bytes).is_err()
        || fs::set_permissions(backup_path, old_perms).is_err()
    {
        let _ = fs::remove_file(backup_path);
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantFailed,
        };
    }
    if fs::rename(staged_path, plant_path).is_err() {
        let _ = fs::remove_file(backup_path);
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantFailed,
        };
    }
    if verify_post_swap(plant_path, expected_sha256) {
        let _ = fs::remove_file(backup_path);
        return ReplantSwapResult::Replanted {
            sha256: expected_sha256.to_owned(),
        };
    }

    // Verify backup is still a regular non-symlink with exact `old_sha` before rolling back.
    if ensure_regular_non_symlink(backup_path, true).is_err() {
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantRelayDown,
        };
    }
    let Ok(backup_bytes) = fs::read(backup_path) else {
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantRelayDown,
        };
    };
    if hex_encode_lower(&sha256_bytes(&backup_bytes)) != old_sha {
        return ReplantSwapResult::Failed {
            reason: ChildReason::ReplantRelayDown,
        };
    }
    if fs::rename(backup_path, plant_path).is_ok() && verify_post_swap(plant_path, &old_sha) {
        ReplantSwapResult::RolledBack {
            restored_sha256: old_sha,
        }
    } else {
        ReplantSwapResult::Failed {
            reason: ChildReason::ReplantRelayDown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DowngradeChild {
    pub link_id: String,
    pub alias: String,
    pub version: Option<String>,
    pub ocx_child: bool,
    pub windows: bool,
    pub connects_itself: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeDowngradeGuard {
    pub blocking: Vec<DowngradeChild>,
    pub unchecked: Vec<DowngradeChild>,
    pub unknown: Vec<String>,
}

/// Ensures Home never downgrades below a Child whose observed version is newer or stale (> 15 min).
pub fn guard_home_downgrade<F>(
    current_version: &str,
    target_version: &str,
    links: &[LinkRecord],
    mut observation_for: F,
    now_ms: i64,
    unsettled: &[String],
) -> Option<HomeDowngradeGuard>
where
    F: FnMut(&str) -> Option<ChildObservation>,
{
    let current = StrictSemver::parse(current_version)?;
    let target = StrictSemver::parse(target_version)?;
    if target >= current {
        return Some(HomeDowngradeGuard {
            blocking: Vec::new(),
            unchecked: Vec::new(),
            unknown: Vec::new(),
        });
    }
    let mut blocking = Vec::new();
    let mut unchecked = Vec::new();
    let mut unknown = Vec::new();

    for link in links {
        let obs = observation_for(&link.id);
        let version = obs
            .as_ref()
            .and_then(|o| o.installed_version.clone())
            .filter(|v| !v.ends_with("+source"));
        let parsed = version.as_deref().and_then(StrictSemver::parse);
        let child = DowngradeChild {
            link_id: link.id.clone(),
            alias: link.alias.clone(),
            version,
            ocx_child: link.child_kind == Some(LinkChildKind::Ephemeral)
                || (link.child_kind.is_none()
                    && obs
                        .as_ref()
                        .is_some_and(|o| o.install_kind == InstallKind::OcxChild)),
            windows: link.remote_platform == Some(RemotePlatform::Windows),
            connects_itself: link.direction == LinkDirection::ClientInitiated,
        };
        let fresh = obs.as_ref().is_some_and(|o| {
            parse_iso8601_timestamp_ms(&o.observed_at).is_some_and(|at| {
                let age = now_ms.saturating_sub(at);
                (0..=DOWNGRADE_CHECK_MAX_AGE_MS).contains(&age)
            })
        });
        if parsed.as_ref().is_some_and(|v| v > &target) {
            blocking.push(child);
        } else if unsettled.iter().any(|id| id == &link.id) {
            unchecked.push(child);
        } else if link.direction == LinkDirection::ClientInitiated {
            if parsed.is_none() || !fresh {
                unknown.push(link.id.clone());
            }
        } else if parsed.is_none() || !fresh {
            unchecked.push(child);
        }
    }

    Some(HomeDowngradeGuard {
        blocking,
        unchecked,
        unknown,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn rollback_preserves_executable_permissions_on_posix() {
        let dir = std::env::temp_dir().join(format!(
            "ocx-replant-perms-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let plant = dir.join("ocx-child");
        let staged = dir.join("ocx-child.staged");
        let backup = dir.join("ocx-child.bak");
        let old_bytes = b"#!/bin/sh\necho old\n";
        let new_bytes = b"#!/bin/sh\necho new\n";
        fs::write(&plant, old_bytes).expect("write plant");
        fs::set_permissions(&plant, fs::Permissions::from_mode(0o755)).expect("chmod plant");
        fs::write(&staged, new_bytes).expect("write staged");
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).expect("chmod staged");

        let expected_new = hex_encode_lower(&sha256_bytes(new_bytes));
        let expected_old = hex_encode_lower(&sha256_bytes(old_bytes));
        let result =
            execute_replant_contract(&plant, &staged, &backup, &expected_new, true, |_, sha| {
                sha == expected_old
            });
        assert_eq!(
            result,
            ReplantSwapResult::RolledBack {
                restored_sha256: expected_old
            }
        );
        let restored_mode = fs::metadata(&plant)
            .expect("stat restored")
            .permissions()
            .mode();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(restored_mode & 0o777, 0o755);
    }
}
