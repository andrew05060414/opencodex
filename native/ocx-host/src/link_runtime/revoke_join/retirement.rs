use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::super::fs_io::{
    PrivateFsError, csprng_hex, ensure_private_dir, read_private_utf8_bounded, reject_symlink,
    write_private_file_atomic,
};
use super::super::store::{LinkRecord, LinkStore, validate_and_normalize_store};
use super::super::validation::{is_valid_link_id, is_valid_sha256_hex};
use super::is_valid_operation_id;

const RETIREMENT_VERSION: u32 = 1;
const MAX_RETIREMENT_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkRetirementMode {
    Force,
    Disconnect,
    Purge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinkRetirement {
    pub version: u32,
    pub link: LinkRecord,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<LinkRetirementMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub former_owner: Option<String>,
}

#[derive(Debug)]
pub enum LinkRetirementError {
    InvalidLinkId,
    InvalidRecord(String),
    AlreadyClaimed,
    LinkIdentityChanged,
    Fs(PrivateFsError),
}

impl fmt::Display for LinkRetirementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLinkId => write!(f, "invalid link id for retirement receipt"),
            Self::InvalidRecord(msg) => write!(f, "invalid retirement receipt: {msg}"),
            Self::AlreadyClaimed => write!(f, "link retirement already claimed"),
            Self::LinkIdentityChanged => write!(f, "link identity changed"),
            Self::Fs(err) => write!(f, "retirement receipt I/O error: {err}"),
        }
    }
}

impl std::error::Error for LinkRetirementError {}

impl From<PrivateFsError> for LinkRetirementError {
    fn from(err: PrivateFsError) -> Self {
        Self::Fs(err)
    }
}

pub fn retirement_path_for(link_dir: &Path, link_id: &str) -> Result<PathBuf, LinkRetirementError> {
    if !is_valid_link_id(link_id) {
        return Err(LinkRetirementError::InvalidLinkId);
    }
    Ok(link_dir.join(format!("retirement-{link_id}.json")))
}

fn validate_and_normalize_retirement(
    mut rec: LinkRetirement,
    expected_id: &str,
) -> Result<LinkRetirement, LinkRetirementError> {
    if rec.version != RETIREMENT_VERSION {
        return Err(LinkRetirementError::InvalidRecord(
            "unsupported version".to_owned(),
        ));
    }
    if !is_valid_sha256_hex(&rec.nonce) {
        return Err(LinkRetirementError::InvalidRecord(
            "invalid nonce".to_owned(),
        ));
    }
    if let Some(op_id) = &rec.operation_id
        && !is_valid_operation_id(op_id)
    {
        return Err(LinkRetirementError::InvalidRecord(
            "invalid operationId".to_owned(),
        ));
    }
    if let Some(former) = &rec.former_owner
        && (!is_valid_operation_id(former) || rec.operation_id.is_some())
    {
        return Err(LinkRetirementError::InvalidRecord(
            "invalid formerOwner".to_owned(),
        ));
    }
    let synthetic = LinkStore {
        version: 1,
        listener_port: None,
        links: vec![rec.link.clone()],
    };
    let normalized = validate_and_normalize_store(&synthetic)
        .map_err(|e| LinkRetirementError::InvalidRecord(e.to_string()))?;
    let norm_link = normalized
        .links
        .into_iter()
        .next()
        .ok_or_else(|| LinkRetirementError::InvalidRecord("missing link".to_owned()))?;
    if norm_link.id != expected_id {
        return Err(LinkRetirementError::InvalidRecord(
            "retirement id mismatch".to_owned(),
        ));
    }
    rec.link = norm_link;
    Ok(rec)
}

/// Missing receipt returns `Ok(None)`; damaged or malformed receipt returns an error.
pub fn read_link_retirement(
    link_dir: &Path,
    link_id: &str,
) -> Result<Option<LinkRetirement>, LinkRetirementError> {
    let path = retirement_path_for(link_dir, link_id)?;
    let Some((text, _)) = read_private_utf8_bounded(&path, MAX_RETIREMENT_BYTES)? else {
        return Ok(None);
    };
    let rec: LinkRetirement = serde_json::from_str(&text)
        .map_err(|e| LinkRetirementError::InvalidRecord(e.to_string()))?;
    let norm = validate_and_normalize_retirement(rec, link_id)?;
    Ok(Some(norm))
}

/// Lists all readable retirement receipts in `link_dir`. Returns `(receipts, had_unreadable)` so
/// journal pruning fails closed whenever any receipt on disk is damaged/unreadable.
pub fn list_retirement_receipts(link_dir: &Path) -> (Vec<LinkRetirement>, bool) {
    let Ok(entries) = fs::read_dir(link_dir) else {
        return (Vec::new(), false);
    };
    let mut receipts = Vec::new();
    let mut had_unreadable = false;
    for entry in entries {
        let Ok(entry) = entry else {
            had_unreadable = true;
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("retirement-") else {
            continue;
        };
        let Some(link_id) = rest.strip_suffix(".json") else {
            continue;
        };
        match read_link_retirement(link_dir, link_id) {
            Ok(Some(rec)) => receipts.push(rec),
            Ok(None) => {}
            Err(_) => had_unreadable = true,
        }
    }
    (receipts, had_unreadable)
}

struct TempCleanup(PathBuf);
impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Claims a retirement receipt atomically: writes a private `0600` temp file + `sync_all`,
/// publishes via exclusive `fs::hard_link` (never overwriting an existing or damaged receipt
/// and never leaving a truncated 0-byte receipt on crash), removes temp, and syncs parent dir.
pub fn claim_link_retirement(
    link_dir: &Path,
    link: &LinkRecord,
    current_store: &LinkStore,
    mode: Option<LinkRetirementMode>,
    operation_id: Option<&str>,
) -> Result<LinkRetirement, LinkRetirementError> {
    let path = retirement_path_for(link_dir, &link.id)?;
    if read_link_retirement(link_dir, &link.id)?.is_some() {
        return Err(LinkRetirementError::AlreadyClaimed);
    }
    let Some(current) = current_store.links.iter().find(|item| item.id == link.id) else {
        return Err(LinkRetirementError::LinkIdentityChanged);
    };
    if current != link {
        return Err(LinkRetirementError::LinkIdentityChanged);
    }
    let nonce = csprng_hex(32)?;
    let receipt = validate_and_normalize_retirement(
        LinkRetirement {
            version: RETIREMENT_VERSION,
            link: link.clone(),
            nonce,
            mode,
            operation_id: operation_id.map(ToOwned::to_owned),
            former_owner: None,
        },
        &link.id,
    )?;
    ensure_private_dir(link_dir)?;
    reject_symlink(&path)?;
    let mut json = serde_json::to_string_pretty(&receipt)
        .map_err(|e| LinkRetirementError::InvalidRecord(e.to_string()))?;
    json.push('\n');

    let tmp_path = link_dir.join(format!(".retirement-{}.{}.tmp", link.id, csprng_hex(8)?));
    let _cleanup = TempCleanup(tmp_path.clone());
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|e| LinkRetirementError::Fs(PrivateFsError::Io(e)))?;
    file.write_all(json.as_bytes())
        .map_err(|e| LinkRetirementError::Fs(PrivateFsError::Io(e)))?;
    file.sync_all()
        .map_err(|e| LinkRetirementError::Fs(PrivateFsError::Io(e)))?;
    drop(file);

    match fs::hard_link(&tmp_path, &path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(LinkRetirementError::AlreadyClaimed);
        }
        Err(err) => return Err(LinkRetirementError::Fs(PrivateFsError::Io(err))),
    }
    #[cfg(unix)]
    {
        if let Ok(dir_file) = File::open(link_dir) {
            let _ = dir_file.sync_all();
        }
    }
    Ok(receipt)
}

/// Transfers ownership of an owned receipt for a plain `--force` takeover by moving
/// `operation_id` into `former_owner` before force mutates anything.
pub fn disown_link_retirement(
    link_dir: &Path,
    expected: &LinkRetirement,
) -> Result<Option<LinkRetirement>, LinkRetirementError> {
    let Some(current) = read_link_retirement(link_dir, &expected.link.id)? else {
        return Ok(None);
    };
    if current.nonce != expected.nonce || current.link != expected.link {
        return Ok(None);
    }
    let Some(former) = current.operation_id.clone() else {
        return Ok(Some(current));
    };
    let next = validate_and_normalize_retirement(
        LinkRetirement {
            operation_id: None,
            former_owner: Some(former),
            ..current
        },
        &expected.link.id,
    )?;
    let mut json = serde_json::to_string_pretty(&next)
        .map_err(|e| LinkRetirementError::InvalidRecord(e.to_string()))?;
    json.push('\n');
    let path = retirement_path_for(link_dir, &expected.link.id)?;
    write_private_file_atomic(&path, json.as_bytes())?;
    Ok(Some(next))
}

/// Undoes `disown_link_retirement` if the plain `--force` takeover stopped before committing.
pub fn reown_link_retirement(
    link_dir: &Path,
    expected: &LinkRetirement,
    operation_id: &str,
) -> Result<bool, LinkRetirementError> {
    let Some(current) = read_link_retirement(link_dir, &expected.link.id)? else {
        return Ok(false);
    };
    if current.nonce != expected.nonce
        || current.link != expected.link
        || current.operation_id.is_some()
    {
        return Ok(false);
    }
    let next = validate_and_normalize_retirement(
        LinkRetirement {
            operation_id: Some(operation_id.to_owned()),
            former_owner: None,
            ..current
        },
        &expected.link.id,
    )?;
    let mut json = serde_json::to_string_pretty(&next)
        .map_err(|e| LinkRetirementError::InvalidRecord(e.to_string()))?;
    json.push('\n');
    let path = retirement_path_for(link_dir, &expected.link.id)?;
    write_private_file_atomic(&path, json.as_bytes())?;
    Ok(true)
}

/// Clears only the exact receipt previously claimed, and only when `safe_to_clear` confirms the
/// link record has already been removed from `links.json`.
pub fn clear_link_retirement<F>(
    link_dir: &Path,
    expected: &LinkRetirement,
    safe_to_clear: F,
) -> Result<bool, LinkRetirementError>
where
    F: FnOnce() -> bool,
{
    let Some(current) = read_link_retirement(link_dir, &expected.link.id)? else {
        return Ok(false);
    };
    if current.nonce != expected.nonce || current.link != expected.link || !safe_to_clear() {
        return Ok(false);
    }
    let path = retirement_path_for(link_dir, &expected.link.id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(LinkRetirementError::Fs(PrivateFsError::Io(err))),
    }
}
