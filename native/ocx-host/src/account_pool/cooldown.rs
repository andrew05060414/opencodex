//! Cooldown parsing, merging, user-clear epoch precedence, and disk persistence.
//!
//! Mirrors `src/providers/key-failover.ts`, `src/providers/api-key-cooldowns.ts`, and
//! `src/providers/api-key-cooldown-store.ts`. Enforces:
//! - Later timestamp wins when merging active holds for the same `(provider, key_id, generation)`.
//! - Explicit user clear beats any older record (per-account, per-provider, or global).
//! - `Retry-After: 0` is preserved (never replaced by the 60s default).
//! - 24h duration cap (`MAX_COOLDOWN_MS`).
//! - Unknown JSON fields are preserved across disk round-trips.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::file_store::{atomic_write_private_file, read_bounded_regular_file};
use crate::combo_cooldown::days_from_civil;

pub const DEFAULT_COOLDOWN_MS: u64 = 60_000;
pub const MAX_COOLDOWN_MS: u64 = 24 * 60 * 60_000;
const MAX_COOLDOWN_FILE_BYTES: usize = 2 * 1024 * 1024;

/// Parse HTTP `Retry-After` (delta-seconds or IMF-fixdate) capped at 24h.
/// When `preserve_zero` is `true`, `Retry-After: 0` (and past IMF-fixdates) return `Some(0)`.
/// When `preserve_zero` is `false`, zero/past values return `None` so callers fall back
/// to reset-derived or default cooldown policies instead of a 1ms cooldown.
pub fn parse_retry_after_ms(value: &str, now_ms: u64, preserve_zero: bool) -> Option<u64> {
    let text = value.trim();
    if text.is_empty() || text.len() > 128 {
        return None;
    }
    let numeric = text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && text.as_bytes()[0].is_ascii_digit()
        && text.matches('.').count() <= 1
        && !text.ends_with('.');
    if numeric {
        let secs: f64 = text.parse().ok()?;
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        if secs == 0.0 {
            return preserve_zero.then_some(0);
        }
        let ms = (secs * 1000.0).ceil().min(MAX_COOLDOWN_MS as f64) as u64;
        return Some(ms.max(1));
    }
    let at_secs = parse_imf_fixdate(text)?;
    let at_ms = u64::try_from(at_secs).ok()?.saturating_mul(1000);
    if at_ms <= now_ms {
        return preserve_zero.then_some(0);
    }
    Some(at_ms.saturating_sub(now_ms).min(MAX_COOLDOWN_MS))
}

fn parse_imf_fixdate(text: &str) -> Option<i64> {
    let parts: Vec<&str> = text.split(' ').collect();
    let [weekday, day, month, year, time, zone] = parts.as_slice() else {
        return None;
    };
    const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let weekday = weekday.strip_suffix(',')?;
    if !zone.eq_ignore_ascii_case("GMT")
        || !WEEKDAYS.iter().any(|w| weekday.eq_ignore_ascii_case(w))
    {
        return None;
    }
    let month = MONTHS.iter().position(|m| month.eq_ignore_ascii_case(m))? as i64 + 1;
    let day = fixed_digits(day, 2)?;
    let year = fixed_digits(year, 4)?;
    let clock = time.as_bytes();
    if clock.len() != 8 || clock[2] != b':' || clock[5] != b':' {
        return None;
    }
    let h = fixed_digits(&time[0..2], 2)?;
    let m = fixed_digits(&time[3..5], 2)?;
    let s = fixed_digits(&time[6..8], 2)?;
    let max_day = match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if year < 100 || !(1..=max_day).contains(&day) || h > 23 || m > 59 || s > 59 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + m * 60 + s)
}

fn fixed_digits(text: &str, len: usize) -> Option<i64> {
    if text.len() != len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CooldownRecord {
    pub provider: String,
    pub key_id: String,
    pub generation: String,
    pub cooldown_until: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_spent_until: Option<u64>,
    #[serde(default)]
    pub recorded_at: u64,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub all_epoch: u64,
    #[serde(default)]
    pub account_epoch: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedCooldownFile {
    version: u32,
    #[serde(default)]
    rows: Vec<CooldownRecord>,
    #[serde(default)]
    epochs: BTreeMap<String, u64>,
    #[serde(default)]
    all_epoch: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    account_epochs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    account_cleared_at: BTreeMap<String, u64>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

type CooldownKey = (String, String);

/// Cooldown store supporting monotonic later-timestamp merge, explicit user-clear epochs,
/// `Retry-After: 0` preservation, 24h cap, and unknown-field-preserving persistence.
#[derive(Debug, Default, Clone)]
pub struct CooldownStore {
    rows: BTreeMap<CooldownKey, CooldownRecord>,
    provider_epochs: BTreeMap<String, u64>,
    all_epoch: u64,
    account_epochs: BTreeMap<String, u64>,
    account_cleared_at: BTreeMap<String, u64>,
    file_extra: BTreeMap<String, Value>,
}

impl CooldownStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn clear_key(provider: &str, key_id: &str) -> String {
        format!("{provider}\0{key_id}")
    }

    /// Record a cooldown from an optional `Retry-After` header.
    /// Preserves `Retry-After: 0` as a 0ms wait (never falls back to 60s) and caps at 24h.
    pub fn record_from_retry_after(
        &mut self,
        provider: &str,
        key_id: &str,
        generation: &str,
        retry_after: Option<&str>,
        quota_spent: bool,
        now_ms: u64,
    ) -> u64 {
        let delay = retry_after
            .and_then(|raw| parse_retry_after_ms(raw, now_ms, true))
            .unwrap_or(DEFAULT_COOLDOWN_MS)
            .min(MAX_COOLDOWN_MS);
        let until = now_ms.saturating_add(delay);
        self.record_until(provider, key_id, generation, until, quota_spent, now_ms);
        until
    }

    /// Record a hold until `cooldown_until_ms` (capped at `now_ms + 24h`), merging so the
    /// later timestamp wins for the same credential generation.
    pub fn record_until(
        &mut self,
        provider: &str,
        key_id: &str,
        generation: &str,
        cooldown_until_ms: u64,
        quota_spent: bool,
        now_ms: u64,
    ) {
        let capped_until = cooldown_until_ms.min(now_ms.saturating_add(MAX_COOLDOWN_MS));
        let epoch = self.provider_epochs.get(provider).copied().unwrap_or(0);
        let ckey = Self::clear_key(provider, key_id);
        let account_epoch = self.account_epochs.get(&ckey).copied().unwrap_or(0);
        let incoming = CooldownRecord {
            provider: provider.to_owned(),
            key_id: key_id.to_owned(),
            generation: generation.to_owned(),
            cooldown_until: capped_until,
            quota_spent_until: quota_spent.then_some(capped_until),
            recorded_at: now_ms,
            epoch,
            all_epoch: self.all_epoch,
            account_epoch,
            extra: BTreeMap::new(),
        };
        self.merge_record(incoming, now_ms);
    }

    /// Merge an incoming or disk-loaded cooldown record.
    /// - Explicit user clear (higher `all_epoch`, `provider_epoch`, `account_epoch`, or
    ///   newer `account_cleared_at` for un-epoched legacy records) strictly beats older records.
    /// - Between two live records of the same generation, the later timestamp wins.
    /// - Across generations, an older `recorded_at` never overwrites a newer generation.
    pub fn merge_record(&mut self, mut incoming: CooldownRecord, now_ms: u64) -> bool {
        let max_until = now_ms.saturating_add(MAX_COOLDOWN_MS);
        incoming.cooldown_until = incoming.cooldown_until.min(max_until);
        incoming.quota_spent_until = incoming
            .quota_spent_until
            .map(|ts| ts.min(incoming.cooldown_until));

        let provider_epoch = self
            .provider_epochs
            .get(&incoming.provider)
            .copied()
            .unwrap_or(0);
        if incoming.all_epoch < self.all_epoch || incoming.epoch < provider_epoch {
            return false;
        }
        let ckey = Self::clear_key(&incoming.provider, &incoming.key_id);
        let cur_account_epoch = self.account_epochs.get(&ckey).copied().unwrap_or(0);
        if incoming.account_epoch < cur_account_epoch {
            return false;
        }
        if incoming.account_epoch == 0
            && let Some(&cleared_at) = self.account_cleared_at.get(&ckey)
            && incoming.recorded_at <= cleared_at
        {
            return false;
        }
        let key = (incoming.provider.clone(), incoming.key_id.clone());
        match self.rows.get(&key) {
            Some(prior) if prior.generation == incoming.generation => {
                let winner_until = prior.cooldown_until.max(incoming.cooldown_until);
                let winner_recorded = prior.recorded_at.max(incoming.recorded_at);
                let winner_quota = match (prior.quota_spent_until, incoming.quota_spent_until) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
                .filter(|&ts| ts > now_ms || ts == winner_until);
                let mut merged_extra = prior.extra.clone();
                for (k, v) in incoming.extra {
                    merged_extra.insert(k, v);
                }
                self.rows.insert(
                    key,
                    CooldownRecord {
                        provider: incoming.provider,
                        key_id: incoming.key_id,
                        generation: incoming.generation,
                        cooldown_until: winner_until,
                        quota_spent_until: winner_quota,
                        recorded_at: winner_recorded,
                        epoch: prior.epoch.max(incoming.epoch),
                        all_epoch: prior.all_epoch.max(incoming.all_epoch),
                        account_epoch: prior.account_epoch.max(incoming.account_epoch),
                        extra: merged_extra,
                    },
                );
            }
            Some(prior)
                if incoming.recorded_at < prior.recorded_at
                    && incoming.account_epoch <= prior.account_epoch =>
            {
                return false;
            }
            _ => {
                self.rows.insert(key, incoming);
            }
        }
        true
    }

    pub fn is_cooled(&self, provider: &str, key_id: &str, now_ms: u64) -> bool {
        self.cooldown_until(provider, key_id, now_ms).is_some()
    }

    pub fn cooldown_until(&self, provider: &str, key_id: &str, now_ms: u64) -> Option<u64> {
        let row = self.rows.get(&(provider.to_owned(), key_id.to_owned()))?;
        (row.cooldown_until > now_ms).then_some(row.cooldown_until)
    }

    pub fn get(&self, provider: &str, key_id: &str) -> Option<&CooldownRecord> {
        self.rows.get(&(provider.to_owned(), key_id.to_owned()))
    }

    /// Explicit user clear for one account; bumps per-account epoch so older records never
    /// revive, while allowing a fresh local cooldown even at the same millisecond.
    pub fn clear_account(&mut self, provider: &str, key_id: &str, now_ms: u64) -> bool {
        let ckey = Self::clear_key(provider, key_id);
        let acc_epoch = self.account_epochs.entry(ckey.clone()).or_insert(0);
        *acc_epoch = acc_epoch.saturating_add(1);
        let entry = self.account_cleared_at.entry(ckey).or_insert(0);
        *entry = (*entry).max(now_ms);
        self.rows
            .remove(&(provider.to_owned(), key_id.to_owned()))
            .is_some()
    }

    /// Explicit user clear for one provider; bumps provider epoch so older records never revive.
    pub fn clear_provider(&mut self, provider: &str) {
        let epoch = self.provider_epochs.entry(provider.to_owned()).or_insert(0);
        *epoch = epoch.saturating_add(1);
        self.rows.retain(|(p, _), _| p != provider);
    }

    /// Explicit user clear for all providers; bumps `all_epoch`.
    pub fn clear_all(&mut self) {
        self.all_epoch = self.all_epoch.saturating_add(1);
        self.rows.clear();
    }

    pub fn save_to_path(&self, path: &Path, now_ms: u64) -> io::Result<()> {
        let rows: Vec<CooldownRecord> = self
            .rows
            .values()
            .filter(|r| r.cooldown_until > now_ms)
            .cloned()
            .collect();
        let file = PersistedCooldownFile {
            version: 1,
            rows,
            epochs: self.provider_epochs.clone(),
            all_epoch: self.all_epoch,
            account_epochs: self.account_epochs.clone(),
            account_cleared_at: self.account_cleared_at.clone(),
            extra: self.file_extra.clone(),
        };
        let encoded =
            serde_json::to_vec(&file).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private_file(path, &encoded)
    }

    pub fn load_and_merge_from_path(&mut self, path: &Path, now_ms: u64) -> io::Result<usize> {
        let bytes = match read_bounded_regular_file(path, MAX_COOLDOWN_FILE_BYTES) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let parsed: PersistedCooldownFile = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.version != 1 {
            return Ok(0);
        }
        for (k, v) in parsed.extra {
            self.file_extra.entry(k).or_insert(v);
        }
        if parsed.all_epoch > self.all_epoch {
            self.all_epoch = parsed.all_epoch;
            self.rows.retain(|_, r| r.all_epoch >= self.all_epoch);
        }
        for (provider, epoch) in parsed.epochs {
            let cur = self.provider_epochs.entry(provider.clone()).or_insert(0);
            if epoch > *cur {
                *cur = epoch;
                self.rows
                    .retain(|(p, _), r| p != &provider || r.epoch >= epoch);
            }
        }
        for (ckey, acc_epoch) in parsed.account_epochs {
            let cur = self.account_epochs.entry(ckey.clone()).or_insert(0);
            if acc_epoch > *cur {
                *cur = acc_epoch;
                if let Some((p, k)) = ckey.split_once('\0')
                    && self
                        .rows
                        .get(&(p.to_owned(), k.to_owned()))
                        .is_some_and(|r| r.account_epoch < acc_epoch)
                {
                    self.rows.remove(&(p.to_owned(), k.to_owned()));
                }
            }
        }
        for (ckey, cleared_at) in parsed.account_cleared_at {
            let cur = self.account_cleared_at.entry(ckey.clone()).or_insert(0);
            if cleared_at > *cur {
                *cur = cleared_at;
                if let Some((p, k)) = ckey.split_once('\0')
                    && self
                        .rows
                        .get(&(p.to_owned(), k.to_owned()))
                        .is_some_and(|r| r.account_epoch == 0 && r.recorded_at <= cleared_at)
                {
                    self.rows.remove(&(p.to_owned(), k.to_owned()));
                }
            }
        }
        let mut merged = 0;
        for row in parsed.rows {
            if row.cooldown_until <= now_ms {
                continue;
            }
            if self.merge_record(row, now_ms) {
                merged += 1;
            }
        }
        Ok(merged)
    }
}
