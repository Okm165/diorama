//! The account plane: Hyperliquid's adapter around the market core's engine
//! ([`diorama_market::engine`]). The engine — accounts, the matching lane,
//! funding, the liquidation ladder, the tick — is the core's; this module
//! constructs it with Hyperliquid's rules, the `sim.json` store and the wall
//! clock, and adds the venue's own verbs: `hl` (the control door, CoreWriter's
//! class transfer, API wallets, builder fees, the nonce rule), `transfer`
//! (sends and the HyperEVM bridge's credits and debits), `fees` (what a
//! transfer costs and the ledger rows), `seed` (the control patch) and
//! `metrics` (the counters in the venue's format).
//!
//! Untouched accounts are not the sim's business — the API layer passes those
//! reads through to the real venue. A *touched* account (dealt funds, seeded,
//! or otherwise registered) is simulated, and persists to `sim.json` so a
//! restart does not lose a scenario.
pub(crate) use diorama_market::engine::{
    account, order, stamp_funding_baseline, validate, Saver, Sim, SimState, TokenRef, ARTIFACT,
};
#[cfg(test)]
pub(crate) use diorama_market::engine::{funding, ledger, AdvanceOutcome, Flushed, ScopeKey};
pub(crate) use diorama_market::rules;

#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod dex_tests;
pub(crate) mod fees;
#[cfg(test)]
mod funding_tests;
mod hl;
#[cfg(test)]
mod ledger_tests;
#[cfg(test)]
mod lighter_tests;
#[cfg(test)]
mod liquidation_tests;
pub(crate) mod metrics;
#[cfg(test)]
mod order_tests;
pub(crate) mod seed;
pub(crate) mod transfer;
#[cfg(test)]
mod transfer_matrix_tests;
#[cfg(test)]
mod waterfall_tests;

pub(crate) use fees::{LedgerRows, TransferBook};
pub(crate) use hl::{
    Applied, ClassTransfer, Deal, DealClass, Direction, HyperliquidSim, UNIFIED_ACTION_REFUSAL,
};
pub(crate) use metrics::RenderMetrics;
pub(crate) use transfer::Transfers;

use diorama_devnet::store;
use diorama_market::Error;
use std::path::PathBuf;

/// Load Hyperliquid's engine from its state file (absent = first boot,
/// empty): `terminal_orders` is the deployment's `orderStatus` history
/// bound, `rules` the venue's. The engine saves back to the same file.
pub(crate) fn load(
    path: PathBuf,
    terminal_orders: usize,
    rules: rules::Rules,
) -> crate::error::Result<Sim> {
    let mut state = store::load::<SimState>(&path, ARTIFACT)?.unwrap_or_default();
    // A loaded account's scenario provenance is its persisted fixture.
    for account in state.accounts.values_mut() {
        account.scripted = seed::fixture_of(account.control.clone())
            .is_some_and(|fixture| fixture.changes_account_state());
    }
    let saver: Saver = Box::new(move |snapshot: &SimState| {
        // The engine speaks the market core's faults; a store write fault
        // keeps its text (and its HTTP class) as the core's venue fault.
        store::save(&path, snapshot, ARTIFACT).map_err(|e| Error::Venue {
            reason: crate::error::Error::from(e).to_string(),
        })
    });
    Ok(Sim::new(
        state,
        Some(saver),
        (terminal_orders, rules),
        crate::now_ms,
    ))
}

/// An in-memory engine under Hyperliquid's rules (tests only: no production
/// path builds one).
#[cfg(test)]
pub(crate) fn memory() -> Sim {
    memory_with(crate::hyperliquid::rules())
}

/// An in-memory engine under `rules` (tests only).
#[cfg(test)]
pub(crate) fn memory_with(rules: rules::Rules) -> Sim {
    Sim::new(SimState::default(), None, (1024, rules), crate::now_ms)
}

/// The base perp taker rate under Hyperliquid's rules (the tests' figure).
#[cfg(test)]
pub(crate) fn taker_fee() -> rust_decimal::Decimal {
    hl().fees.perp.taker
}

/// The base perp maker rate under Hyperliquid's rules (the tests' figure).
#[cfg(test)]
pub(crate) fn maker_fee() -> rust_decimal::Decimal {
    hl().fees.perp.maker
}

/// What the moved engine tests share: the venue's fixtures and the names
/// their modules used to import.
#[cfg(test)]
pub(crate) mod test_prelude {
    pub(crate) use super::{feed_with, feed_with_funding, hl, maker_fee, meta_with_table, taker_fee, Sim};
    pub(crate) use crate::feed::MarketFeed;
    pub(crate) use alloy_primitives::Address;
    pub(crate) use diorama_market::mode::{AccountMode, MarginMode};
    pub(crate) use diorama_market::Error;
    pub(crate) use rust_decimal::Decimal;
}

#[cfg(test)]
use crate::feed::MarketFeed;

/// Hyperliquid's rules: the tests' venue.
#[cfg(test)]
pub(crate) fn hl() -> rules::Rules {
    crate::hyperliquid::rules()
}

/// The sim tests' feed fixture: one market per triple with a rate-free ctx
/// (`crate::wire::test_ctx`), stamped at `now_ms = 1`. The account tests
/// share it through `super::*`.
#[cfg(test)]
pub(crate) fn feed_with(marks: &[(&str, &str, &str)]) -> MarketFeed {
    let feed = MarketFeed::memory(marks.iter().map(|(c, _, _)| c.to_string()).collect());
    for (coin, mark, oracle) in marks {
        feed.put_ctx(coin.to_string(), crate::wire::test_ctx(mark, oracle), 1);
    }
    feed
}

/// [`feed_with`] plus the default dex's meta (the account math reads the
/// meta from the feed: maintenance tiers, leverage bounds).
#[cfg(test)]
pub(crate) fn feed_with_meta(marks: &[(&str, &str, &str)], meta: crate::wire::Meta) -> MarketFeed {
    let feed = feed_with(marks);
    feed.put_meta(meta, crate::now_ms());
    feed
}

/// The same fixture with the published hourly rate on every coin: the
/// funding tests opt in (see `test_ctx` for why the shared fixture is
/// rate-free).
#[cfg(test)]
pub(crate) fn feed_with_funding(marks: &[(&str, &str, &str)]) -> MarketFeed {
    let feed = feed_with(marks);
    for (coin, mark, oracle) in marks {
        feed.put_ctx(coin.to_string(), crate::wire::funding_ctx(mark, oracle), 1);
    }
    feed
}

/// A `Meta` with the given assets (the sim's fixtures: the waterfall's
/// maintenance tiers and the order tests' book both read it).
#[cfg(test)]
pub(crate) fn meta_of(assets: &[(&str, u32)]) -> crate::wire::Meta {
    let mut m: crate::wire::Meta = serde_json::from_str(r#"{"universe": []}"#).unwrap();
    for (coin, max_leverage) in assets {
        m.universe.push(crate::wire::AssetInfo {
            name: (*coin).into(),
            sz_decimals: 4,
            max_leverage: *max_leverage,
            margin_table_id: None,
            only_isolated: None,
            is_delisted: None,
            margin_mode: None,
            ..Default::default()
        });
    }
    m
}

/// A `Meta` with one asset.
#[cfg(test)]
pub(crate) fn meta_with(coin: &str, max_leverage: u32) -> crate::wire::Meta {
    meta_of(&[(coin, max_leverage)])
}

/// A `Meta` whose one asset carries a margin table (the account tests'
/// leverage tiers).
#[cfg(test)]
pub(crate) fn meta_with_table(coin: &str, max_leverage: u32) -> crate::wire::Meta {
    crate::wire::Meta {
        universe: vec![crate::wire::AssetInfo {
            name: coin.to_string(),
            sz_decimals: 5,
            max_leverage,
            margin_table_id: Some(50),
            only_isolated: None,
            is_delisted: None,
            margin_mode: None,
            ..Default::default()
        }],
        margin_tables: vec![(
            50,
            crate::wire::MarginTable {
                description: String::new(),
                margin_tiers: vec![crate::wire::MarginTier {
                    lower_bound: rust_decimal::Decimal::ZERO,
                    max_leverage,
                }],
            },
        )],
        collateral_token: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::test_prelude::*;
    use crate::sim::account::Account;
    use alloy_primitives::Address;
    use seed::AccountSeed;
    use alloy_primitives::address;

    /// The default dex's served state under Hyperliquid's rules.
    fn served_default(account: &Account, feed: &MarketFeed) -> crate::wire::ClearinghouseState {
        crate::render::clearinghouse(account, feed, &hl(), "", 1).unwrap()
    }

    /// A unified account's **sim-level** class transfer applies: this function is
    /// the CoreWriter action 7 path — the margin agent contract's own
    /// `transferUsdClass`, which is how a unified agent recalls its perp-class
    /// cash (realized PnL) to spot for the Core→EVM bridge. The *user-signed* API
    /// action is what is disabled ("Action disabled when unified account is
    /// active", measured on testnet 2026-11-18), and that refusal lives at the API
    /// layer (`user_actions::refuse_on_unified`), pinned by the exchange tests.
    /// Refusing here stranded the agent's realized PnL: measured 2026-11-22, a
    /// unified book's recall asked for spot 43.328106 + perp cash 0.287176 against
    /// a 43.328106 available, the class leg was refused, and the close deferred
    /// forever — every earlier close had a *negative* perp ledger, which is why it
    /// never showed. It is an `Applied`, never an `Err`, because an error would
    /// stall the bridge's block scan.
    /// Scenario time is a first-class, reversible fact: the offset that
    /// `/control/advance` accumulates can be read and returned to zero without
    /// `/control/reset` (which would blank the venue). Measured live
    /// 2026-11-22: a persisted +1,991,000 ms jump had every funding boundary
    /// firing 33 minutes early with no read route and no way back.
    /// **The name is the agent binding**: re-approving a name rotates it, and
    /// the superseded wallet's authority dies. The enforcement's revocation
    /// re-points each tracked name at `DEAD_ADDRESS`; deduplicating by wallet
    /// kept the revoked key authenticating after the full waterfall (measured
    /// 2026-11-23).
    #[test]
    fn reapproving_a_name_rotates_the_agent_binding() {
        let sim = crate::sim::memory();
        let account = Address::new([7u8; 20]);
        let agent_a = Address::new([1u8; 20]);
        let dead = address!("000000000000000000000000000000000000dEAD");
        sim.note_agent(account, agent_a, "trading").unwrap();
        assert_eq!(sim.agents_of(account), vec![(agent_a, "trading".to_string())]);
        // The venue's signer lookup resolves the live agent...
        assert_eq!(sim.signer_account(agent_a).unwrap(), Some(account.into()));
        // ...the rotation retires it...
        sim.note_agent(account, dead, "trading").unwrap();
        assert_eq!(sim.agents_of(account), vec![(dead, "trading".to_string())]);
        assert_eq!(sim.signer_account(agent_a).unwrap(), None, "the superseded wallet's authority died with its row");
        // ...and the dead binding itself still reads (nobody holds its key).
        assert_eq!(sim.signer_account(dead).unwrap(), Some(account.into()));
    }

    /// A state file the wallet-dedup era wrote carries both rows (the agent and
    /// the revocation's dead binding) under one name; the load folds them to
    /// the last binding per name.
    #[test]
    fn the_load_folds_superseded_agent_rows_to_the_last_binding() {
        let account = Address::new([7u8; 20]);
        let agent_a = Address::new([1u8; 20]);
        let dead = address!("000000000000000000000000000000000000dEAD");
        let mut state = SimState::default();
        let entry = state.accounts.entry(account.into()).or_default();
        entry.agents = vec![
            account::AgentWallet { wallet: agent_a, name: "trading".to_string() },
            account::AgentWallet { wallet: dead, name: "trading".to_string() },
        ];
        state.migrate();
        assert_eq!(
            state.accounts[&diorama_market::id::AccountId::from(account)].agents,
            vec![account::AgentWallet { wallet: dead, name: "trading".to_string() }],
            "the last row per name is the newest binding"
        );
    }

    #[test]
    fn the_scenario_clock_offset_is_readable_and_settable() {
        let sim = crate::sim::memory();
        assert_eq!(sim.clock_offset().unwrap(), 0);
        sim.set_clock_offset(1_991_000).unwrap();
        assert_eq!(sim.clock_offset().unwrap(), 1_991_000);
        let wall = 1_795_352_400_000u64;
        assert_eq!(sim.clock(wall).unwrap(), wall + 1_991_000);
        sim.set_clock_offset(0).unwrap();
        assert_eq!(sim.clock(wall).unwrap(), wall);
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one scenario: fund, transfer, and the identity measured in one body
    fn a_unified_account_class_transfers_at_the_sim_level() {
        let feed = feed_with(&[("HYPE", "87.87", "87.87")]);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xb0);
        let usdc = TokenRef {
            index: account::COLLATERAL_TOKEN,
            coin: "USDC",
        };
        sim.deal(
            &feed,
            &Deal {
                address: a,
                class: DealClass::Perp,
                coin: None,
                dex: None,
                amount: "10".parse().unwrap(),
            },
        )
        .unwrap();
        sim.credit_spot(a, usdc, "5".parse().unwrap()).unwrap();
        sim.set_mode(a, crate::wire::UserAbstraction::UnifiedAccount, &feed)
            .unwrap();
        // The switch merged the perp cash into spot: 15 on one balance.
        let before = sim.account(a).unwrap().unwrap();
        assert_eq!(before.spot[&0].total, Decimal::from(15));

        // The fixture merged the perp cash into spot (15 on one balance, perp 0),
        // so the deposit leg runs first: spot funds the perp class.
        let applied = sim
            .usd_class_transfer(
                a,
                &ClassTransfer {
                    token: usdc,
                    amount: Decimal::ONE,
                    direction: Direction::ToPerp,
                },
                &feed,
            )
            .unwrap();
        assert!(matches!(applied, Applied::Applied), "the deposit leg applies");
        assert_eq!(
            sim.account(a).unwrap().unwrap().spot[&0].total,
            Decimal::from(14)
        );
        // ToSpot: the agent's recall leg — the perp class's cash returns to the
        // one spot pool, which is the leg the Core→EVM bridge needs.
        let applied = sim
            .usd_class_transfer(
                a,
                &ClassTransfer {
                    token: usdc,
                    amount: Decimal::ONE,
                    direction: Direction::ToSpot,
                },
                &feed,
            )
            .unwrap();
        assert!(matches!(applied, Applied::Applied), "the recall leg applies");
        assert_eq!(
            sim.account(a).unwrap().unwrap().spot[&0].total,
            Decimal::from(15),
            "the two legs round-trip"
        );
    }

    /// A *standard* account keeps its two ledgers: the perp side's cash bounds
    /// the class transfer, exactly as before.
    #[test]
    fn standard_class_transfer_still_bounded_by_the_perp_view() {
        let feed = feed_with(&[("HYPE", "87.87", "87.87")]);
        let meta = meta_with_table("HYPE", 10);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xb1);
        sim.deal(
            &feed,
            &Deal {
                address: a,
                class: DealClass::Perp,
                coin: None,
                dex: None,
                amount: "0.79".parse().unwrap(),
            },
        )
        .unwrap();
        let transfer = ClassTransfer {
            token: TokenRef {
                index: account::COLLATERAL_TOKEN,
                coin: "USDC",
            },
            amount: "7.95".parse().unwrap(),
            direction: Direction::ToSpot,
        };
        let applied = sim.usd_class_transfer(a, &transfer, &feed).unwrap();
        assert!(
            matches!(applied, Applied::Refused),
            "the perp view's cash still bounds a standard account"
        );
        let _ = &meta;
    }

    /// The bridge's effects take the state lock; a re-entrant lock (calling
    /// `clock()` while holding it) deadlocks the whole service. Guarded with
    /// a timeout so a regression fails the test instead of hanging CI.
    #[test]
    fn bridge_effects_do_not_self_deadlock() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let sim = sim;
            sim.credit_spot(
                a,
                TokenRef {
                    index: 0,
                    coin: "USDC",
                },
                Decimal::from(5),
            )
            .unwrap();
            sim.usd_class_transfer(
                a,
                &ClassTransfer {
                    token: TokenRef {
                        index: 0,
                        coin: "USDC",
                    },
                    amount: Decimal::ONE,
                    direction: Direction::ToPerp,
                },
                &feed,
            )
            .unwrap();
            sim.spot_send(
                (a.into(), Address::repeat_byte(0xbb).into()),
                TokenRef {
                    index: 0,
                    coin: "USDC",
                },
                Decimal::ONE,
                (fees::RowKind::SpotTransfer, &feed),
            )
            .unwrap();
            let _ = &feed;
            tx.send(()).unwrap();
        });
        // 20 s: a deadlock never answers, so the budget only has to outlast a
        // loaded parallel test run (5 s flaked once on a full-workspace run,
        // 10 s once under a full-workspace run + a build).
        rx.recv_timeout(std::time::Duration::from_secs(20))
            .expect("the bridge effects must not self-deadlock");
    }

    #[test]
    fn deal_creates_and_raises() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        assert!(sim.account(a).unwrap().is_none());
        let after = sim
            .deal(
                &feed,
                &Deal {
                    address: a,
                    class: DealClass::Perp,
                    coin: None,
                    dex: None,
                    amount: "100.5".parse().unwrap(),
                },
            )
            .unwrap();
        assert_eq!(after, "100.5".parse::<Decimal>().unwrap());
        let after = sim
            .deal(
                &feed,
                &Deal {
                    address: a,
                    class: DealClass::Perp,
                    coin: None,
                    dex: None,
                    amount: "0.5".parse().unwrap(),
                },
            )
            .unwrap();
        assert_eq!(after, "101".parse::<Decimal>().unwrap());
    }

    /// A zero check count is a caller error, not one liquidation check: the
    /// old `max(1)` silently changed the scenario's cadence.
    #[test]
    fn advance_refuses_a_zero_check_count() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        let sim = crate::sim::memory();
        let err = sim.advance(&feed, 60, 0).unwrap_err();
        assert!(matches!(err, Error::BadRequest { .. }), "{err}");
    }

    /// The verifier's critical find: an amount that overflows must be refused
    /// cleanly (a panic under the state lock poisons every account path).
    #[test]
    #[allow(clippy::too_many_lines)] // one transition table: splitting it would hide the rule
    fn overflow_is_refused_not_panicked() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![crate::wire::SpotToken {
                name: "USDC".into(),
                sz_decimals: 8,
                wei_decimals: 8,
                index: 0,
                is_canonical: true,
                evm_contract: None,
                token_id: None,
                full_name: None,
                deployer_trading_fee_share: Decimal::ZERO,
            }],
            universe: vec![],
        });
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        let max = Decimal::MAX;
        sim.deal(
            &feed,
            &Deal {
                address: a,
                class: DealClass::Perp,
                coin: None,
                dex: None,
                amount: max,
            },
        )
        .unwrap();
        let err = sim
            .deal(
                &feed,
                &Deal {
                    address: a,
                    class: DealClass::Perp,
                    coin: None,
                    dex: None,
                    amount: Decimal::ONE,
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::Overflow { .. }), "{err}");
        // The state is intact and readable (no poison).
        assert!(!sim.is_poisoned());
        assert_eq!(sim.account(a).unwrap().unwrap().perp_balance(""), max);
        let err = sim
            .deal(
                &feed,
                &Deal {
                    address: a,
                    class: DealClass::Spot,
                    coin: Some("USDC".into()),
                    dex: None,
                    amount: max,
                },
            )
            .unwrap();
        assert_eq!(err, max);
        let err = sim
            .deal(
                &feed,
                &Deal {
                    address: a,
                    class: DealClass::Spot,
                    coin: Some("USDC".into()),
                    dex: None,
                    amount: Decimal::ONE,
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::Overflow { .. }), "{err}");
    }

    /// A spot drain may not take the holding below zero — the measured
    /// 2026-10-27 `2dbf72` artifact (42.646688 − 48.9 = −6.253312). The
    /// negative row made the indexer's `hold <= total` `CHECK` reject the
    /// tick and left the series with an unrecorded hole.
    #[test]
    fn a_spot_deal_cannot_overdraw_the_balance() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![crate::wire::SpotToken {
                name: "USDC".into(),
                sz_decimals: 8,
                wei_decimals: 8,
                index: 0,
                is_canonical: true,
                evm_contract: None,
                token_id: None,
                full_name: None,
                deployer_trading_fee_share: Decimal::ZERO,
            }],
            universe: vec![],
        });
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        let deal = |amount: &str| Deal {
            address: a,
            class: DealClass::Spot,
            coin: Some("USDC".into()),
            dex: None,
            amount: amount.parse().unwrap(),
        };

        assert_eq!(sim.deal(&feed, &deal("10")).unwrap(), Decimal::from(10));
        let err = sim.deal(&feed, &deal("-11")).unwrap_err();
        assert!(matches!(err, Error::BadRequest { .. }), "{err}");
        assert_eq!(
            sim.account(a).unwrap().unwrap().spot.get(&0).unwrap().total,
            Decimal::from(10),
            "the refused drain must not move the balance"
        );
        assert_eq!(
            sim.deal(&feed, &deal("-10")).unwrap(),
            Decimal::ZERO,
            "an exact drain to zero is allowed"
        );
    }

    /// The arithmetic family's division half: a zero divisor is a named fault
    /// (`Decimal`'s `/` panics on it, the same measured hazard as the
    /// overflow above), and `ratio_or` is the domain's fallback reading.
    #[test]
    fn division_by_zero_is_named_and_ratios_fall_back() {
        let err = super::account::div(Decimal::ONE, Decimal::ZERO, "test ratio").unwrap_err();
        assert!(matches!(err, Error::DivideByZero { .. }), "{err}");
        assert_eq!(
            super::account::ratio_or(Decimal::ONE, Decimal::ZERO, Decimal::ZERO),
            Decimal::ZERO
        );
        assert_eq!(
            super::account::ratio_or(Decimal::from(6), Decimal::from(3), Decimal::ZERO),
            Decimal::from(2)
        );
    }

    /// The served `time` is wall even after `advance` or a chain-clock jump:
    /// it is the read's freshness, not the scenario's timeline. The internal
    /// clock still advances for funding/liquidation.
    #[test]
    fn served_time_is_wall_not_scenario_time() {
        let feed = MarketFeed::memory(vec![]);
        let sim = crate::sim::memory();
        assert_eq!(Sim::served_time(1_000), 1_000);
        sim.advance(&feed, 60, 1).unwrap();
        assert_eq!(
            Sim::served_time(1_000),
            1_000,
            "advance must not future-stamp the observation"
        );
        assert_eq!(
            sim.clock(1_000).unwrap(),
            61_000,
            "the internal scenario clock still advances"
        );
        sim.observe_chain_time(700_000);
        assert_eq!(
            Sim::served_time(500_000),
            500_000,
            "the wire time is wall; the venue chain clock is a separate fact"
        );
    }

    #[test]
    fn empty_seed_is_refused() {
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xbb);
        let seed: AccountSeed = serde_json::from_str("{}").unwrap();
        let err = sim.set_account(a, seed).unwrap_err();
        assert!(matches!(err, Error::BadRequest { .. }), "{err}");
        assert!(sim.account(a).unwrap().is_none());
    }

    /// `set_account` is a patch, not a replace: a perp-only seed keeps the
    /// account's spot balances (their `venue_mock` contract; measured
    /// divergence fixed 2026-10-23 — the deal-spot-then-seed sequence used to
    /// lose the deal).
    #[test]
    #[allow(clippy::too_many_lines)] // one transition table: splitting it would hide the rule
    fn set_account_is_a_patch_not_a_replace() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![crate::wire::SpotToken {
                name: "USDC".into(),
                sz_decimals: 8,
                wei_decimals: 8,
                index: 0,
                is_canonical: true,
                evm_contract: None,
                token_id: None,
                full_name: None,
                deployer_trading_fee_share: Decimal::ZERO,
            }],
            universe: vec![],
        });
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        sim.deal(
            &feed,
            &Deal {
                address: a,
                class: DealClass::Spot,
                coin: Some("USDC".into()),
                dex: None,
                amount: Decimal::from(250),
            },
        )
        .unwrap();
        sim.set_account(
            a,
            serde_json::from_str(
                r#"{
                    "marginSummary": {"accountValue": "100", "totalNtlPos": "0", "totalRawUsd": "100", "totalMarginUsed": "0"}
                }"#,
            )
            .unwrap(),
        )
        .unwrap();
        let account = sim.account(a).unwrap().unwrap();
        assert_eq!(
            account.perp_balance(""),
            Decimal::from(100),
            "the named summary landed"
        );
        assert_eq!(
            account.spot.get(&0).map(|s| s.total),
            Some(Decimal::from(250)),
            "the unnamed spot balance survived the perp-only seed"
        );

        // A named balances list replaces the spot side (and a named empty one clears).
        sim.set_account(a, serde_json::from_str(r#"{"spotBalances": []}"#).unwrap())
            .unwrap();
        assert!(sim.account(a).unwrap().unwrap().spot.is_empty());
    }

    /// A control write is durable provenance: the served `controlOwned` stays
    /// true after the mark clears, and only an explicit fixture/account clear
    /// removes it. The measured 5195/4a ticks were served as ordinary market
    /// observations because the flag was derived from marks alone.
    #[test]
    fn a_control_write_marks_the_account_and_clears_explicitly() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xcc);
        sim.set_account(
            a,
            serde_json::from_str(
                r#"{
                    "marginSummary": {"accountValue": "0.5", "totalNtlPos": "0", "totalRawUsd": "0.5", "totalMarginUsed": "0"},
                    "spotBalances": [{"coin": "USDC", "token": 0, "hold": "0", "total": "0.5", "entryNtl": "0"}],
                    "userAbstraction": "unifiedAccount"
                }"#,
            )
            .unwrap(),
        )
        .unwrap();
        let account = sim.account(a).unwrap().unwrap();
        let served = served_default(&account, &feed);
        assert!(served.control_owned, "a balance patch is a control write");
        assert_eq!(served.margin_summary.total_raw_usd, "0.5".parse().unwrap());

        assert!(sim.clear_control_fixture(a).unwrap());
        let account = sim.account(a).unwrap().unwrap();
        let served = served_default(&account, &feed);
        assert!(
            !served.control_owned,
            "an explicit fixture clear restores market provenance"
        );
        assert_eq!(
            served.margin_summary.total_raw_usd,
            "0.5".parse().unwrap(),
            "balances survive the fixture clear"
        );

        assert!(sim.clear_account(a).unwrap());
        assert!(
            sim.account(a).unwrap().is_none(),
            "the destructive clear removes the account"
        );
        assert!(!sim.clear_account(a).unwrap(), "a second clear is a no-op");

        // A mode-only setup patch is not a balance write: it must not poison
        // the account's market provenance.
        sim.set_account(
            a,
            serde_json::from_str(r#"{"userAbstraction": "unifiedAccount"}"#).unwrap(),
        )
        .unwrap();
        let account = sim.account(a).unwrap().unwrap();
        let served = served_default(&account, &feed);
        assert!(
            !served.control_owned,
            "a mode-only patch keeps market provenance"
        );
    }

    /// The account plane follows the held price's posture: a short priced
    /// from a market-posture hold is served at the held mark and without
    /// `controlOwned` (the consumer's venue term reads it as a market); the
    /// same hold in the default posture marks the account owned, as before.
    #[test]
    fn an_account_priced_from_a_market_posture_hold_is_served_as_a_market() {
        use crate::feed::hold::{Hold, Posture, Scope};
        let feed = feed_with(&[("HYPE", "100", "100")]);
        feed.put_meta(meta_with_table("HYPE", 10), 1);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xde);
        sim.set_account(
            a,
            serde_json::from_str(
                r#"{
                    "marginSummary": {"accountValue": "20", "totalNtlPos": "100", "totalRawUsd": "120", "totalMarginUsed": "10"},
                    "assetPositions": [{
                        "type": "oneWay",
                        "position": {
                            "coin": "HYPE", "entryPx": "100", "leverage": {"type": "cross", "value": 10},
                            "marginUsed": "10", "maxLeverage": 10, "positionValue": "100",
                            "returnOnEquity": "0", "szi": "-1", "unrealizedPnl": "0",
                            "cumFunding": {"allTime": "0", "sinceOpen": "0", "sinceChange": "0"}
                        }
                    }]
                }"#,
            )
            .unwrap(),
        )
        .unwrap();
        sim.clear_control_fixture(a).unwrap();
        let at_88 = crate::feed::PriceOverride {
            mark: Decimal::from(88),
            oracle: Decimal::from(88),
        };
        let hold = |posture| Hold {
            posture,
            scope: Scope::Asset,
            since_ms: 1,
            reason: "make price ASSET=WHYPE PCT=-12 MODE=market".into(),
            book: false,
        };
        feed.hold_price("HYPE", at_88, hold(Posture::Market)).unwrap();
        let account = sim.account(a).unwrap().unwrap();
        let served = served_default(&account, &feed);
        assert!(!served.control_owned, "a market-posture hold is served as a market");
        let position = &served.asset_positions[0].position;
        assert_eq!(position.unrealized_pnl, Decimal::from(12), "the short is priced at the held mark");

        feed.hold_price("HYPE", at_88, hold(Posture::Owned)).unwrap();
        let served = served_default(&account, &feed);
        assert!(served.control_owned, "the owned posture marks the account, as before");
    }

    /// The waterfall must not turn a control-plane balance patch into a venue
    /// liquidation. The measured 2026-10-31 10:53 patch on `0x6807…` drove an
    /// active account below maintenance; the backstop took the position and the
    /// operator enforced it. The fixture is the provenance: skip the account
    /// while it is set, and let the ordinary waterfall act once it is cleared.
    #[test]
    fn the_waterfall_skips_a_control_patched_account() {
        let feed = feed_with(&[("HYPE", "100", "100")]);
        feed.put_meta(meta_with_table("HYPE", 10), 1);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xdd);
        sim.set_account(
            a,
            serde_json::from_str(
                r#"{
                    "marginSummary": {"accountValue": "0.1", "totalNtlPos": "8", "totalRawUsd": "8.1", "totalMarginUsed": "0.8"},
                    "assetPositions": [{
                        "type": "oneWay",
                        "position": {
                            "coin": "HYPE", "entryPx": "100", "leverage": {"type": "cross", "value": 10},
                            "marginUsed": "0.8", "maxLeverage": 10, "positionValue": "8",
                            "returnOnEquity": "0", "szi": "-0.08", "unrealizedPnl": "0",
                            "cumFunding": {"allTime": "0", "sinceOpen": "0", "sinceChange": "0"}
                        }
                    }],
                    "spotBalances": [{"coin": "USDC", "token": 0, "hold": "0", "total": "0.1", "entryNtl": "0"}],
                    "userAbstraction": "unifiedAccount"
                }"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            sim.check_all(&feed, 1_000).unwrap().is_empty(),
            "a control-patched account is a scenario input, not a liquidation candidate"
        );
        sim.clear_control_fixture(a).unwrap();
        assert!(
            !sim.check_all(&feed, 1_000).unwrap().is_empty(),
            "once the fixture is cleared, the ordinary waterfall acts on the same book"
        );
    }

    #[test]
    fn reset_blanks_and_bumps_the_epoch() {
        let feed = feed_with(&[("USDC", "1", "1")]);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        sim.deal(
            &feed,
            &Deal {
                address: a,
                class: DealClass::Perp,
                coin: None,
                dex: None,
                amount: Decimal::ONE,
            },
        )
        .unwrap();
        assert_eq!(sim.epoch().unwrap(), 0);
        let epoch = sim.reset().unwrap();
        assert_eq!(epoch, 1);
        assert!(sim.account(a).unwrap().is_none());
    }

    #[test]
    fn advance_jumps_the_clock_and_accrues() {
        let feed = feed_with_funding(&[("BTC", "100", "100")]);
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        sim.set_account(
            a,
            serde_json::from_str(
                r#"{
                    "marginSummary": {"accountValue": "100", "totalNtlPos": "100", "totalRawUsd": "0", "totalMarginUsed": "10"},
                    "assetPositions": [{
                        "type": "oneWay",
                        "position": {
                            "coin": "BTC", "entryPx": "100", "leverage": {"type": "cross", "value": 10},
                            "marginUsed": "10", "maxLeverage": 20, "positionValue": "100",
                            "returnOnEquity": "0.0", "szi": "1.0", "unrealizedPnl": "0.0",
                            "cumFunding": {"allTime": "0.0", "sinceOpen": "0.0", "sinceChange": "0.0"}
                        }
                    }]
                }"#,
            )
            .unwrap(),
        )
        .unwrap();
        let before = sim.account(a).unwrap().unwrap().perp_balance("");
        let outcome = sim.advance(&feed, 3600, 1).unwrap();
        assert_eq!(outcome.advanced_ms, 3_600_000);
        let after = sim.account(a).unwrap().unwrap().perp_balance("");
        // One hour of funding at rate 1.25e-5 on oracle 100, long 1.0: paid.
        assert_eq!(before - after, Decimal::new(125, 5));
    }

    /// Portfolio margin is refused by name (CoreWriter action 16's value 3
    /// and the control patch alike): its cross-asset portfolio is the venue's
    /// own accounting; `unifiedAccount` is the modeled single balance.
    #[test]
    fn portfolio_margin_is_refused_by_name() {
        let sim = crate::sim::memory();
        let feed = MarketFeed::memory(Vec::new());
        let a = Address::repeat_byte(0xaa);
        let refused = sim.set_mode(a, crate::wire::UserAbstraction::PortfolioMargin, &feed);
        assert!(refused.is_err(), "portfolio margin is not modeled");
        assert!(refused
            .unwrap_err()
            .to_string()
            .contains("portfolio margin"));
        assert_eq!(
            sim.account(a).unwrap().map(|acc| acc.mode),
            None,
            "nothing entered the state"
        );
        sim.set_mode(a, crate::wire::UserAbstraction::UnifiedAccount, &feed)
            .unwrap();
        assert_eq!(
            sim.account(a).unwrap().unwrap().mode,
            crate::wire::UserAbstraction::UnifiedAccount
        );
    }

    /// The state round trip: what a save writes is what a load serves — the
    /// durability the per-block writer and the restart legs rely on.
    #[test]
    fn the_state_round_trips_through_the_file() {
        let dir = std::env::temp_dir().join(format!("venue-sim-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sim.json");
        let a = Address::repeat_byte(0xaa);
        let sim = crate::sim::load(path.clone(), 1024, crate::hyperliquid::rules()).unwrap();
        sim.credit_spot(
            a,
            TokenRef {
                index: 0,
                coin: "USDC",
            },
            Decimal::from(250),
        )
        .unwrap();
        sim.save().unwrap();
        let reloaded = crate::sim::load(path, 1024, crate::hyperliquid::rules()).unwrap();
        let total = reloaded
            .account(a)
            .unwrap()
            .unwrap()
            .spot
            .get(&0)
            .map(|e| e.total);
        assert_eq!(total, Some(Decimal::from(250)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The two tails are distinct: `mutate_account` batches (`touch` leaves
    /// the dirty flag for the block writer), `mutate_state` saves
    /// (`mark_dirty` clears it).
    #[test]
    fn the_durable_writer_saves_and_the_batched_one_defers() {
        let sim = crate::sim::memory();
        let a = Address::repeat_byte(0xaa);
        sim.note_agent(a, Address::repeat_byte(0xbb), "bot")
            .unwrap();
        assert_eq!(sim.save_if_dirty().unwrap(), Flushed::Written); // the batched tail left it dirty
        let now = crate::now_ms();
        sim.use_nonce(a, now, now).unwrap();
        assert_eq!(sim.save_if_dirty().unwrap(), Flushed::Clean); // the durable tail already saved
    }

    /// The account verbs' shared tail: a plain mutation marks the sim dirty
    /// (the bridge's per-block save is driven by this flag).
    #[test]
    fn the_account_verbs_mark_the_sim_dirty() {
        let sim = crate::sim::memory();
        assert_eq!(sim.save_if_dirty().unwrap(), Flushed::Clean);
        sim.note_agent(
            Address::repeat_byte(0xaa),
            Address::repeat_byte(0xbb),
            "bot",
        )
        .unwrap();
        assert_eq!(sim.save_if_dirty().unwrap(), Flushed::Written);
    }

    /// The `/exchange` signer rule: an account resolves to itself, an API
    /// wallet to the account that registered it, an unknown address to
    /// nothing, and a wallet two accounts registered is refused by name.
    #[test]
    fn the_recovered_signer_resolves_to_its_owner() {
        let feed = feed_with(&[("ETH", "100", "100")]);
        let sim = crate::sim::memory();
        let owner = Address::repeat_byte(0xa1);
        let agent = Address::repeat_byte(0xa2);
        assert_eq!(sim.signer_account(owner).unwrap(), None, "untouched");
        sim.deal(
            &feed,
            &Deal {
                address: owner,
                class: DealClass::Perp,
                coin: None,
                dex: None,
                amount: Decimal::ONE,
            },
        )
        .unwrap();
        assert_eq!(sim.signer_account(owner).unwrap(), Some(owner.into()));
        assert_eq!(sim.signer_account(agent).unwrap(), None);
        sim.note_agent(owner, agent, "bot").unwrap();
        assert_eq!(sim.signer_account(agent).unwrap(), Some(owner.into()));

        // A second account registering the same wallet is ambiguous: refused
        // rather than guessed.
        let other = Address::repeat_byte(0xa3);
        sim.deal(
            &feed,
            &Deal {
                address: other,
                class: DealClass::Perp,
                coin: None,
                dex: None,
                amount: Decimal::ONE,
            },
        )
        .unwrap();
        sim.note_agent(other, agent, "bot").unwrap();
        let err = sim.signer_account(agent).unwrap_err();
        assert!(
            err.to_string().contains("registered by more than one account"),
            "{err}"
        );
    }
}
