//! Hyperliquid's rules: the instance of the market core's schedules
//! (`diorama_market::rules`) this adapter runs. Every figure is the venue's
//! documented or measured value; the engine reads them from [`rules`] and
//! names none.
use diorama_market::rules::{
    Action, Adl, Admission, AdlPrice, AdlRank, Backstop, BookClose, CloseFee, ClosePrice, DeployerScale, FeeSchedule,
    FundingRule, Idle, Ladder, Level, MarginSchedule, MaxValue, OrderRules, Partial,
    Rates, Rules, Rung, Sequence, Share, TransferRule, VaultGuard,
};
use alloy_primitives::Address;
use diorama_market::id::AccountId;
use rust_decimal::Decimal;

/// The liquidator vault (docs' HLP address): the backstop that takes
/// positions over below ⅔ of the maintenance requirement.
pub const BACKSTOP: Address = Address::new([
    0xdf, 0xc2, 0x4b, 0x07, 0x7b, 0xc1, 0x42, 0x5a, 0xd1, 0xde, 0xa7, 0x5b, 0xcb, 0x6f, 0x81, 0x58,
    0xe1, 0x0d, 0xf3, 0x03,
]);

/// The margin schedule (docs, margin tiers): an asset's leverage table, each
/// tier's maintenance rate half the initial rate at its max leverage
/// (`1 / (2 · max leverage)`). Measured live: an account above the first
/// boundary served exactly the deducted figure.
pub(crate) const MARGIN: MarginSchedule = MarginSchedule::Tiered {
    maintenance: Share { num: 1, den: 2 },
};

/// The venue's rules.
pub(crate) fn rules() -> Rules {
    Rules {
        margin: MARGIN,
        // Docs (margining): "transfer_margin_required =
        // max(initial_margin_required, 0.1 * total_position_value)".
        transfer: TransferRule::InitialOrNotional {
            notional: Decimal::new(1, 1),
        },
        ladder: ladder(),
        fees: fees(),
        orders: orders(),
        // Hyperliquid has no pre-liquidation mode (an order that cannot carry
        // its margin is simply refused); Lighter's rule is not modeled here.
        pre_liquidation: false,
        // The venue publishes the hourly rate (docs: "funding is paid every
        // hour"); the engine reads it from the plane.
        funding: FundingRule::hourly(),
        // Every order check is the lane's, as the venue matches.
        admission: Admission::NONE,
        // The 100 highest nonces per signer, two days back, one day ahead
        // (docs, Nonces and API wallets).
        nonces: diorama_market::signer::NonceRule::Window {
            kept: 100,
            past_ms: 2 * 24 * 60 * 60 * 1_000,
            future_ms: 24 * 60 * 60 * 1_000,
        },
        // Held at the engine's precision: the venue's ledger precision is
        // not measured here (`diorama_market::rules::Cash`).
        cash: diorama_market::rules::Cash::Exact,
    }
}

/// The order lane's checks. The minimum (exchange docs' error sample: "Order
/// must have minimum value of $10."), a reduce-only order that closes its
/// position exempt; the price band (a limit more than 80 % away from the
/// oracle is rejected: "Order price too far from oracle"); the max order
/// value by max leverage (contract specifications: $30M at 25× or more, $5M
/// at 20×, $2M at 10×, $500k below; a limit order 10× that).
fn orders() -> OrderRules {
    OrderRules {
        minimum: Some(Decimal::TEN),
        oracle_band: Some(Decimal::new(8, 1)),
        max_value: Some(MaxValue {
            tiers: &[(25, 30_000_000), (20, 5_000_000), (10, 2_000_000), (0, 500_000)],
            limit_multiple: 10,
        }),
    }
}

/// The liquidation waterfall (docs): below maintenance the positions are
/// first attempted to be closed by market orders to the book (20 % per
/// attempt above $100k, the full size during the 30 s cooldown after a
/// partial, no clearance fee); what the book cannot act on escalates — a
/// negative account value goes to ADL, a non-negative one below ⅔ of the
/// maintenance requirement to the backstop vault. A rescue that found no
/// executable action backs off for one partial cooldown (30 s; without it the
/// thin venue retried the same refused close at 1 Hz for 63 minutes).
///
/// Sources, read 2026-12-13 (the pages carry no version). Hyperliquid Docs,
/// Trading › Liquidations
/// (<https://hyperliquid.gitbook.io/hyperliquid-docs/trading/liquidations>):
/// "When the account equity drops below maintenance margin, the positions
/// are first attempted to be entirely closed by sending market orders to the
/// book."; "If the account equity drops below 2/3 of the maintenance margin
/// without successful liquidation through the book, a backstop liquidation
/// happens through the liquidator vault."; "When a cross position is
/// backstop liquidated, the trader's cross positions and cross margin are
/// all transferred to the liquidator."; "When an isolated position is
/// backstop liquidated, that isolated position and isolated margin are
/// transferred to the liquidator. The user's cross margin and positions are
/// untouched."; "For liquidatable positions larger than 100k USDC [...],
/// only 20% of the position will be sent as a market liquidation order to
/// the book. After a block where any position of a user is partially
/// liquidated, there is a cooldown period of 30 seconds. During this
/// cooldown period, all market liquidation orders for that user will be for
/// the entire position."; "there is no clearance fee on liquidations". And
/// Trading › Auto-deleveraging
/// (<https://hyperliquid.gitbook.io/hyperliquid-docs/trading/auto-deleveraging>):
/// "If a user's account value or isolated position value becomes negative,
/// the users on the opposite side of the position are ranked by unrealized
/// pnl and leverage used."; the index "`(mark_price / entry_price) *
/// (notional_position / account_value)`"; "Those traders' positions are
/// closed at the previous mark price against the now underwater user".
///
/// Those sentences are the rungs below and their laws: the book first, the
/// backstop strictly below ⅔ and only after the book did not act, the cross
/// and isolated scopes, ADL only for a value below zero and at the previous
/// mark (`sim::waterfall_tests`); the 20 % first order above 100k, the whole
/// position inside the user's 30 s, on any of the user's legs
/// (`sim::liquidation_tests`).
///
/// What the pages do not say, and so stays fixture-only until a captured
/// liquidation shows it (falsifier: the liquidated account's `userFills`
/// with their `liquidation` objects and times, read against these):
/// - which rung acts on an account that is both below zero and below ⅔ (the
///   pages state each condition, not their order): ADL is tried first here;
/// - whether a 20 % order the book did not fill starts the cooldown (the
///   page: "partially liquidated"): the attempt starts it here;
/// - what "previous mark" is in the venue's blocks: here, the mark the sim's
///   previous tick recorded;
/// - how an ADL close reads in `userFills`
///   (`diorama_market::engine::ledger::FillAdl`).
///
/// The venue ranks its whole opposite side; the sim ranks only its own
/// accounts (`diorama_market::engine::waterfall`). Lighter's waterfall is its
/// own (`diorama_lighter`), never this one.
fn ladder() -> Ladder {
    Ladder {
        rungs: vec![
            Rung {
                below: Level::Maintenance(Share::WHOLE),
                action: Action::BookClose(BookClose {
                    price: ClosePrice::Market,
                    partial: Some(Partial {
                        above: Decimal::from(100_000),
                        share: Decimal::new(2, 1),
                        cooldown_ms: 30_000,
                    }),
                    sequence: Sequence::Together,
                    fee: CloseFee::Notional(Decimal::ZERO),
                }),
                idle: Idle::Escalate,
            },
            Rung {
                below: Level::Zero,
                action: Action::Adl(Adl {
                    price: AdlPrice::PreviousMark,
                    rank: AdlRank::ProfitTimesLeverage,
                }),
                idle: Idle::Defer,
            },
            Rung {
                below: Level::Maintenance(Share { num: 2, den: 3 }),
                action: Action::Backstop(Backstop {
                    vault: AccountId::Evm(BACKSTOP),
                    guard: VaultGuard::TakesAll,
                }),
                idle: Idle::Defer,
            },
        ],
        retry_after_ms: 30_000,
    }
}

/// The base fee tier (docs, fees page; re-verified on real fills
/// 2026-11-23): perp 4.5 bp taker / 1.5 bp maker, spot 7 / 4 bp; a HIP-3
/// market's deployer scale multiplies it (`1 + s` below 1, `2 s` from 1 up;
/// growth mode pays 10 % of that — real xyz fills cost 0.2 of the base); the
/// perp builder fee is capped at 0.1 % (100 tenths of a basis point).
/// Volume-based tier discounts are not modelled.
fn fees() -> FeeSchedule {
    FeeSchedule {
        perp: Rates {
            taker: Decimal::new(45, 5),
            maker: Decimal::new(15, 5),
        },
        spot: Rates {
            taker: Decimal::new(7, 4),
            maker: Decimal::new(4, 4),
        },
        deployer: DeployerScale::Scaled {
            growth: Decimal::new(1, 1),
        },
        builder_cap: 100,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hyperliquid publishes its hourly rate (the engine reads it from the
    /// plane) and ADLs at the previous mark; it has no pre-liquidation mode.
    #[test]
    fn hyperliquid_names_published_funding_and_the_previous_mark_adl() {
        let rules = rules();
        assert_eq!(rules.funding.interval_ms, 3_600_000);
        assert!(!rules.pre_liquidation);
        assert_eq!(
            rules.ladder.rungs[1].action,
            Action::Adl(Adl { price: AdlPrice::PreviousMark, rank: AdlRank::ProfitTimesLeverage })
        );
    }
}
