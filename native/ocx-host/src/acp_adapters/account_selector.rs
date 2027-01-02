//! Shared 4-strategy account-pool selector and quota cooldown timing (`P15-22`).

use std::collections::BTreeSet;

pub const MAX_POOL_ACCOUNTS_PER_REQUEST: usize = 6;
pub const DEFAULT_QUOTA_COOLDOWN_MS: u64 = 5 * 60 * 1000;
pub const MAX_QUOTA_COOLDOWN_MS: u64 = 8 * 24 * 60 * 60 * 1000;
pub const SIGN_IN_VERDICT_TTL_MS: u64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccountPoolStrategy {
    StickyCache,
    RoundRobin,
    LeastUsed,
    Pinned,
}

impl AccountPoolStrategy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "sticky-cache" => Some(Self::StickyCache),
            "round-robin" => Some(Self::RoundRobin),
            "least-used" => Some(Self::LeastUsed),
            "pinned" => Some(Self::Pinned),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StickyCache => "sticky-cache",
            Self::RoundRobin => "round-robin",
            Self::LeastUsed => "least-used",
            Self::Pinned => "pinned",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountBlockReason {
    NeedsLogin,
    NotEligible,
}

#[derive(Debug, Clone)]
pub struct PoolAccount {
    pub id: String,
    pub blocked: Option<AccountBlockReason>,
    pub remaining_fraction: Option<f64>,
    pub reset_at_ms: Option<u64>,
    pub cooldown_until_ms: Option<u64>,
}

impl PoolAccount {
    pub fn ready(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            blocked: None,
            remaining_fraction: None,
            reset_at_ms: None,
            cooldown_until_ms: None,
        }
    }

    fn is_cooling(&self, now_ms: u64) -> bool {
        self.cooldown_until_ms.is_some_and(|until| until > now_ms)
    }

    fn is_empty(&self, now_ms: u64) -> bool {
        self.remaining_fraction.is_some_and(|frac| frac <= 0.0)
            && self.reset_at_ms.is_none_or(|reset| reset > now_ms)
    }

    fn is_available(&self, now_ms: u64) -> bool {
        self.blocked.is_none() && !self.is_cooling(now_ms) && !self.is_empty(now_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolRefusalReason {
    Exhausted,
    NeedsLogin,
    NotEligible,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolDecision {
    Selected {
        id: String,
    },
    Refused {
        reason: PoolRefusalReason,
        retry_at_ms: Option<u64>,
    },
}

#[derive(Debug, Clone)]
pub struct PoolRequest<'a> {
    pub strategy: AccountPoolStrategy,
    pub accounts: &'a [PoolAccount],
    pub now_ms: u64,
    pub current: Option<&'a str>,
    pub previous: Option<&'a str>,
    pub conversation: Option<&'a str>,
    pub tried: &'a [String],
}

/// Computes cooldown end after a 429 quota refusal (default 5m without valid reset timestamp).
pub fn quota_cooldown_until(now_ms: u64, reset_at_ms: Option<u64>) -> u64 {
    match reset_at_ms {
        Some(reset) if reset > now_ms && reset.saturating_sub(now_ms) <= MAX_QUOTA_COOLDOWN_MS => {
            reset
        }
        _ => now_ms.saturating_add(DEFAULT_QUOTA_COOLDOWN_MS),
    }
}

fn build_refusal(accounts: &[PoolAccount], now_ms: u64) -> PoolDecision {
    let waiting: Vec<&PoolAccount> = accounts.iter().filter(|a| a.blocked.is_none()).collect();
    if waiting.is_empty() {
        let reason = if accounts
            .iter()
            .any(|a| a.blocked == Some(AccountBlockReason::NeedsLogin))
        {
            PoolRefusalReason::NeedsLogin
        } else if !accounts.is_empty() {
            PoolRefusalReason::NotEligible
        } else {
            PoolRefusalReason::None
        };
        return PoolDecision::Refused {
            reason,
            retry_at_ms: None,
        };
    }

    let mut min_retry: Option<u64> = None;
    for acct in waiting {
        let cool = if acct.is_cooling(now_ms) {
            acct.cooldown_until_ms.unwrap_or(0)
        } else {
            0
        };
        let empty_until = if acct.is_empty(now_ms) {
            match acct.reset_at_ms {
                Some(ts) => ts,
                None => continue,
            }
        } else {
            0
        };
        let ready_at = cool.max(empty_until);
        if ready_at > now_ms {
            min_retry = Some(match min_retry {
                Some(prev) => prev.min(ready_at),
                None => ready_at,
            });
        }
    }
    PoolDecision::Refused {
        reason: PoolRefusalReason::Exhausted,
        retry_at_ms: min_retry,
    }
}

fn next_from(
    accounts: &[PoolAccount],
    from: usize,
    usable: impl Fn(&PoolAccount) -> bool,
) -> Option<&PoolAccount> {
    if accounts.is_empty() {
        return None;
    }
    for step in 0..accounts.len() {
        let candidate = &accounts[(from + step) % accounts.len()];
        if usable(candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn select_pool_account(req: &PoolRequest<'_>) -> PoolDecision {
    let tried: BTreeSet<&str> = req.tried.iter().map(String::as_str).collect();
    let only = if req.strategy == AccountPoolStrategy::Pinned {
        req.current
            .and_then(|cur| req.accounts.iter().find(|a| a.id == cur))
    } else if req.accounts.len() == 1 {
        req.accounts.first()
    } else {
        None
    };

    if only.is_some() || req.strategy == AccountPoolStrategy::Pinned {
        return match only {
            Some(acct) if !tried.contains(acct.id.as_str()) => PoolDecision::Selected {
                id: acct.id.clone(),
            },
            Some(acct) => build_refusal(std::slice::from_ref(acct), req.now_ms),
            None => build_refusal(&[], req.now_ms),
        };
    }

    if tried.len() >= MAX_POOL_ACCOUNTS_PER_REQUEST {
        return build_refusal(req.accounts, req.now_ms);
    }

    let usable = |a: &PoolAccount| !tried.contains(a.id.as_str()) && a.is_available(req.now_ms);
    let idx_of =
        |id: Option<&str>| id.and_then(|target| req.accounts.iter().position(|a| a.id == target));

    if req.strategy != AccountPoolStrategy::StickyCache
        && let Some(conv_idx) = idx_of(req.conversation)
        && usable(&req.accounts[conv_idx])
    {
        return PoolDecision::Selected {
            id: req.accounts[conv_idx].id.clone(),
        };
    }

    let choice = match req.strategy {
        AccountPoolStrategy::RoundRobin => {
            let start = idx_of(req.previous).map_or(0, |i| i + 1);
            next_from(req.accounts, start, usable)
        }
        AccountPoolStrategy::LeastUsed => {
            let mut best: Option<&PoolAccount> = None;
            for acct in req.accounts {
                if !usable(acct) {
                    continue;
                }
                let score = acct.remaining_fraction.unwrap_or(-1.0);
                let best_score =
                    best.map_or(f64::NEG_INFINITY, |b| b.remaining_fraction.unwrap_or(-1.0));
                if best.is_none() || score > best_score {
                    best = Some(acct);
                }
            }
            best
        }
        AccountPoolStrategy::StickyCache => {
            let start = idx_of(req.current).unwrap_or(0);
            next_from(req.accounts, start, usable)
        }
        AccountPoolStrategy::Pinned => None,
    };

    match choice {
        Some(acct) => PoolDecision::Selected {
            id: acct.id.clone(),
        },
        None => build_refusal(req.accounts, req.now_ms),
    }
}
