//! A read that names an address is the sim's to answer, never the venue's.
//!
//! The mirror's accounts are its own: an address the sim holds is answered
//! from its ledger, and one it holds none for is a fresh venue account, which
//! is what an address the sim never dealt is on this mirror. Forwarding such a
//! read to the real API sent a deployment's addresses to an outside service
//! (`userFees`, `userRateLimit`, `referral`, `portfolio`, `activeAssetData` of
//! an address the sim had not dealt yet went out with it in the body), and the
//! venue's answer for it, or for a neutral address, was another account's
//! figures. So nothing that names an address leaves the process:
//! [`names_an_address`] is the pass-through's guard, and this module holds the
//! answers of a fresh account for the types the sim keeps no ledger of.
//!
//! The one address the pass-through may still name is [`NEUTRAL_USER`], for a
//! market-wide figure a user-scoped answer carries beside the account's own
//! (`spotDeployState`'s gas auction). It names nobody of ours.
//!
//! The shapes are the venue's own, recorded 2026-12-09 (`fixtures/fresh.json`);
//! the values are a fresh account's: no volume, no rewards, no delegation, the
//! base fee tier the sim charges, allowed to trade, leading no vault. The
//! mirror models no vaults, so `vaultDetails` is the venue's answer for an
//! address that is no vault (`null`). `userFees`' daily list carries the
//! account's own zero volume and the exchange's as `0.0`: the venue's daily
//! volume is not followed.
use serde_json::{json, Value};

/// The neutral address: the only one a forwarded read may name.
pub(crate) const NEUTRAL_USER: &str = "0x0000000000000000000000000000000000000001";

/// The days `userFees`' `dailyUserVlm` lists, today included (the venue's 15).
const DAILY_VOLUME_DAYS: u64 = 15;

/// The venue's answers recorded for the shapes (see the module docs).
pub(crate) const RECORDED: &str = include_str!("../../fixtures/fresh.json");

/// Whether `body` names any address (`0x` and 40 hex digits, standing alone)
/// but [`NEUTRAL_USER`]: such a body is never sent to the venue.
#[must_use]
pub(crate) fn names_an_address(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    let bytes = text.as_bytes();
    let hex = |b: u8| b.is_ascii_hexdigit();
    let mut i = 0;
    while let Some(at) = text[i..].find("0x") {
        let start = i + at;
        let digits = bytes[start + 2..].iter().take_while(|b| hex(**b)).count();
        let before = start.checked_sub(1).map(|j| bytes[j]);
        if digits == 40 && !before.is_some_and(|b| b.is_ascii_alphanumeric()) {
            let address = &text[start..start + 42];
            if address != NEUTRAL_USER {
                return true;
            }
        }
        i = start + 2 + digits;
    }
    false
}

/// A fresh account's answer to an account-scoped `kind` the sim keeps no
/// ledger of (`None`: not one of them), at `now_ms` on the sim clock.
#[must_use]
pub(crate) fn answer(kind: &str, now_ms: u64) -> Option<Value> {
    Some(match kind {
        "userFees" => user_fees(now_ms),
        "userRateLimit" => json!({"cumVlm": "0.0", "nRequestsUsed": 0, "nRequestsCap": 10000, "nRequestsSurplus": 0}),
        "referral" => {
            let state = json!({"cumVlm": "0.0", "unclaimedRewards": "0.0", "claimedRewards": "0.0", "builderRewards": "0.0"});
            json!({
                "referredBy": null, "cumVlm": "0.0", "unclaimedRewards": "0.0", "claimedRewards": "0.0",
                "builderRewards": "0.0", "referrerState": {"stage": "needToTrade", "data": {"required": "10000.0"}},
                "rewardHistory": [], "tokenToState": [[0, state]]
            })
        }
        "legalCheck" => json!({"acceptedTerms": false, "userAllowed": true, "restrictions": "o"}),
        "delegatorSummary" => {
            json!({"delegated": "0.0", "undelegated": "0.0", "totalPendingWithdrawal": "0.0", "nPendingWithdrawals": 0})
        }
        "leadingVaults" => json!([]),
        "vaultDetails" => Value::Null,
        _ => return None,
    })
}

/// `userFees` for a fresh account: the venue's published schedule (its tiers,
/// as recorded), the base tier's rates (the ones the sim charges), no
/// discount, and a daily list of no volume.
fn user_fees(now_ms: u64) -> Value {
    let recorded: Value = serde_json::from_str(RECORDED).unwrap_or(Value::Null);
    let venue = &recorded["answers"]["userFees"];
    let schedule = venue["feeSchedule"].clone();
    let daily: Vec<Value> = daily_dates(now_ms)
        .into_iter()
        .map(|date| json!({"date": date, "userCross": "0.0", "userAdd": "0.0", "exchange": "0.0"}))
        .collect();
    json!({
        "dailyUserVlm": daily,
        "userCrossRate": schedule["cross"],
        "userAddRate": schedule["add"],
        "userSpotCrossRate": schedule["spotCross"],
        "userSpotAddRate": schedule["spotAdd"],
        "feeSchedule": schedule,
        "activeReferralDiscount": "0.0",
        "trial": null,
        "feeTrialEscrow": "0.0",
        "nextTrialAvailableTimestamp": null,
        "stakingLink": null,
        "activeStakingDiscount": {"bpsOfMaxSupply": "0.0", "discount": "0.0"},
    })
}

/// The UTC dates of the last [`DAILY_VOLUME_DAYS`] days, oldest first, today
/// last (`YYYY-MM-DD`).
fn daily_dates(now_ms: u64) -> Vec<String> {
    let Some(today) = i64::try_from(now_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.date_naive())
    else {
        return Vec::new();
    };
    (0..DAILY_VOLUME_DAYS)
        .rev()
        .filter_map(|back| today.checked_sub_days(chrono::Days::new(back)))
        .map(|day| day.format("%Y-%m-%d").to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Law: a body naming any address but the neutral one is never sent; a
    /// 32-byte hash or a token id is not an address.
    #[test]
    fn an_address_anywhere_in_a_body_is_named() {
        let ours = r#"{"type":"userFees","user":"0x00000000000000000000000000000000000000Bb"}"#;
        assert!(names_an_address(ours.as_bytes()));
        assert!(names_an_address(br#"{"type":"vaultDetails","vaultAddress":"0xdfc24b077bc1425ad1dea75bcb6f8158e10df303"}"#));
        assert!(!names_an_address(br#"{"type":"spotDeployState","user":"0x0000000000000000000000000000000000000001"}"#));
        assert!(!names_an_address(br#"{"type":"tokenDetails","tokenId":"0x6d1e7cde53ba9467b783cb7c530ce054"}"#));
        let hash = format!(r#"{{"hash":"0x{}"}}"#, "ab".repeat(32));
        assert!(!names_an_address(hash.as_bytes()));
        assert!(!names_an_address(br#"{"type":"l2Book","coin":"ETH"}"#));
    }

    /// Law: each fresh answer has the venue's recorded shape (every key, each
    /// value's kind), and `userFees`' daily list ends today, 15 days long.
    #[test]
    fn fresh_answers_have_the_venues_recorded_shape() {
        let recorded: Value = serde_json::from_str(RECORDED).unwrap();
        let now = 1_796_819_291_000; // 2026-12-09T12:28:11Z
        for kind in ["userFees", "userRateLimit", "referral", "legalCheck", "delegatorSummary", "leadingVaults", "vaultDetails"] {
            let venue = &recorded["answers"][kind];
            let fresh = answer(kind, now).unwrap();
            assert!(same_keys(venue, &fresh), "{kind}: {fresh} against the venue's {venue}");
        }
        let fees = answer("userFees", now).unwrap();
        let days = fees["dailyUserVlm"].as_array().unwrap();
        assert_eq!((days.len(), days[0]["date"].as_str(), days[14]["date"].as_str()), (15, Some("2026-11-25"), Some("2026-12-09")));
        assert_eq!((fees["userCrossRate"].as_str(), fees["userAddRate"].as_str()), (Some("0.00045"), Some("0.00015")));
        assert_eq!(answer("clearinghouseState", now), None, "a typed route's, not this module's");
    }

    /// The same keys at every level, and the same kind of value under each.
    fn same_keys(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same_keys(v, w)))
            }
            (Value::Array(x), Value::Array(y)) => match (x.first(), y.first()) {
                (Some(v), Some(w)) => same_keys(v, w),
                _ => true,
            },
            (Value::Null, Value::Null) | (Value::Bool(_), Value::Bool(_)) | (Value::Number(_), Value::Number(_)) => true,
            (Value::String(_), Value::String(_)) => true,
            // A recorded `null` beside a fresh value (or the reverse) is an absent figure.
            (Value::Null, _) | (_, Value::Null) => true,
            _ => false,
        }
    }
}
