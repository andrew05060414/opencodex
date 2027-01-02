//! Anthropic OAuth account pool router (`anthropic` Pool 1 and isolated `anthropic2` Pool 2).
//!
//! Mirrors `src/oauth/{anthropic-routing,anthropic-routing-health,anthropic-model-quota}.ts`.
//! Policy, rate-limit classification, and scoring helpers live in [`super::anthropic_policy`].

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

pub use super::anthropic_policy::{
    ANTHROPIC_ACCOUNT_REFUSAL_COOLDOWN_MS, ANTHROPIC_DEFAULT_COOLDOWN_MS,
    ANTHROPIC_PASSIVE_FAMILY_MAX_AGE_MS, ANTHROPIC_POOL_MAX_FAILOVERS_PER_REQUEST,
    ANTHROPIC_PROVEN_SPENT_WINDOW_MAX_ACCOUNTS, ANTHROPIC_REFRESH_SKEW_MS,
    ANTHROPIC_SHORT_RETRY_MS, ANTHROPIC_UNKNOWN_USAGE_SCORE, AnthropicAccountQuota,
    AnthropicCredentialSource, AnthropicInstance, AnthropicModelFamily, AnthropicQuotaWindow,
    AnthropicRateLimitHeaders, AnthropicRateLimitKind, anthropic_effective_failover_limit,
    anthropic_model_family, anthropic_quota_exhausted, classify_anthropic_429,
    compute_anthropic_usage_score, has_explicit_anthropic_window_rejection,
};
use super::anthropic_policy::{parse_unified_reset_ms, quota_has_known_usage};
use super::cooldown::parse_retry_after_ms;
use super::policy::select_priority_tier;

#[derive(Debug, Clone, PartialEq)]
pub struct AnthropicAccount {
    pub id: String,
    pub instance: AnthropicInstance,
    pub credential_source: AnthropicCredentialSource,
    pub credential_generation: String,
    pub expires_at_ms: u64,
    pub paused: bool,
    pub needs_reauth: bool,
    pub priority: i32,
    pub quota: Option<AnthropicAccountQuota>,
}

impl AnthropicAccount {
    pub fn can_refresh(&self, active_account_id: Option<&str>, is_background: bool) -> bool {
        if self.paused {
            return false;
        }
        if self.credential_source != AnthropicCredentialSource::LocalCli {
            return true;
        }
        if self.instance == AnthropicInstance::Pool2 || is_background {
            return false;
        }
        active_account_id == Some(self.id.as_str())
    }

    /// Local CLI credential accounts are strictly excluded from background requests
    /// and unconditionally excluded from `anthropic2` (Pool 2).
    pub fn is_credential_usable(
        &self,
        active_account_id: Option<&str>,
        is_background: bool,
        now_ms: u64,
    ) -> bool {
        if self.paused || self.needs_reauth {
            return false;
        }
        if self.credential_source != AnthropicCredentialSource::LocalCli {
            return true;
        }
        if self.instance == AnthropicInstance::Pool2 || is_background {
            return false;
        }
        self.can_refresh(active_account_id, false)
            || self.expires_at_ms > now_ms.saturating_add(ANTHROPIC_REFRESH_SKEW_MS)
    }
}

pub fn anthropic_model_exhausted(account: &AnthropicAccount, model: Option<&str>) -> bool {
    anthropic_quota_exhausted(account.quota.as_ref(), model)
}

pub fn anthropic_usage_score(
    account: &AnthropicAccount,
    model: Option<&str>,
    window: AnthropicQuotaWindow,
) -> f64 {
    compute_anthropic_usage_score(account.quota.as_ref(), model, window)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FamilyRejection {
    generation: String,
    seen_at_ms: u64,
    reset_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountCooldown {
    until_ms: u64,
    status: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RatePause {
    until_ms: u64,
    generation: String,
}

#[derive(Debug, Clone)]
pub struct AnthropicPoolRouter {
    instance: AnthropicInstance,
    cooldowns: BTreeMap<String, AccountCooldown>,
    rate_pauses: BTreeMap<String, RatePause>,
    family_rejections: BTreeMap<(String, AnthropicModelFamily), FamilyRejection>,
}

impl AnthropicPoolRouter {
    pub fn new(instance: AnthropicInstance) -> Self {
        Self {
            instance,
            cooldowns: BTreeMap::new(),
            rate_pauses: BTreeMap::new(),
            family_rejections: BTreeMap::new(),
        }
    }

    pub fn instance(&self) -> AnthropicInstance {
        self.instance
    }

    pub fn observe_family_rejection(
        &mut self,
        account_id: &str,
        generation: &str,
        family: AnthropicModelFamily,
        reset_at_ms: Option<u64>,
        now_ms: u64,
    ) {
        self.family_rejections.insert(
            (account_id.to_owned(), family),
            FamilyRejection {
                generation: generation.to_owned(),
                seen_at_ms: now_ms,
                reset_at_ms,
            },
        );
    }

    pub fn clear_family_rejection(&mut self, account_id: &str, model: Option<&str>) {
        if let Some(family) = anthropic_model_family(model) {
            self.family_rejections
                .remove(&(account_id.to_owned(), family));
        }
    }

    pub fn is_family_rejected(
        &self,
        account: &AnthropicAccount,
        model: Option<&str>,
        now_ms: u64,
    ) -> bool {
        let Some(family) = anthropic_model_family(model) else {
            return false;
        };
        let Some(obs) = self.family_rejections.get(&(account.id.clone(), family)) else {
            return false;
        };
        if obs.generation != account.credential_generation {
            return false;
        }
        if let Some(reset) = obs.reset_at_ms
            && reset <= now_ms
        {
            return false;
        }
        now_ms.saturating_sub(obs.seen_at_ms) < ANTHROPIC_PASSIVE_FAMILY_MAX_AGE_MS
    }

    pub fn is_cooled(&self, account_id: &str, now_ms: u64) -> bool {
        self.cooldowns
            .get(account_id)
            .is_some_and(|cd| cd.until_ms > now_ms)
    }

    pub fn is_rate_paused(&self, account: &AnthropicAccount, now_ms: u64) -> bool {
        self.rate_pauses
            .get(&account.id)
            .is_some_and(|p| p.until_ms > now_ms && p.generation == account.credential_generation)
    }

    pub fn record_refusal(
        &mut self,
        account: &AnthropicAccount,
        status: u16,
        headers: &AnthropicRateLimitHeaders,
        model: Option<&str>,
        now_ms: u64,
    ) -> (Option<AnthropicRateLimitKind>, bool) {
        if account.instance != self.instance {
            return (None, false);
        }
        if status == 429 {
            let kind = classify_anthropic_429(headers, now_ms);
            match kind {
                AnthropicRateLimitKind::FamilyQuota => {
                    if let Some(family) = anthropic_model_family(model) {
                        self.observe_family_rejection(
                            &account.id,
                            &account.credential_generation,
                            family,
                            None,
                            now_ms,
                        );
                    }
                    return (Some(kind), false);
                }
                AnthropicRateLimitKind::TransientRate => {
                    let delay = headers
                        .get("retry-after")
                        .and_then(|v| parse_retry_after_ms(v, now_ms, false))
                        .unwrap_or(ANTHROPIC_SHORT_RETRY_MS);
                    let candidate_until = now_ms.saturating_add(delay);
                    let merged_until = self
                        .rate_pauses
                        .get(&account.id)
                        .filter(|p| p.generation == account.credential_generation)
                        .map_or(candidate_until, |p| p.until_ms.max(candidate_until));
                    self.rate_pauses.insert(
                        account.id.clone(),
                        RatePause {
                            until_ms: merged_until,
                            generation: account.credential_generation.clone(),
                        },
                    );
                    return (Some(kind), false);
                }
                AnthropicRateLimitKind::RequestScopedUnknown => return (Some(kind), false),
                AnthropicRateLimitKind::SharedQuota => {
                    let retry_ms = headers
                        .get("retry-after")
                        .and_then(|v| parse_retry_after_ms(v, now_ms, false))
                        .filter(|&ms| ms > 0);
                    let reset_ms = if retry_ms.is_none() {
                        parse_unified_reset_ms(headers, now_ms)
                    } else {
                        None
                    };
                    let delay = retry_ms
                        .or(reset_ms)
                        .unwrap_or(ANTHROPIC_DEFAULT_COOLDOWN_MS);
                    self.cooldowns.insert(
                        account.id.clone(),
                        AccountCooldown {
                            until_ms: now_ms.saturating_add(delay),
                            status,
                        },
                    );
                    return (Some(kind), true);
                }
            }
        }
        if status == 403 {
            self.cooldowns.insert(
                account.id.clone(),
                AccountCooldown {
                    until_ms: now_ms.saturating_add(ANTHROPIC_ACCOUNT_REFUSAL_COOLDOWN_MS),
                    status,
                },
            );
            return (None, true);
        }
        (None, false)
    }

    pub fn eligible_accounts<'a>(
        &self,
        accounts: &'a [AnthropicAccount],
        active_account_id: Option<&str>,
        model: Option<&str>,
        is_background: bool,
        excluded_ids: &BTreeSet<String>,
        now_ms: u64,
    ) -> Vec<&'a AnthropicAccount> {
        accounts
            .iter()
            .filter(|a| a.instance == self.instance)
            .filter(|a| !excluded_ids.contains(&a.id))
            .filter(|a| a.is_credential_usable(active_account_id, is_background, now_ms))
            .filter(|a| !self.is_cooled(&a.id, now_ms))
            .filter(|a| !self.is_rate_paused(a, now_ms))
            .filter(|a| !self.is_family_rejected(a, model, now_ms))
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pick_lowest_usage(
        &self,
        accounts: &[AnthropicAccount],
        active_account_id: Option<&str>,
        model: Option<&str>,
        window: AnthropicQuotaWindow,
        auto_switch_threshold: u8,
        is_background: bool,
        excluded_ids: &BTreeSet<String>,
        now_ms: u64,
    ) -> Option<String> {
        let eligible = self.eligible_accounts(
            accounts,
            active_account_id,
            model,
            is_background,
            excluded_ids,
            now_ms,
        );
        if eligible.is_empty() {
            return None;
        }
        let ids: Vec<String> = eligible.iter().map(|a| a.id.clone()).collect();
        let tiered_ids = select_priority_tier(
            &ids,
            |id| {
                eligible
                    .iter()
                    .find(|a| a.id == id)
                    .map_or(0, |a| a.priority)
            },
            |id| {
                eligible.iter().find(|a| a.id == id).is_some_and(|a| {
                    let score = anthropic_usage_score(a, model, window);
                    !anthropic_model_exhausted(a, model)
                        && (auto_switch_threshold == 0
                            || !quota_has_known_usage(a.quota.as_ref(), model, window)
                            || score < f64::from(auto_switch_threshold))
                })
            },
            None,
        );
        let tiered: Vec<&AnthropicAccount> = tiered_ids
            .iter()
            .filter_map(|id| eligible.iter().find(|a| a.id == *id).copied())
            .collect();
        let non_exhausted: Vec<&AnthropicAccount> = tiered
            .iter()
            .copied()
            .filter(|a| !anthropic_model_exhausted(a, model))
            .collect();
        let pool = if non_exhausted.is_empty() {
            &tiered
        } else {
            &non_exhausted
        };

        let known_first = window != AnthropicQuotaWindow::FiveHour;
        let mut best: Option<(&AnthropicAccount, bool, f64, f64)> = None;
        for acct in pool {
            let known = quota_has_known_usage(acct.quota.as_ref(), model, window);
            let score = anthropic_usage_score(acct, model, window);
            let tie_5h = if window == AnthropicQuotaWindow::FiveHour {
                0.0
            } else {
                acct.quota
                    .as_ref()
                    .and_then(|q| q.five_hour_percent)
                    .filter(|p| p.is_finite())
                    .map_or(ANTHROPIC_UNKNOWN_USAGE_SCORE, |p| p.clamp(0.0, 100.0))
            };
            let better = match best {
                None => true,
                Some((_, b_known, b_score, b_tie)) => {
                    compare_scored(known, score, tie_5h, b_known, b_score, b_tie, known_first)
                        == Ordering::Less
                }
            };
            if better {
                best = Some((acct, known, score, tie_5h));
            }
        }
        best.map(|(a, _, _, _)| a.id.clone())
    }
}

fn compare_scored(
    a_known: bool,
    a_score: f64,
    a_tie: f64,
    b_known: bool,
    b_score: f64,
    b_tie: f64,
    known_first: bool,
) -> Ordering {
    if known_first && a_known != b_known {
        return if a_known {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    a_score
        .total_cmp(&b_score)
        .then_with(|| a_tie.total_cmp(&b_tie))
}
