use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::super::fs_io::{PrivateFsError, read_private_utf8_bounded, write_private_file_atomic};
use super::super::validation::parse_iso8601_timestamp_ms;

pub const DISCONNECT_RECEIPT_DIR: &str = "desktop-remote";
pub const DISCONNECT_RECEIPT_FILE: &str = "disconnect.json";
pub const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectPhase {
    Prepared,
    DesktopRestored,
    CatalogSettled,
    RemovingToken,
    TokenRemoved,
    ClearingConnection,
    ConnectionCleared,
    Complete,
}

impl DisconnectPhase {
    fn rank(self) -> u8 {
        match self {
            Self::Prepared => 0,
            Self::DesktopRestored => 1,
            Self::CatalogSettled => 2,
            Self::RemovingToken => 3,
            Self::TokenRemoved => 4,
            Self::ClearingConnection => 5,
            Self::ConnectionCleared => 6,
            Self::Complete => 7,
        }
    }

    pub fn is_valid_step_from(self, previous: Self) -> bool {
        self.rank() == previous.rank() || self.rank() == previous.rank().saturating_add(1)
    }
}

/// Exact strict 3-field `DesktopRemoteOwner` matching TS `src/claude/desktop-remote-store-state.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopRemoteOwner {
    pub server_url: String,
    pub api_key_id: String,
    pub connected_at: String,
}

impl DesktopRemoteOwner {
    pub fn same_owner(&self, other: &Self) -> bool {
        self.server_url == other.server_url
            && self.api_key_id == other.api_key_id
            && self.connected_at == other.connected_at
    }

    pub fn validate(&self) -> bool {
        if self.api_key_id.is_empty() || self.api_key_id.len() > 256 {
            return false;
        }
        if parse_iso8601_timestamp_ms(&self.connected_at).is_none() {
            return false;
        }
        is_canonical_http_origin(&self.server_url)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CatalogAfterState {
    Absent,
    File { fingerprint: String },
}

/// Exact TS `DesktopDisconnectReceipt` stored at `<config_dir>/desktop-remote/disconnect.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DisconnectReceipt {
    pub version: u32,
    pub owner: DesktopRemoteOwner,
    pub token_fingerprint: String,
    pub keep_catalog: bool,
    pub phase: DisconnectPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_after_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_after: Option<CatalogAfterState>,
}

pub fn disconnect_receipt_path(config_dir: &Path) -> PathBuf {
    config_dir
        .join(DISCONNECT_RECEIPT_DIR)
        .join(DISCONNECT_RECEIPT_FILE)
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_canonical_http_origin(value: &str) -> bool {
    let rest = if let Some(r) = value.strip_prefix("http://") {
        r
    } else if let Some(r) = value.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains('/')
        && !rest.contains('@')
        && !rest.contains('?')
        && !rest.contains('#')
        && !rest.bytes().any(|b| b.is_ascii_whitespace() || b < 0x20)
}

pub fn validate_disconnect_receipt(receipt: &DisconnectReceipt) -> Result<(), PrivateFsError> {
    let invalid = |msg: &str| {
        PrivateFsError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            msg.to_owned(),
        ))
    };
    if receipt.version != 1 {
        return Err(invalid("unsupported disconnect receipt version"));
    }
    if !receipt.owner.validate() {
        return Err(invalid("invalid disconnect receipt owner"));
    }
    if !is_lower_hex_64(&receipt.token_fingerprint) {
        return Err(invalid("invalid disconnect receipt tokenFingerprint"));
    }
    if let Some(fp) = &receipt.desktop_after_fingerprint
        && !is_lower_hex_64(fp)
    {
        return Err(invalid(
            "invalid disconnect receipt desktopAfterFingerprint",
        ));
    }
    if let Some(CatalogAfterState::File { fingerprint }) = &receipt.catalog_after
        && !is_lower_hex_64(fingerprint)
    {
        return Err(invalid(
            "invalid disconnect receipt catalogAfter fingerprint",
        ));
    }
    Ok(())
}

pub fn read_disconnect_receipt(
    config_dir: &Path,
) -> Result<Option<DisconnectReceipt>, PrivateFsError> {
    let path = disconnect_receipt_path(config_dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if (meta.permissions().mode() & 0o077) != 0 {
                    return Err(PrivateFsError::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "disconnect receipt has non-private permissions",
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(PrivateFsError::Io(err)),
        }
    }
    let Some((text, _)) = read_private_utf8_bounded(&path, MAX_RECEIPT_BYTES)? else {
        return Ok(None);
    };
    let receipt: DisconnectReceipt = serde_json::from_str(&text).map_err(|err| {
        PrivateFsError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("malformed receipt: {err}"),
        ))
    })?;
    validate_disconnect_receipt(&receipt)?;
    Ok(Some(receipt))
}

pub fn write_disconnect_receipt(
    config_dir: &Path,
    receipt: &DisconnectReceipt,
) -> Result<(), PrivateFsError> {
    validate_disconnect_receipt(receipt)?;
    let mut json = serde_json::to_string_pretty(receipt).map_err(|err| {
        PrivateFsError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    })?;
    json.push('\n');
    if json.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(PrivateFsError::FileTooLarge {
            path: disconnect_receipt_path(config_dir),
            limit: MAX_RECEIPT_BYTES,
        });
    }
    write_private_file_atomic(&disconnect_receipt_path(config_dir), json.as_bytes())?;
    Ok(())
}

pub fn remove_disconnect_receipt(config_dir: &Path) -> Result<(), PrivateFsError> {
    match fs::remove_file(disconnect_receipt_path(config_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(PrivateFsError::Io(err)),
    }
}
