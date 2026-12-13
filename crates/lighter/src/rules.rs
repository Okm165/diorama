//! Lighter's rules: the instance of the market core's schedules
//! (`diorama_market::rules`) this venue runs. Every figure is Lighter's
//! documented one, cited where it is read:
//!
//! - margin: each market's own fractions (`orderBookDetails`; the listing
//!   reads them onto the instrument);
//! - transfer: a withdrawal may leave no less than the initial margin
//!   requirement ("Healthy Account: Account Value ≥ Initial Margin Req ... It
//!   can execute any type of exchange operation as long as its position
//!   remains healthy after the execution");
//! - the ladder (Liquidations & LLP,
//!   <https://docs.lighter.xyz/trading/liquidations-and-llp-insurance-fund>):
//!   below close-out the LLP takes positions over in ascending unrealized pnl
//!   while it keeps its initial margin, and what it refuses is auto-
//!   deleveraged at the zero price; below maintenance the account's orders
//!   are canceled and its positions closed one by one by IOCs at their zero
//!   prices, the LLP taking up to 1 % of the close out of the improvement;
//! - fees: each market's own rates (`taker_fee` / `maker_fee`); no spot,
//!   no deployer scale, no builder fee;
//! - orders: judged at the API before the transaction queues (Order Types &
//!   Matching, "Price Checks"; Core Concepts, "Integer prices and sizes"):
//!   the market's own minimums for an order that may rest, and the
//!   fat-finger band ([`FAT_FINGER`]) for a limit order, as the rules'
//!   `Admission` the engine evaluates and `crate::tx` answers in Lighter's
//!   codes. The matching makes none of the engine lane's order checks.
use diorama_market::id::AccountId;
use diorama_market::rules::{
    Action, Adl, Admission, AdlPrice, AdlRank, Backstop, BookClose, CloseFee, ClosePrice, DeployerScale, FeeSchedule,
    Cash, FundingRule, Idle, Ladder, Level, MarginSchedule, OrderRules, Rates, Rules, Rung,
    Sequence, Share, TransferRule, VaultGuard,
};
use rust_decimal::Decimal;

/// The liquidation fee's cap for a market whose listing names none: "the
/// liquidation engine takes up to 1% liquidation fee and sends it to LLP"
/// (Liquidations & LLP, read 2026-12-13). It is read per market: each
/// market's own `liquidation_fee` (`orderBookDetails`, read onto its
/// instrument by `crate::listing`) replaces this cap when the engine prices a
/// close (`diorama_market::engine::waterfall`, `market_close_fee`). 253 of
/// the 254 perps list `"1.0000"` (percent; 2026-12-05) and MKR lists
/// `"0.0000"`, so a close of MKR pays the LLP nothing
/// (`listing::tests::the_liquidation_fee_is_read_per_market`, and the
/// engine's `a_markets_liquidation_fee_caps_the_close_fee`).
const LIQUIDATION_FEE_CAP: Decimal = Decimal::from_parts(1, 0, 0, false, 2);

/// The fat-finger band (Order Types & Matching, "Price Checks"): an ask at
/// least `max(mark, best bid) × (1 − 5 %)`, a bid at most
/// `min(mark, best ask) × (1 + 5 %)`, the mark alone when the book has no
/// best on that side. A new perps limit order outside it is refused `21733`.
pub const FAT_FINGER: Decimal = Decimal::from_parts(5, 0, 0, false, 2);

/// The ADL (Liquidations & LLP, read 2026-12-13): "The exchange identifies
/// positions on the opposite side of the bankrupt positions and executes
/// trades between these accounts if their zero prices align"; "When
/// selecting positions for ADL on the opposite side, the system ranks users
/// based on their leverage and unrealized PnL."
///
/// **The ranking is unverified.** The page names the two inputs and gives
/// no formula, no order between them and no tie rule. What runs here is
/// Hyperliquid's published index (a mark-over-entry ratio times leverage),
/// borrowed as a reading of those two inputs: it is not Lighter's rule, and
/// who is deleveraged first on the real venue may differ
/// (`AdlRank::LeverageThenPnl` is another reading of the same sentence).
/// The close's price, the zero price, is the page's own. Falsifier: Lighter
/// publishing its ranking, or a captured ADL (the `deleverage` trades of one
/// event with each counterparty's leverage and unrealized pnl before it)
/// that this index orders otherwise.
const ADL: Adl = Adl {
    price: AdlPrice::ZeroPrice,
    rank: AdlRank::ProfitTimesLeverage,
};

/// How long a leg whose rescue found no executable action is left alone
/// before the next attempt. Lighter's docs give no retry cadence; this is the
/// engine's own pause, named here.
const RETRY_AFTER_MS: u64 = 30_000;

/// The venue's rules, the LLP at `llp`.
#[must_use]
pub fn rules(llp: AccountId) -> Rules {
    let zero = Rates {
        taker: Decimal::ZERO,
        maker: Decimal::ZERO,
    };
    Rules {
        margin: MarginSchedule::Fractions,
        transfer: TransferRule::Initial,
        ladder: ladder(llp),
        fees: FeeSchedule {
            perp: zero,
            spot: zero,
            deployer: DeployerScale::Flat,
            builder_cap: 0,
        },
        // Judged at the API instead (the module docs).
        orders: OrderRules {
            minimum: None,
            oracle_band: None,
            max_value: None,
        },
        // Lighter's pre-liquidation (`21111`): an account between its initial
        // and maintenance requirements may only trade safely.
        pre_liquidation: true,
        // Hourly, at the rate the venue publishes (`market_stats`
        // `current_funding_rate`, docs: Funding).
        funding: FundingRule::hourly(),
        // Judged at the API, before the transaction queues: the market's
        // minimums for an order that may rest, the fat-finger band for a limit.
        admission: Admission {
            resting_minimums: true,
            fat_finger: Some(FAT_FINGER),
        },
        // Per (account, API key), from 0, each exactly the next (`21104`).
        nonces: diorama_market::signer::NonceRule::Sequential,
        // USDC in Core base units (asset 3: 6 decimals, tick size 1), each
        // booking floored as Core floors funding (docs, Lighter EVM).
        cash: Cash::BaseUnits { places: 6 },
    }
}

/// The waterfall (see the module docs): full liquidation first, so a leg
/// below close-out never takes the partial path.
fn ladder(llp: AccountId) -> Ladder {
    let rung = |below, action, idle| Rung { below, action, idle };
    let maintenance = Level::Maintenance(Share::WHOLE);
    let takeover = Backstop {
        vault: llp,
        guard: VaultGuard::InitialMargin,
    };
    let close = BookClose {
        price: ClosePrice::ZeroPrice,
        partial: None,
        sequence: Sequence::OneByOne,
        fee: CloseFee::Improvement {
            cap: LIQUIDATION_FEE_CAP,
            to: llp,
        },
    };
    Ladder {
        rungs: vec![
            rung(Level::CloseOut, Action::Backstop(takeover), Idle::Escalate),
            rung(Level::CloseOut, Action::Adl(ADL), Idle::Defer),
            rung(maintenance, Action::CancelAll, Idle::Escalate),
            rung(maintenance, Action::BookClose(close), Idle::Defer),
        ],
        retry_after_ms: RETRY_AFTER_MS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cap is 1 %, and the LLP is the takeover's vault and the fee's
    /// recipient.
    #[test]
    fn the_llp_takes_over_and_keeps_the_fee() {
        assert_eq!(LIQUIDATION_FEE_CAP, Decimal::new(1, 2));
        let rules = rules(AccountId::Index(1));
        let named: Vec<_> = rules.ladder.rungs.iter().map(|r| r.action).collect();
        assert!(matches!(named[0], Action::Backstop(Backstop { vault: AccountId::Index(1), .. })));
        assert!(matches!(
            named[3],
            Action::BookClose(BookClose {
                fee: CloseFee::Improvement { to: AccountId::Index(1), .. },
                ..
            })
        ));
    }

    /// Lighter's data: hourly funding, pre-liquidation on, and the ADL
    /// closing at the underwater position's zero price (where Hyperliquid
    /// uses the previous mark).
    #[test]
    fn lighter_names_hourly_funding_pre_liquidation_and_zero_price_adl() {
        let rules = rules(AccountId::Index(1));
        assert_eq!(rules.funding.interval_ms, 3_600_000);
        assert!(rules.pre_liquidation);
        assert_eq!(
            rules.ladder.rungs[1].action,
            Action::Adl(ADL)
        );
    }
}
