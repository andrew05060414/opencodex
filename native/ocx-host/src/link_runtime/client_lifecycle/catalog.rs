use super::super::crypto_codec::{base64url_encode_no_pad, hex_encode_lower};
use super::super::fs_io::sha256_bytes;
use super::teardown::DesktopStoreInspection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogSnapshot {
    Absent,
    File { body: String, fingerprint: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogRestoreOutcome {
    Restored,
    Removed,
    Absent,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenRemoveOutcome {
    Removed,
    Absent,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedCatalog {
    /// Unpadded base64url SHA-256 matching TS `client.catalogFingerprint`.
    pub applied_fingerprint: String,
    /// Standard padded base64 matching TS `client.priorCatalog`.
    pub prior_catalog: String,
    pub etag: String,
}

/// Worker boundary contract for ALL client-owned local file edits (Codex config/journal,
/// Claude Desktop remote store, local model catalog, route-intent integrations, token file).
pub trait ClientFileEditWorker {
    fn read_local_catalog(&self) -> Result<Option<String>, String>;
    fn write_local_catalog(&mut self, body: &str) -> Result<(), String>;
    fn remove_local_catalog(&mut self) -> Result<(), String>;
    fn cleanup_route_intent(&mut self, link_id: &str) -> Result<(), String>;
    fn restore_codex_config(&mut self, api_key_id: &str) -> Result<(), String>;
    fn inspect_desktop_store(&self) -> DesktopStoreInspection;
    fn restore_desktop_store(&mut self) -> Result<Option<String>, String>;
    fn finish_desktop_cleanup(&mut self) -> Result<(), String>;
    /// Inspects current service token SHA-256 hex without mutating (`None` if absent).
    fn read_service_token_fingerprint(&self) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Removes service token only if its SHA-256 hex equals `expected_fingerprint`.
    fn remove_service_token_if_owned(
        &mut self,
        expected_fingerprint: &str,
    ) -> Result<TokenRemoveOutcome, String>;
    /// Best-effort Hub relay lease revocation hook during disconnect.
    fn revoke_hub_relay_lease(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn clear_client_connection_state(&mut self) -> Result<(), String>;
}

/// Unpadded base64url SHA-256 matching TS `client.catalogFingerprint`.
pub fn catalog_fingerprint_base64url(bytes: &[u8]) -> String {
    base64url_encode_no_pad(&sha256_bytes(bytes))
}

/// Lowercase 64-hex SHA-256 matching TS `CatalogSnapshot.fingerprint` & `catalogAfter.fingerprint`.
pub fn catalog_digest_hex(bytes: &[u8]) -> String {
    hex_encode_lower(&sha256_bytes(bytes))
}

/// Standard padded base64 encoding (RFC 4648) matching TS `Buffer.toString("base64")`.
pub fn standard_base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Standard base64 decoding (RFC 4648, tolerating padded or unpadded standard base64).
pub fn standard_base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let trimmed = bytes
        .strip_suffix(b"==")
        .unwrap_or_else(|| bytes.strip_suffix(b"=").unwrap_or(bytes));
    if bytes.len() != trimmed.len() && !bytes.len().is_multiple_of(4) {
        return None;
    }
    if trimmed.len() % 4 == 1 {
        return None;
    }
    let decode_val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((trimmed.len() * 3) / 4);
    let mut idx = 0;
    while idx < trimmed.len() {
        let rem = trimmed.len() - idx;
        let v0 = decode_val(trimmed[idx])?;
        let v1 = decode_val(trimmed[idx + 1])?;
        out.push((v0 << 2) | (v1 >> 4));
        if rem >= 3 {
            let v2 = decode_val(trimmed[idx + 2])?;
            out.push((v1 << 4) | (v2 >> 2));
            if rem >= 4 {
                let v3 = decode_val(trimmed[idx + 3])?;
                out.push((v2 << 6) | v3);
            } else if (v2 & 0x03) != 0 {
                return None;
            }
        } else if (v1 & 0x0f) != 0 {
            return None;
        }
        idx += 4;
    }
    Some(out)
}

/// Ownership-verified catalog sync and restoration through `ClientFileEditWorker`.
#[derive(Debug, Default, Clone)]
pub struct ClientCatalogSync {
    last_etag: Option<String>,
    last_fingerprint: Option<String>,
}

impl ClientCatalogSync {
    pub fn last_etag(&self) -> Option<&str> {
        self.last_etag.as_deref()
    }

    pub fn last_fingerprint(&self) -> Option<&str> {
        self.last_fingerprint.as_deref()
    }

    pub fn snapshot(worker: &dyn ClientFileEditWorker) -> Result<CatalogSnapshot, String> {
        match worker.read_local_catalog()? {
            None => Ok(CatalogSnapshot::Absent),
            Some(body) => {
                let fingerprint = catalog_digest_hex(body.as_bytes());
                Ok(CatalogSnapshot::File { body, fingerprint })
            }
        }
    }

    pub fn apply_remote_catalog(
        &mut self,
        remote_catalog_json: &str,
        etag: &str,
        worker: &mut dyn ClientFileEditWorker,
    ) -> Result<AppliedCatalog, String> {
        let _: serde_json::Value = serde_json::from_str(remote_catalog_json)
            .map_err(|err| format!("invalid remote catalog JSON: {err}"))?;
        let prior_catalog = match worker.read_local_catalog()? {
            None => String::new(),
            Some(prior) => standard_base64_encode(prior.as_bytes()),
        };
        worker.write_local_catalog(remote_catalog_json)?;
        let applied_fingerprint = catalog_fingerprint_base64url(remote_catalog_json.as_bytes());
        self.last_etag = Some(etag.to_owned());
        self.last_fingerprint = Some(applied_fingerprint.clone());
        Ok(AppliedCatalog {
            applied_fingerprint,
            prior_catalog,
            etag: etag.to_owned(),
        })
    }

    /// Restores the catalog from before connect; refuses with `Changed` if the user edited it.
    /// `expected_fingerprint` is unpadded base64url SHA-256 (TS `client.catalogFingerprint`);
    /// `prior_catalog` is standard padded base64 (TS `client.priorCatalog`).
    pub fn restore_prior_catalog(
        expected_fingerprint: Option<&str>,
        prior_catalog: Option<&str>,
        worker: &mut dyn ClientFileEditWorker,
    ) -> Result<CatalogRestoreOutcome, String> {
        let current = Self::snapshot(worker)?;
        let CatalogSnapshot::File {
            body, fingerprint, ..
        } = current
        else {
            return Ok(CatalogRestoreOutcome::Absent);
        };
        if let Some(prior_b64) = prior_catalog
            && !prior_b64.is_empty()
            && let Some(prior_bytes) = standard_base64_decode(prior_b64)
            && catalog_digest_hex(&prior_bytes) == fingerprint
        {
            return Ok(CatalogRestoreOutcome::Restored);
        }
        let current_b64url = catalog_fingerprint_base64url(body.as_bytes());
        if expected_fingerprint != Some(current_b64url.as_str()) {
            return Ok(CatalogRestoreOutcome::Changed);
        }
        match prior_catalog {
            Some(b64) if !b64.is_empty() => {
                let bytes = standard_base64_decode(b64)
                    .ok_or_else(|| "corrupt prior catalog encoding".to_owned())?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| "prior catalog is not valid UTF-8".to_owned())?;
                worker.write_local_catalog(&text)?;
                Ok(CatalogRestoreOutcome::Restored)
            }
            _ => {
                worker.remove_local_catalog()?;
                Ok(CatalogRestoreOutcome::Removed)
            }
        }
    }
}
