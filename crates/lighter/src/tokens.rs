//! Lighter's read-only auth tokens
//! (<https://docs.lighter.xyz/developers/integration-guides/api-keys>,
//! "Read-only Authentication"; `tokens`, `tokens/create`, `tokens/revoke`):
//! an API-key auth token creates one for its account, shaped
//! `ro:{account_index}:{single|all}:{expiry_unix}:{random_hex}`; it reads
//! (the `read.*` scope, the only one) but never signs, for between 5 minutes
//! and 10 years; `single` covers one account, `all` the account and its
//! sub-accounts (every account its L1 owner holds). The venue keeps the
//! tokens it issued (the random part is the secret: a token is valid because
//! the venue issued it, not because of its shape), in its own state, so they
//! outlive a restart. Pure but for [`random`], which reads the process's
//! randomness.
use crate::wire::ApiToken;
use serde::{Deserialize, Serialize};

/// The one scope Lighter grants.
pub const SCOPES: &str = "read.*";

/// The shortest life a token may be given (5 minutes, docs).
pub const MIN_LIFE_SECS: u64 = 5 * 60;

/// The longest: "at most 10 years after creation" (docs, `tokens/create`,
/// https://docs.lighter.xyz/api/api-keys/tokens_create, read 20 Dec 2026),
/// which does not say how long a year is. Counted in 365-day years, the
/// shortest reading: a life the mirror grants is then one the venue grants
/// under any count, so a client is never let through here with a life
/// Lighter may refuse (it was 365.25-day years, 216,000 s past daloc's own
/// bound, `config/venues/lighter.toml` `[lighter.tokens] most`). Wrong if
/// Lighter is seen to grant a longer life: then this is that life.
pub const MAX_LIFE_SECS: u64 = 10 * 365 * 86_400;

/// One token the venue issued.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadToken {
    pub token_id: u64,
    pub api_token: String,
    pub name: String,
    pub account_index: u64,
    /// Unix seconds.
    pub expiry: u64,
    pub sub_account_access: bool,
    pub revoked: bool,
}

impl ReadToken {
    /// A token for `account`, valid until `expiry` (Unix seconds), its secret
    /// `secret`.
    #[must_use]
    pub fn issue(token_id: u64, (name, account): (&str, u64), (expiry, sub_account_access): (u64, bool), secret: u128) -> Self {
        let reach = if sub_account_access { "all" } else { "single" };
        Self {
            token_id,
            api_token: format!("ro:{account}:{reach}:{expiry}:{secret:032x}"),
            name: name.to_string(),
            account_index: account,
            expiry,
            sub_account_access,
            revoked: false,
        }
    }

    /// Whether the token reads `account` at `now_secs`: issued, not revoked,
    /// not expired, and the account its own or, with sub-account access, one
    /// `same_owner` says shares its owner.
    pub fn reads(&self, account: u64, now_secs: u64, same_owner: impl Fn(u64, u64) -> bool) -> bool {
        !self.revoked && now_secs <= self.expiry && (account == self.account_index || (self.sub_account_access && same_owner(self.account_index, account)))
    }

    /// The token as the API serves it.
    #[must_use]
    pub fn wire(&self) -> ApiToken {
        ApiToken {
            token_id: i64::try_from(self.token_id).unwrap_or(i64::MAX),
            api_token: self.api_token.clone(),
            name: self.name.clone(),
            account_index: i64::try_from(self.account_index).unwrap_or(i64::MAX),
            expiry: i64::try_from(self.expiry).unwrap_or(i64::MAX),
            sub_account_access: self.sub_account_access,
            revoked: self.revoked,
            scopes: SCOPES.to_string(),
        }
    }
}

/// Whether `expiry` (Unix seconds) is a life Lighter grants from `now_secs`.
#[must_use]
pub fn life_allowed(expiry: u64, now_secs: u64) -> bool {
    let life = expiry.saturating_sub(now_secs);
    expiry > now_secs && (MIN_LIFE_SECS..=MAX_LIFE_SECS).contains(&life)
}

/// 128 random bits for a token's secret: two hashers keyed from the
/// process's randomness (std's `RandomState`, seeded from the OS once and
/// moved on for each new state). Effect: reads the process's randomness.
#[must_use]
pub fn random() -> u128 {
    use std::hash::{BuildHasher, Hasher};
    let half = || {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(crate::now_ms());
        u128::from(hasher.finish())
    };
    (half() << 64) | half()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token has Lighter's shape and reads what its reach says, while it
    /// is neither revoked nor expired; its life is bounded as the docs say.
    #[test]
    fn a_token_reads_its_reach_until_revoked_or_expired() {
        let now = 1_000_000;
        let single = ReadToken::issue(1, ("dash", 700), (now + 3_600, false), 0xab);
        assert_eq!(single.api_token, format!("ro:700:single:{}:{:032x}", now + 3_600, 0xab));
        let owners = |a: u64, b: u64| (a == 700 && b == 701) || a == b;
        assert!(single.reads(700, now, owners));
        assert!(!single.reads(701, now, owners), "single: its own account only");
        let all = ReadToken::issue(2, ("dash", 700), (now + 3_600, true), random());
        assert!(all.api_token.starts_with("ro:700:all:"));
        assert!(all.reads(701, now, owners), "all: a sub-account of its owner");
        assert!(!all.reads(800, now, owners));
        assert!(!all.reads(700, now + 3_601, owners), "expired");
        let revoked = ReadToken { revoked: true, ..all };
        assert!(!revoked.reads(700, now, owners));
        assert!(!life_allowed(now + MIN_LIFE_SECS - 1, now) && life_allowed(now + MIN_LIFE_SECS, now));
        assert!(life_allowed(now + MAX_LIFE_SECS, now) && !life_allowed(now + MAX_LIFE_SECS + 1, now));
        // ten 365-day years and not a second more: the shortest reading of the docs' "10 years"
        assert!(life_allowed(now + 315_360_000, now) && !life_allowed(now + 315_360_001, now));
        assert_ne!(random(), random(), "a fresh secret each time");
    }
}
