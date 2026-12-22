//! The account plane's model: accounts, positions, and the pure math that
//! turns them into the venue's served shapes.
//!
//! The internal truth is the *inputs* — the perp wallet's raw USDC balance,
//! positions with entry prices, spot balances — and every served figure is
//! computed from them against the live marks, so the identity the consumer gates on
//! (`accountValue == totalRawUsd + Σ signed(positionValue)`) holds by
//! construction:
//!
//! ```text
//! totalRawUsd   = balance − Σ szi·entryPx
//! accountValue  = balance + Σ szi·(mark − entryPx) = totalRawUsd + Σ szi·mark
//! ```
//!
//! (verified exact on the live sample, `wire::tests::live_sample_identity_holds`).
use crate::instrument::Registry;
use super::ledger::{shared, FillEffect, UserFill, UserFunding};
use crate::rules::{MarginSchedule, Rules, TransferRule};
use crate::{Error, Result};
use crate::scope::scope_of;
use crate::plane::Prices;
use crate::market::Market;
use crate::mode::{AccountMode, MarginMode};
use crate::view::{FundingTotals, PositionView, Summary};
use alloy_primitives::Address;
use crate::id::AccountId;
use crate::scope::Scope;
use crate::margin::{maintenance_of, tier_at};
pub use crate::margin::{
    solve_liquidation_px, zero_price, LiquidationLeg, MaintenanceTier, ZeroPriceLeg,
};
pub use crate::side::Direction;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The margin mode's wire string (the venue's own vocabulary): one spelling.
pub const ISOLATED_MARGIN: &str = "isolated margin";

/// The checked-money contexts, one spelling each (they name the field in every
/// overflow/zero-division fault).
pub const COST_BASIS: &str = "cost basis";
pub const FILL_NOTIONAL: &str = "fill notional";
/// The perp class's USD digits: what `usdClassTransfer` and the withdrawable
/// precompile count in, and what a dex ledger holds whole.
const PERP_USD_DIGITS: u32 = 6;

/// One dex's clearinghouse ledger of an account: the raw collateral balance
/// (before cost basis; USDC on the default dex, the dex's own collateral
/// token on a builder dex) and the sim clock (ms) its funding was last
/// accrued to. The real venue keeps one such clearinghouse per (user, dex).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct DexLedger {
    #[serde(default)]
    pub balance: Decimal,
    /// The sim clock (ms) funding was last accrued to (0 = never).
    #[serde(default)]
    pub funded_at_ms: u64,
}

/// One simulated account (persisted). The fields are the *inputs*; the wire
/// shape is derived per read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Account {
    /// The perp clearinghouses, one per dex (`""` = the default dex). Cross
    /// margin of different dexes never shares: each ledger funds only its own
    /// dex's positions.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub perps: BTreeMap<Scope, DexLedger>,
    /// The single USDC balance a state file written before the per-dex
    /// ledgers carries. Read on load and folded into `perps[""]` by
    /// [`Account::migrate_legacy`]; never written back.
    #[serde(default, rename = "perp_balance", skip_serializing)]
    pub legacy_perp_balance: Option<Decimal>,
    /// The single funding stamp of the same older files (see above).
    #[serde(default, rename = "funded_at_ms", skip_serializing)]
    pub legacy_funded_at_ms: Option<u64>,
    #[serde(default)]
    pub positions: BTreeMap<String, Position>,
    /// Spot balances by token index (USDC = 0).
    #[serde(default)]
    pub spot: BTreeMap<u32, SpotEntry>,
    #[serde(default = "default_mode")]
    pub mode: AccountMode,
    /// How its venue holds its USDC (the venue's [`crate::rules::Rules::cash`]),
    /// read by every booking. Set by the sim as the account is created or
    /// loaded ([`crate::engine::Sim::with_account`], `Sim::new`); never
    /// persisted (it is the venue's rule, not the account's state).
    #[serde(skip)]
    pub cash: crate::rules::Cash,
    /// The fills this account made, oldest first, bounded (`userFills`).
    /// History only: no account figure reads it.
    #[serde(
        default,
        skip_serializing_if = "shared::is_empty",
        serialize_with = "shared::serialize",
        deserialize_with = "shared::deserialize"
    )]
    pub fills: std::sync::Arc<std::collections::VecDeque<UserFill>>,
    /// The funding payments this account made, oldest first, bounded
    /// (`userFunding`). History only.
    #[serde(
        default,
        skip_serializing_if = "shared::is_empty",
        serialize_with = "shared::serialize",
        deserialize_with = "shared::deserialize"
    )]
    pub fundings: std::sync::Arc<std::collections::VecDeque<UserFunding>>,
    /// The keys this account authorised to sign for it (Hyperliquid's API
    /// wallets, Lighter's API keys); `agents` in a file written before.
    #[serde(default, alias = "agents")]
    pub delegates: crate::signer::Delegates,
    /// The builder fees this account approved (CoreWriter action 12 /
    /// `approveBuilderFee`): builder address to the approved maximum fee rate,
    /// in tenths of a basis point. A later approval for the same builder
    /// overwrites; an approval of 0 revokes (the entry is removed). A plain
    /// map, not an `Arc`: an account approves a handful of builders, so the
    /// clone every read takes is a few entries (unlike the ledgers below).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub builder_approvals: BTreeMap<Address, u64>,
    /// The UTC day (epoch days) of the last scheduled-cancel fire, and the
    /// day's count — the venue caps triggers at 10 per day, reset at 00:00
    /// UTC (docs).
    #[serde(default)]
    pub schedule_fire_day: u64,
    #[serde(default)]
    pub schedule_fires: u32,
    /// The per-coin leverage setting (`updateLeverage`): applied to a
    /// position when it opens, and to an open position immediately — the
    /// venue's own behavior (the setting outlives the position).
    #[serde(default)]
    pub leverage_settings: BTreeMap<String, LeverageSetting>,
    /// The control fixture: the adapter's scenario patch (Hyperliquid's
    /// merged `set_account` patches), kept verbatim for the adapter, which
    /// derives [`Self::scripted`] from it.
    /// The engine never interprets it: [`Self::scripted`] is what it reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<serde_json::Value>,
    /// A scenario patch wrote this account's balances or positions: it is a
    /// simulation input, not a market state, and the waterfall leaves it
    /// alone. The adapter sets it when it applies or clears a patch and when
    /// it loads a state (never persisted: the fixture is the record).
    #[serde(skip)]
    pub scripted: bool,
}

fn default_mode() -> AccountMode {
    AccountMode::Default
}

/// Credit (negative: debit) one dex's ledger in the ledger map itself, so a
/// caller holding a borrow of the account's positions can still settle cash
/// (a disjoint-field borrow, which a method on the whole account is not).
/// The new balance is held as the venue holds cash ([`crate::rules::Cash`]:
/// Lighter's whole base units, each booking floored); it is returned. Pure.
pub fn credit_ledger(
    perps: &mut BTreeMap<Scope, DexLedger>,
    dex: &str,
    (amount, cash): (Decimal, crate::rules::Cash),
    what: &'static str,
) -> Result<Decimal> {
    let ledger = perps.entry(Scope::from(dex)).or_default();
    ledger.balance = cash.held(add(ledger.balance, amount, what)?);
    Ok(ledger.balance)
}

/// The ledger map of a default-scope-only account (a fixture's shorthand).
pub fn default_perps(balance: Decimal, funded_at_ms: u64) -> BTreeMap<Scope, DexLedger> {
    BTreeMap::from([(
        Scope::DEFAULT,
        DexLedger {
            balance,
            funded_at_ms,
        },
    )])
}

impl Account {
    /// Fold the legacy single balance and funding stamp (a state file written
    /// before the per-dex ledgers) into the default dex's ledger. Idempotent:
    /// the legacy fields are consumed, and a ledger the file already carries
    /// wins over them.
    pub fn migrate_legacy(&mut self) {
        let balance = self.legacy_perp_balance.take();
        let stamp = self.legacy_funded_at_ms.take();
        if balance.is_none() && stamp.is_none() {
            return;
        }
        if self.perps.contains_key("") {
            return;
        }
        self.perps.insert(
            Scope::DEFAULT,
            DexLedger {
                balance: balance.unwrap_or_default(),
                funded_at_ms: stamp.unwrap_or_default(),
            },
        );
    }

    /// Fold the agent list a wallet-dedup era wrote into the slot-binding
    /// shape: **the last row per slot wins** (the rows were appended in
    /// approval order, so the last is the newest binding — a revocation's
    /// `DEAD_ADDRESS` row supersedes the agent it retired). The superseded
    /// rows kept a revoked key authenticating after the full liquidation
    /// waterfall (measured 2026-11-23).
    pub fn normalize_agent_bindings(&mut self) {
        self.delegates.fold_slots();
    }

    /// The dex's raw collateral balance (zero for a dex the account never
    /// funded).
    pub fn perp_balance(&self, dex: &str) -> Decimal {
        self.perps.get(dex).map_or(Decimal::ZERO, |l| l.balance)
    }

    /// The dex's ledger, created empty on first touch.
    pub fn ledger_mut(&mut self, dex: &str) -> &mut DexLedger {
        self.perps.entry(Scope::from(dex)).or_default()
    }

    /// The dex's balance for mutation (the ledger is created on first touch).
    pub fn perp_balance_mut(&mut self, dex: &str) -> &mut Decimal {
        &mut self.ledger_mut(dex).balance
    }

    /// The sim clock (ms) the dex's funding was last accrued to (0 = never).
    pub fn funded_at_ms(&self, dex: &str) -> u64 {
        self.perps.get(dex).map_or(0, |l| l.funded_at_ms)
    }

    /// Credit (or, negative, debit) the dex's balance, naming the context in
    /// an overflow; the new balance is returned.
    pub fn credit_perp(
        &mut self,
        dex: &str,
        amount: Decimal,
        what: &'static str,
    ) -> Result<Decimal> {
        credit_ledger(&mut self.perps, dex, (amount, self.cash), what)
    }

    /// The unified account's **one balance per collateral token** (docs, account
    /// abstraction modes: "single balance for each asset. This balance
    /// collateralizes all cross margin positions in that asset and is unified
    /// with spot balance in that asset"; the info endpoint: the spot
    /// clearinghouse state "is the source of truth for trading account balance
    /// across spot and perps"). Every dex's cash moves into the spot balance of
    /// the token the dex margins against, in both directions: a surplus is
    /// credited, a deficit is debited.
    ///
    /// Measured on the live venue's testnet at the mode switch (2026-11-18):
    /// perp-class USDC and a USDC HIP-3 dex's balance both merge into spot,
    /// nothing is lost, and open positions and resting orders stay untouched
    /// (their margin then reads as spot `hold`); a ledger whose collateral token
    /// is not USDC follows the same rule (12.99818 USDH on the `flxn` dex became
    /// 12.99818 USDH on spot, nothing converted to USDC). Measured on mainnet
    /// after trading (2026-11-26, a flat unified account whose last 2,000 fills
    /// carry 1,959 perp closes and +2,396,264 of closed pnl): the perp summary
    /// reads `accountValue 0.0`, `totalRawUsd 0.0` and
    /// `tokenToAvailableAfterMaintenance` equals the spot `total` — realized
    /// pnl, fees and funding settle in the spot balance and nothing stays in a
    /// perp class.
    ///
    /// The dex's cash is `ledger + isolated margin` ([`dex_margin`]): an
    /// isolated open parks its margin on the position, and it is still inside
    /// the spot `total` (the docs' ratio: `available = spotTotal −
    /// isolatedMargin`), so an isolated leg leaves the ledger at minus its
    /// margin and moves nothing.
    ///
    /// A deficit is paid from what the spot balance holds beyond its resting
    /// orders' reserve; the part it cannot pay stays a negative ledger — the
    /// account is under water, and that is the waterfall's to resolve, never a
    /// negative spot balance. A dex whose token the registry cannot name is left
    /// alone. Returns whether anything moved.
    pub fn fold_ledgers_into_spot(&mut self, feed: &dyn Market) -> Result<bool> {
        let mut any = false;
        let dexs: Vec<String> = self.perps.keys().map(|s| s.as_str().to_string()).collect();
        for dex in dexs {
            let token = feed.collateral_token_of(&dex);
            let Some(coin) = feed.token_name(token) else {
                continue;
            };
            let (_, isolated) = dex_margin(self, &dex)?;
            let cash = add(self.perp_balance(&dex), isolated, "unified dex cash")?;
            let moved = if cash.is_sign_negative() {
                -(-cash).min(self.spot_beyond_reserve(token))
            } else {
                cash
            };
            if moved.is_zero() {
                continue;
            }
            credit_entry(
                self,
                crate::market::TokenRef {
                    index: token,
                    coin: &coin,
                },
                moved,
                "unified balance: perp ledger into spot",
            )?;
            let ledger = self.perp_balance_mut(&dex);
            *ledger = sub(*ledger, moved, "unified balance: perp ledger into spot")?;
            any = true;
        }
        Ok(self.collateral_balance_to_wei(feed) || any)
    }

    /// A unified account's collateral balance is an amount of the token: a
    /// whole number of its wei (`weiDecimals`, 8 for USDC). The ledgers' own
    /// arithmetic is exact decimals — a fee is `notional × rate`, a funding
    /// payment `size × oracle × rate` — and once those settle into the spot
    /// balance the total carried digits no token amount has. The balance keeps
    /// the whole wei, rounded down as the spot-balance precompile already reads
    /// it; the fraction of a wei is not an amount the venue's ledger holds.
    ///
    /// Measured 2026-11-26, a flat unified account after an enforcement recall:
    /// the stored total was `0.0000004174697557321225879681`, served as `total
    /// 0.000000417` (the wire's nine digits) beside
    /// `tokenToAvailableAfterMaintenance 0.0000004174697557321225879681`, and as
    /// 41 wei by the precompile — three figures for one balance, and a consumer
    /// that holds the venue to `available + maintenance == balance` refused the
    /// read. The live venue (2026-11-26, three unified accounts with open
    /// positions): `total 1004.29863968`, maintenance `17.287138`, available
    /// `987.01150168` — the balance and the available figure both at the
    /// token's eight digits, the identity exact.
    ///
    /// A resting order's reserve is never cut into, and a token the registry
    /// does not describe is left as it is. Returns whether a balance changed.
    fn collateral_balance_to_wei(&mut self, feed: &dyn Market) -> bool {
        let mut tokens: Vec<u32> = feed
            .collateral_tokens()
            .into_iter()
            .map(|(_, token)| token)
            .collect();
        tokens.push(COLLATERAL_TOKEN);
        let mut any = false;
        for token in tokens {
            let (Some(decimals), Some(entry)) =
                (feed.wei_decimals_of(token), self.spot.get_mut(&token))
            else {
                continue;
            };
            let whole = entry
                .total
                .round_dp_with_strategy(decimals, RoundingStrategy::ToNegativeInfinity);
            if whole != entry.total && whole >= entry.hold {
                entry.total = whole;
                any = true;
            }
        }
        any
    }

    /// What the spot balance of `token` holds beyond its resting orders'
    /// reserve (never negative): the most a perp deficit can take from it.
    fn spot_beyond_reserve(&self, token: u32) -> Decimal {
        self.spot.get(&token).map_or(Decimal::ZERO, |entry| {
            (entry.total - entry.hold.max(Decimal::ZERO)).max(Decimal::ZERO)
        })
    }

    /// Keep an account at the balances the venue's ledger holds after a
    /// settlement: a unified account at its one balance
    /// ([`Self::settle_unified`]), any other at whole micro-dollars per dex
    /// ([`Self::perp_balances_to_micro`]). Returns whether anything changed.
    pub fn settle(&mut self, feed: &dyn Market) -> Result<bool> {
        if self.mode == AccountMode::UnifiedAccount {
            return self.settle_unified(feed);
        }
        Ok(self.perp_balances_to_micro())
    }

    /// A dex ledger's balance is a whole number of micro-dollars, rounded down.
    /// The sim's own arithmetic is exact decimals (a fee is `notional × rate`,
    /// an entry price a quotient), and its remainders stayed in the ledger: the
    /// wire rounds to nine digits, so a balance read as more than it was and a
    /// send of all of it was refused.
    ///
    /// Measured 2026-12-02, a flat standard account after a close: the stored
    /// balance `666.36012299999999999999999995`, served `666.360123`, and a
    /// transfer of `666.360123` refused against the stored figure. The live
    /// venue the same day, 93 funded states of 70 public accounts (standard,
    /// unified and portfolio margin, two dexes): `totalRawUsd` is a whole
    /// number of micro-dollars in every one, up to the double it is printed
    /// from (`121834134.3126550019`).
    fn perp_balances_to_micro(&mut self) -> bool {
        let mut any = false;
        for ledger in self.perps.values_mut() {
            let whole = ledger
                .balance
                .round_dp_with_strategy(PERP_USD_DIGITS, RoundingStrategy::ToNegativeInfinity);
            any |= whole != ledger.balance;
            ledger.balance = whole;
        }
        any
    }

    /// Keep a unified account at its one balance after a settlement (a fill's
    /// realized pnl and fees, a funding payment, a margin release): the merge
    /// the mode switch runs ([`Self::fold_ledgers_into_spot`]). A standard
    /// account's ledgers are its balances and stay where they are. Returns
    /// whether anything moved.
    pub fn settle_unified(&mut self, feed: &dyn Market) -> Result<bool> {
        if self.mode != AccountMode::UnifiedAccount {
            return Ok(false);
        }
        self.fold_ledgers_into_spot(feed)
    }

    /// The dexes the account holds a non-flat position in, sorted (`""`
    /// first). The waterfall walks these: a balance alone carries no risk.
    pub fn position_dexs(&self) -> Vec<String> {
        let dexs: std::collections::BTreeSet<&str> = self
            .positions
            .iter()
            .filter(|(_, p)| !p.szi.is_zero())
            .map(|(coin, _)| scope_of(coin))
            .collect();
        dexs.into_iter().map(str::to_string).collect()
    }

    /// The dexes the account has a clearinghouse in: one with a ledger (it was
    /// funded or traded) or a position. Sorted, `""` first.
    pub fn dexs_with_activity(&self) -> Vec<String> {
        let mut dexs: std::collections::BTreeSet<String> =
            self.perps.keys().map(|s| s.as_str().to_string()).collect();
        dexs.extend(
            self.positions
                .keys()
                .map(|coin| scope_of(coin).to_string()),
        );
        dexs.into_iter().collect()
    }
}

/// One `updateLeverage` setting (the venue stores cross/isolated + value; it
/// outlives the position, exactly as the venue's does).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LeverageSetting {
    /// The margin mode (the wire's `isCross`, named; the aliases and the
    /// tolerant `MarginMode` deserializer migrate pre-enum state files).
    #[serde(alias = "isCross", alias = "is_cross")]
    pub mode: MarginMode,
    pub leverage: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Position {
    /// Signed size (negative = short).
    pub szi: Decimal,
    /// Size-weighted entry price.
    pub entry_px: Decimal,
    pub leverage: MarginMode,
    pub leverage_value: u32,
    /// The initial margin held (seeded; the matching lane maintains it).
    pub margin_used: Decimal,
    /// The isolated margin the account moved onto this position
    /// (`updateIsolatedMargin`; the docs' `leverage.rawUsd`). When set, it is
    /// the position's margin — the derived cross figure does not apply.
    #[serde(default)]
    pub isolated_margin: Decimal,
    /// Cumulative funding, sign = balance delta (negative = paid).
    #[serde(default)]
    pub funding_all_time: Decimal,
    #[serde(default)]
    pub funding_since_open: Decimal,
    #[serde(default)]
    pub funding_since_change: Decimal,
}

impl Position {
    /// The wire `positionValue`: unsigned, |szi|·mark.
    pub fn position_value(&self, mark: Decimal) -> Result<Decimal> {
        mul(self.szi.abs(), mark, "position value")
    }

    /// Unrealized PnL at the mark: szi·(mark − entry).
    pub fn unrealized_pnl(&self, mark: Decimal) -> Result<Decimal> {
        mul(
            self.szi,
            sub(mark, self.entry_px, "mark − entry")?,
            "unrealized PnL",
        )
    }

    /// The cost basis: szi·entry.
    pub fn cost_basis(&self) -> Result<Decimal> {
        mul(self.szi, self.entry_px, COST_BASIS)
    }

    /// The position's direction (a flat size reads as long — the callers
    /// guard the flat case).
    pub fn direction(&self) -> Direction {
        if self.szi.is_sign_negative() {
            Direction::Short
        } else {
            Direction::Long
        }
    }
}

/// The market core's checked arithmetic, under the names the account math
/// and its callers use.
pub use crate::money::{add, sub};
pub use crate::money::{div, mul};
pub use crate::money::ratio_or;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpotEntry {
    pub coin: String,
    pub total: Decimal,
    #[serde(default)]
    pub hold: Decimal,
    #[serde(default)]
    pub entry_ntl: Decimal,
}

/// The account's spot entry for `token`, created zeroed on first touch — the
/// one place the entry's shape is built (the deal, the bridge's credit and
/// the USD class transfer's two directions all go through it).
pub fn spot_entry<'a>(
    account: &'a mut Account,
    token: crate::market::TokenRef<'_>,
) -> &'a mut SpotEntry {
    account
        .spot
        .entry(token.index)
        .or_insert_with(|| SpotEntry {
            coin: token.coin.to_string(),
            total: Decimal::ZERO,
            hold: Decimal::ZERO,
            entry_ntl: Decimal::ZERO,
        })
}

/// Credit a spot entry by `amount`, naming the context in the error; the new
/// total is returned (the deal serves it). The spot lane's one credit.
pub fn credit_entry(
    account: &mut Account,
    token: crate::market::TokenRef<'_>,
    amount: Decimal,
    what: &'static str,
) -> Result<Decimal> {
    let entry = spot_entry(account, token);
    entry.total = add(entry.total, amount, what)?;
    Ok(entry.total)
}

/// Settle one spot **taker** fill into the account's spot ledger.
///
/// The buyer pays the quote token and receives the base; the seller the
/// reverse. Hyperliquid charges spot fees in the token **received** (the base
/// on a buy, the quote on a sell), so the credited amount is net of the fee
/// while the ledger's `fee` stays the USD figure. `entryNtl` is the base's
/// cost basis: it grows by the buy's notional and shrinks pro rata on a sell.
///
/// Holds belong to the resting lane; an IOC never touches them. A balance the
/// account does not have is refused **before** any write (the caller runs this
/// on the account that will keep the result, and a refusal returns early).
/// The spot fee in the **token the fill delivers**.
///
/// The venue charges spot fees in the received token (HL's own rule), so the wire
/// pair `fee` / `feeToken` must agree in units. A buy receives the base token, so
/// its fee is the quote fee divided by the price; a sell receives the quote token,
/// so the quote fee is already the received amount. The ledger deduction is
/// unchanged — [`settle_spot_fill`]/[`settle_spot_maker`] take the quote value and
/// convert. Recording the quote value under the base token made a spot buy's fee
/// read ~price× too large (measured 2026-11-22: `0.0116354` reported under `UETH`
/// where the account's UETH fell by exactly `0.000007`).
pub fn spot_fee_in_received(fee_quote: Decimal, px: Decimal, side: super::order::Side) -> Result<Decimal> {
    match side {
        super::order::Side::Buy => div(fee_quote, px, "spot fee in base"),
        super::order::Side::Sell => Ok(fee_quote),
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one money rule in one place: both directions and their balance checks; splitting it hides the debit/credit pairing"
)]
pub fn settle_spot_fill(
    account: &mut Account,
    base: crate::market::TokenRef<'_>,
    quote: crate::market::TokenRef<'_>,
    side: crate::engine::order::Side,
    quantity: Decimal,
    px: Decimal,
    fee_usd: Decimal,
) -> Result<FillEffect> {
    use crate::engine::order::Side;
    if quantity <= Decimal::ZERO {
        return Err(Error::bad_request("Order size must be positive."));
    }
    let free = |account: &Account, index: u32| -> Decimal {
        account
            .spot
            .get(&index)
            .map(|entry| entry.total - entry.hold)
            .unwrap_or(Decimal::ZERO)
    };
    let notional = mul(quantity, px, "spot notional")?;
    match side {
        Side::Buy => {
            if free(account, quote.index) < notional {
                return Err(Error::bad_request(format!(
                    "Insufficient {} balance to buy {}.",
                    quote.coin, base.coin
                )));
            }
            let received = sub(quantity, div(fee_usd, px, "spot fee in base")?, "spot fee in base")?;
            if received <= Decimal::ZERO {
                return Err(Error::bad_request(
                    "The fee consumes the whole spot fill.",
                ));
            }
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = sub(quote_entry.total, notional, "spot quote debit")?;
            let base_entry = spot_entry(account, base);
            base_entry.total = add(base_entry.total, received, "spot base credit")?;
            base_entry.entry_ntl = add(base_entry.entry_ntl, notional, "spot cost basis")?;
        }
        Side::Sell => {
            if free(account, base.index) < quantity {
                return Err(Error::bad_request(format!(
                    "Insufficient {} balance to sell.",
                    base.coin
                )));
            }
            let proceeds = sub(notional, fee_usd, "spot fee in quote")?;
            if proceeds < Decimal::ZERO {
                return Err(Error::bad_request(
                    "The fee exceeds the spot fill's proceeds.",
                ));
            }
            let base_entry = spot_entry(account, base);
            let old = base_entry.total;
            let new = sub(old, quantity, "spot base debit")?;
            base_entry.entry_ntl = if old > Decimal::ZERO {
                mul(
                    base_entry.entry_ntl,
                    ratio_or(new, old, Decimal::ZERO),
                    "spot cost basis",
                )?
            } else {
                Decimal::ZERO
            };
            base_entry.total = new;
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = add(quote_entry.total, proceeds, "spot quote credit")?;
        }
    }
    Ok(FillEffect {
        start_position: Decimal::ZERO,
        closed_pnl: Decimal::ZERO,
        dir: match side {
            Side::Buy => "Buy",
            Side::Sell => "Sell",
        },
    })
}

/// Reserve `amount` of the token's spot balance for a resting order: the
/// free balance (total − hold) must cover it; the venue's spot `hold` is a
/// reservation on the total, not a second balance.
pub fn spot_reserve(
    account: &mut Account,
    token: crate::market::TokenRef<'_>,
    amount: Decimal,
) -> Result<()> {
    if amount <= Decimal::ZERO {
        return Ok(());
    }
    // The ref carries the token's served name: this call creates the entry
    // when the account never held the token, and an empty name would serve
    // `coin: ""` on spotClearinghouseState (measured 2026-11-23).
    let entry = spot_entry(account, token);
    let free = sub(entry.total, entry.hold, "spot free")?;
    if free < amount {
        return Err(Error::refused(
            crate::Refusal::SpotBalance,
            "Insufficient spot balance to rest the order.",
        ));
    }
    entry.hold = add(entry.hold, amount, "spot hold")?;
    Ok(())
}

/// Settle one spot **maker** fill against its own hold: the maker's side
/// decides the token flow (a buy maker spends the reserved quote and receives
/// the base net of the maker fee; a sell the reverse), and the hold releases
/// by the filled amount. The fee is charged in the token **received** — the
/// venue's spot rule — so the buy's base arrives net of `fee / px`.
#[allow(
    clippy::too_many_arguments,
    reason = "one money rule in one place: both directions, their hold release and cost basis"
)]
pub fn settle_spot_maker(
    account: &mut Account,
    side: crate::engine::order::Side,
    hold: Option<crate::engine::order::SpotHold>,
    px: Decimal,
    notional: Decimal,
    quantity: Decimal,
    fee: Decimal,
    base: crate::market::TokenRef<'_>,
    quote: crate::market::TokenRef<'_>,
) -> Result<FillEffect> {
    // The refs carry the tokens' served names: a side's credit creates the
    // entry when the account never held the token, and an empty name would
    // serve `coin: ""` on spotClearinghouseState (measured 2026-11-23). The
    // hold's token is one of the pair (a buy reserved quote, a sell base).
    let hold_ref = |hold: &crate::engine::order::SpotHold| {
        if hold.token == quote.index {
            quote
        } else {
            base
        }
    };
    match side {
        crate::engine::order::Side::Buy => {
            if let Some(h) = hold {
                let entry = spot_entry(account, hold_ref(&h));
                entry.hold = sub(entry.hold, notional.min(entry.hold), "spot hold release")?;
            }
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = sub(quote_entry.total, notional, "spot maker quote debit")?;
            let received = sub(quantity, div(fee, px, "spot maker fee in base")?, "spot maker fee")?;
            let base_entry = spot_entry(account, base);
            base_entry.total = add(base_entry.total, received, "spot maker base credit")?;
            base_entry.entry_ntl = add(base_entry.entry_ntl, notional, "spot maker cost basis")?;
        }
        crate::engine::order::Side::Sell => {
            if let Some(h) = hold {
                let entry = spot_entry(account, hold_ref(&h));
                entry.hold = sub(entry.hold, quantity.min(entry.hold), "spot hold release")?;
            }
            let base_entry = spot_entry(account, base);
            let old = base_entry.total;
            let new = sub(old, quantity, "spot maker base debit")?;
            base_entry.entry_ntl = if old > Decimal::ZERO {
                mul(base_entry.entry_ntl, ratio_or(new, old, Decimal::ZERO), "spot maker basis")?
            } else {
                Decimal::ZERO
            };
            base_entry.total = new;
            let proceeds = sub(notional, fee, "spot maker proceeds")?;
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = add(quote_entry.total, proceeds, "spot maker quote credit")?;
        }
    }
    Ok(FillEffect {
        start_position: Decimal::ZERO,
        closed_pnl: Decimal::ZERO,
        dir: match side {
            crate::engine::order::Side::Buy => "Buy",
            crate::engine::order::Side::Sell => "Sell",
        },
    })
}

/// The computed account figures, one pass over the positions.
pub struct AccountView {
    pub margin_summary: Summary,
    /// The perp wallet's own cash-and-pnl figure, **without** the unified
    /// summary's carried spot hold. The order lane and the waterfall read this
    /// (the figure they have always used); the served `margin_summary` is the
    /// real venue's shape.
    pub perp_account_value: Decimal,
    /// The cross leg's own cash-and-pnl figure, without the unified carry
    /// (the served `cross_margin_summary` adds the dex's spot-held margin).
    /// The waterfall's cross equity reads this; the spot side supplies the
    /// held collateral there ([`unified_equity`]).
    pub perp_cross_value: Decimal,
    pub cross_margin_summary: Summary,
    pub cross_maintenance_margin_used: Decimal,
    pub withdrawable: Decimal,
    pub asset_positions: Vec<PositionView>,
    /// Per-position facts for the liquidation check (not served): the same
    /// pass that builds the served rows, so the check reuses their marks and
    /// maintenance instead of recomputing them. A missing entry means exactly
    /// "flat row" — the view skips flat rows, and a missing *price* fails the
    /// view outright ([`PositionFacts::of`]). The waterfall reads one entry
    /// per isolated leg (`Sim::check_account`).
    pub facts: BTreeMap<String, PositionFacts>,
}

/// One position's derived facts: the feed's mark, the unsigned notional
/// (`position_value`), and the maintenance and close-out requirements at that
/// mark (no close-out under a schedule that defines none). Computed once,
/// consumed by both the totals and the served row.
pub struct PositionFacts {
    pub mark: Decimal,
    pub value: Decimal,
    pub maintenance: Decimal,
    pub close_out: Option<Decimal>,
}

impl PositionFacts {
    fn of(coin: &str, p: &Position, feed: &dyn Market, margining: Margining<'_>) -> Result<Self> {
        let Prices { mark, .. } =
            feed.required_prices(coin)
                .ok_or_else(|| Error::NoMarket {
                    coin: coin.to_string(),
                })?;
        let value = p.position_value(mark)?;
        let maintenance = margining.maintenance(coin, value)?;
        let close_out = margining.close_out(coin, value)?;
        Ok(Self {
            mark,
            value,
            maintenance,
            close_out,
        })
    }
}

/// The running totals over the non-flat positions — the account summary's
/// inputs, one accumulator instead of eight locals.
#[derive(Default)]
struct PositionTotals {
    notional: Decimal,
    margin: Decimal,
    signed_value: Decimal,
    cost_basis: Decimal,
    cross_notional: Decimal,
    cross_margin: Decimal,
    cross_maintenance: Decimal,
    isolated_margin: Decimal,
    /// The isolated positions' own equity, `margin + unrealized pnl`: what the
    /// venue serves as an isolated position's `marginUsed` and carves out of
    /// the cross summary (the cross figure is the free cash alone: an isolated
    /// position's pnl is its own).
    isolated_equity: Decimal,
    /// The isolated positions' signed value (`Σ sign(szi)·positionValue`):
    /// the cross summary's raw balance subtracts the margins and adds this
    /// back (measured live).
    isolated_signed: Decimal,
}

impl PositionTotals {
    fn add(&mut self, p: &Position, facts: &PositionFacts) -> Result<()> {
        let signed = match p.direction() {
            Direction::Long => facts.value,
            Direction::Short => -facts.value,
        };
        self.notional = add(self.notional, facts.value, "total notional")?;
        // The initial margin at the mark: the position's notional over its
        // leverage (Lighter's `S_i × mark_i × I_i`, HL's
        // `size × mark / leverage`). The stored `margin_used` is at the
        // entry; the view is the one margin source, so the served and
        // admission figures follow the mark.
        let initial_at_mark = div(
            facts.value,
            Decimal::from(p.leverage_value.max(1)),
            "initial margin",
        )?;
        // An isolated position's `marginUsed` is its equity (margin plus
        // unrealized pnl), measured live: `rawUsd + positionValue` of the row.
        let served_margin = match p.leverage {
            MarginMode::Cross => initial_at_mark,
            MarginMode::Isolated => add(
                p.margin_used,
                p.unrealized_pnl(facts.mark)?,
                "isolated equity",
            )?,
        };
        self.margin = add(self.margin, served_margin, "total margin")?;
        self.signed_value = add(self.signed_value, signed, "signed value")?;
        self.cost_basis = add(self.cost_basis, p.cost_basis()?, COST_BASIS)?;
        if p.leverage == MarginMode::Cross {
            self.cross_notional = add(self.cross_notional, facts.value, "cross notional")?;
            self.cross_margin = add(self.cross_margin, initial_at_mark, "cross margin")?;
            self.cross_maintenance = add(
                self.cross_maintenance,
                facts.maintenance,
                "cross maintenance",
            )?;
        } else {
            self.isolated_margin = add(self.isolated_margin, p.margin_used, ISOLATED_MARGIN)?;
            self.isolated_equity = add(self.isolated_equity, served_margin, ISOLATED_MARGIN)?;
            self.isolated_signed = add(self.isolated_signed, signed, "isolated signed value")?;
        }
        Ok(())
    }
}

/// One served row for a non-flat position.
fn position_row(
    coin: &str,
    p: &Position,
    facts: &PositionFacts,
    margining: Margining<'_>,
) -> Result<PositionView> {
    let u_pnl = p.unrealized_pnl(facts.mark)?;
    // The initial margin at the mark, the same figure the totals carry.
    let initial_at_mark = div(
        facts.value,
        Decimal::from(p.leverage_value.max(1)),
        "initial margin",
    )?;
    // A position with no margin reads ROE 0 (the ratio's absent-denominator
    // fallback; `ratio_or` is where a raw `/` is allowed).
    let roe = ratio_or(u_pnl, p.margin_used, Decimal::ZERO);
    // The cross row's price needs the leg's equity and every other cross
    // position's maintenance, which only the whole walk knows: `view` fills it
    // once the totals are in (`fill_cross_liquidation_px`).
    let liquidation_px = match p.leverage {
        MarginMode::Isolated => isolated_liquidation_px(coin, p, facts, margining)?,
        MarginMode::Cross => None,
    };
    Ok(PositionView {
        coin: coin.to_string(),
        szi: p.szi,
        entry_px: p.entry_px,
        mode: p.leverage,
        leverage: p.leverage_value,
        // The isolated carve-out only: none on a cross position. `marginUsed`
        // less the position's signed value: a short's raw balance is positive
        // (it holds the proceeds), measured live.
        raw_usd: (p.leverage == MarginMode::Isolated).then(|| {
            let signed = match p.direction() {
                Direction::Long => facts.value,
                Direction::Short => -facts.value,
            };
            p.margin_used + u_pnl - signed
        }),
        liquidation_px,
        margin_used: match p.leverage {
            MarginMode::Cross => initial_at_mark,
            MarginMode::Isolated => p.margin_used + u_pnl,
        },
        // The live bound for a tracked coin; for a coin the meta does not
        // carry (a seeded position outside the markets) the position's own
        // leverage — a value we know, never a fabricated bound.
        max_leverage: margining
            .max_leverage_at(coin, facts.value)
            .unwrap_or(p.leverage_value),
        position_value: facts.value,
        return_on_equity: roe,
        unrealized_pnl: u_pnl,
        funding: FundingTotals {
            all_time: p.funding_all_time,
            since_open: p.funding_since_open,
            since_change: p.funding_since_change,
        },
    })
}

/// Assemble the account view from the walked totals: the identity holds by
/// construction (`accountValue == totalRawUsd + Σ signed(positionValue)`), and
/// the cross view carves isolated margin out (measured exact on the live
/// sample); with no isolated positions it equals the margin summary.
#[allow(clippy::too_many_arguments)] // one explicit input per part of the view; the caller owns each
fn assemble(
    account: &Account,
    dex: &str,
    totals: &PositionTotals,
    rows: Vec<PositionView>,
    facts: BTreeMap<String, PositionFacts>,
    held_on_spot: Decimal,
    transfer: &TransferRule,
) -> Result<AccountView> {
    // The venue's `marginSummary` is the **perp sub-ledger's** summary. A
    // unified account's spot collateral is a separate ledger: the committed
    // `clearinghouseState_unified_spot_only.json` carries `accountValue = 0`
    // beside a 2995.67224054 USDC spot balance, and the unified reconciliation
    // is `availableAfterMaintenance + maintenance == the spot balance`, not a
    // term of the perp identity. Adding spot here double-counted it (and left
    // a negative perp balance when the spot was later bridged: the live `cf16`
    // recovery moved 240.510247 spot and the served perp equity went to
    // −240.510247). The perp summary is the perp wallet alone.
    //
    // The venue's totals, measured live (probe, two isolated accounts): the
    // *total* carries the isolated margins as cash — they are the trader's
    // equity, parked on their positions — so
    // `accountValue = totalRawUsd + Σ sign·positionValue` holds with them
    // included; and the cross summary is the total minus the isolated legs'
    // contribution: value minus their margins, raw minus (margin − signed
    // value).
    let cash = account.perp_balance(dex) + totals.isolated_margin;
    let perp_total_raw = cash - totals.cost_basis;
    // The perp wallet's own value: the figure every trigger reads. It keeps the
    // legacy ledger convention (an isolated open debits the ledger by its
    // margin, which `cash` adds back).
    let perp_account_value = perp_total_raw + totals.signed_value;
    // The **served** unified summary carries the spot `hold` as cash. The real
    // venue's perp `accountValue` is `hold + unrealized` for a unified account:
    // the committed capture reads spot `161.455092` with hold/perp
    // `12.955364`, and the `0x75b9` book reads hold `140.678682` with perp
    // `−108.417391`. The consumer's whole is
    // `(spot_total − spot_hold) + perp_account_value`; a summary that omits
    // the hold understates the account by the whole position margin — the live
    // `para:SMH` book measured `41.209924` where the venue equity was
    // `42.4400`, short by its `1.23126` hold.
    //
    // **The hold is every position's margin on the dex, not only the isolated
    // ones.** Measured live (2026-11-22) on a cross position after an account
    // was switched to unified: the cash folded to spot (perp ledger 0), spot
    // `294.76203024` with hold `290.99832`, and the perp summary served
    // `−9.0528` (unrealized only) — so the consumer's whole read `−5.29` for
    // an account whose equity was `285.71`, short by exactly the cross margin.
    // The isolated-only add was the `para:SMH` book's shape and missed this.
    // A cross margin and an isolated margin are both `p.margin_used`, both
    // held on the collateral token (`unified_hold` sums both), so both are
    // carried here; `cash` already re-adds the isolated margin the open
    // debited, and the served add is what the spot `hold` subtracts from the
    // spot side. The add is **served-only**: `perp_account_value` above keeps
    // the order lane and the waterfall exactly where they were.
    let carry = match account.mode {
        AccountMode::UnifiedAccount => held_on_spot,
        _ => Decimal::ZERO,
    };
    let served_cash = add(cash, carry, "served spot hold")?;
    let total_raw = served_cash - totals.cost_basis;
    let account_value = total_raw + totals.signed_value;
    let margin_summary = Summary {
        account_value,
        total_ntl_pos: totals.notional,
        total_raw_usd: total_raw,
        total_margin_used: totals.margin,
    };
    let cross_account_value = perp_account_value - totals.isolated_equity;
    let cross_raw = perp_total_raw - totals.isolated_equity + totals.isolated_signed;
    // The served cross summary carries the same hold: the venue's own split
    // is `marginSummary.accountValue == crossMarginSummary.accountValue + Σ
    // isolated marginUsed` (the committed isolated capture: 5182.630929 =
    // 506.558763 + 4676.072166, exact; the cross capture serves the two
    // summaries equal). Carrying the hold into the total alone served a
    // unified isolated book's cross leg at minus its isolated margin
    // (measured 2026-11-24: `0xc86c` cross `−3.608214152` — the open debited
    // a ledger the unified switch had emptied — where the venue keeps the
    // cross leg at its own cash). Served-only, like the total's add:
    // `perp_cross_value` keeps the waterfall and `withdrawable` on the
    // ledger's figure (the spot side already counts the held margin there).
    let cross_margin_summary = Summary {
        account_value: add(cross_account_value, carry, "served cross hold")?,
        total_ntl_pos: totals.cross_notional,
        total_raw_usd: add(cross_raw, carry, "served cross hold")?,
        total_margin_used: totals.cross_margin,
    };
    Ok(AccountView {
        margin_summary,
        perp_account_value,
        perp_cross_value: cross_account_value,
        cross_margin_summary,
        cross_maintenance_margin_used: totals.cross_maintenance,
        withdrawable: withdrawable_of(transfer, cross_account_value, totals)?,
        asset_positions: rows,
        facts,
    })
}

/// One position's transfer floor at the served mark: the venue's transfer
/// rule ([`TransferRule`]; Hyperliquid's docs, margining: "Unrealized pnl can
/// be withdrawn ... only if the remaining margin is at least 10% of the total
/// notional position value ... `transfer_margin_required =
/// max(initial_margin_required, 0.1 * total_position_value)`", and
/// "transferring" includes isolated margin transfers) at the position's
/// granularity: the isolated removal's check. The served `withdrawable` reads
/// the same rule over the cross summary ([`withdrawable_of`]).
pub fn transfer_floor(rule: &TransferRule, p: &Position, mark: Decimal) -> Result<Decimal> {
    let notional = mul(p.szi.abs(), mark, "position notional")?;
    let initial = div(
        notional,
        Decimal::from(p.leverage_value.max(1)),
        "initial margin",
    )?;
    rule.floor(notional, initial)
}

/// The account's initial margin requirement at the served mark: the view's
/// own cross figure, `Σ S_i × mark_i × I_i` (docs, Liquidations & LLP: the
/// initial fraction is the position's `1 / leverage`). The served
/// `cross_initial_margin_requirement` and the pre-liquidation entry threshold
/// both read this one number (`crate::engine::preliq`).
pub fn initial_requirement(view: &AccountView) -> Decimal {
    view.cross_margin_summary.total_margin_used
}

/// The served `withdrawable`: the cross value above the transfer rule's floor
/// over the cross summary (isolated margins are the positions' own; the info
/// endpoint's own example pins the flat case).
fn withdrawable_of(
    rule: &TransferRule,
    cross_account_value: Decimal,
    totals: &PositionTotals,
) -> Result<Decimal> {
    let floor = rule.floor(totals.cross_notional, totals.cross_margin)?;
    Ok(sub(cross_account_value, floor, "withdrawable")?.max(Decimal::ZERO))
}

/// Compute one dex's served figures at the feed's current marks: the dex's
/// own ledger, its positions only, margined against the dex's own meta. The
/// venue keeps one clearinghouse per (user, dex) and cross margin never
/// crosses dexes.
pub fn view(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
) -> Result<AccountView> {
    let mut v = view_unfilled(account, feed, rules, dex)?;
    fill_cross_liquidation_px(account, feed, rules, dex, &mut v)?;
    Ok(v)
}

/// [`view`] without the cross rows' `liquidationPx`: every figure the
/// unified pool sums over its dexes ([`unified_pool`]). The served price
/// reads the pool, so the pool cannot read the served price. Pure.
fn view_unfilled(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
) -> Result<AccountView> {
    let meta = feed.registry_of(dex);
    let margining = Margining {
        schedule: &rules.margin,
        meta: meta.as_ref(),
    };
    let mut totals = PositionTotals::default();
    let mut rows = Vec::with_capacity(account.positions.len());
    let mut by_coin = BTreeMap::new();
    for (coin, p) in &account.positions {
        // Flat rows are dropped from the served state (the consumer's gate): a
        // zero-size position is a closed one, not a row.
        if p.szi.is_zero() || scope_of(coin) != dex {
            continue;
        }
        let facts = PositionFacts::of(coin, p, feed, margining)?;
        totals.add(p, &facts)?;
        rows.push(position_row(coin, p, &facts, margining)?);
        by_coin.insert(coin.clone(), facts);
    }
    // The spot hold the perp summary must carry back: the position margin the
    // venue holds on the dex's collateral token — the part the wallet's own
    // cash does not cover, bounded by the token's balance.
    let held_on_spot = spot_funded_margin(account, feed, feed.collateral_token_of(dex), dex)?;
    assemble(
        account,
        dex,
        &totals,
        rows,
        by_coin,
        held_on_spot,
        &rules.transfer,
    )
}

/// Fill the cross rows' `liquidationPx`: the price at which the dex's cross
/// leg falls below its maintenance requirement, every *other* cross position
/// held at the current mark (the venue's own displayed estimate). The equity is
/// the one the waterfall tests ([`unified_equity`]), so the served price and
/// the liquidation trigger are the same figure by construction. Pure.
fn fill_cross_liquidation_px(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
    v: &mut AccountView,
) -> Result<()> {
    if !v
        .asset_positions
        .iter()
        .any(|row| row.mode == MarginMode::Cross)
    {
        return Ok(());
    }
    let equity = unified_equity(account, feed, rules, dex, v)?;
    let meta = feed.registry_of(dex);
    let margining = Margining {
        schedule: &rules.margin,
        meta: meta.as_ref(),
    };
    let cross_maintenance = v.cross_maintenance_margin_used;
    for row in &mut v.asset_positions {
        if row.mode != MarginMode::Cross {
            continue;
        }
        let coin = row.coin.as_str();
        let (Some(p), Some(facts)) = (account.positions.get(coin), v.facts.get(coin)) else {
            continue;
        };
        let tiers = margining.tiers(coin)?;
        let other = sub(
            cross_maintenance,
            facts.maintenance,
            "other cross maintenance",
        )?;
        row.liquidation_px = solve_liquidation_px(&LiquidationLeg {
            tiers: &tiers,
            equity,
            other_maintenance: other,
            direction: p.direction(),
            size: p.szi.abs(),
            mark: facts.mark,
        })?;
    }
    Ok(())
}



/// The spot `hold` the venue serves for `token`: what a resting spot order
/// holds, plus (unified) the margin the account's positions hold on every dex
/// margining against the token. Measured on the live venue's testnet
/// (2026-11-18): an open position's margin shows as `hold` on the spot balance,
/// so `total - hold` is the free spot figure the margin agents read. Serving
/// only: the stored `hold` stays the resting orders' (the margin is derived
/// from the positions each read, so a seed round trip never stores it).
pub fn served_hold(
    account: &Account,
    feed: &dyn Market,
    entry: &SpotEntry,
    token: u32,
) -> Result<Decimal> {
    add(
        entry.hold,
        unified_hold(account, feed, token)?,
        "served spot hold",
    )
}



/// Refuse the abstraction modes the sim cannot serve. Portfolio margin's
/// cross-asset portfolio (docs: "single portfolio unifying all eligible
/// assets, which are currently HYPE, BTC, USDC, USDT"; the portfolio-wide
/// available figure, measured live on two accounts) is the venue's own
/// accounting — the single-collateral model cannot reproduce it, and a mode
/// whose correctness would depend on the account's future spot holdings must
/// not be accepted silently. Everything else is served: `unifiedAccount` is
/// the modeled single balance (the live identity `available + maintenance ==
/// the collateral token's balance` holds to the digit), `default` is the
/// standard split, and the discontinued `dexAbstraction` is the standard
/// fold by its own definition ("USDC balances default to perps balance, all
/// other collateral defaults to spot balance").
pub fn refuse_unmodeled_mode(mode: AccountMode) -> Result<()> {
    if mode == AccountMode::PortfolioMargin {
        return Err(Error::bad_request(
            "portfolio margin is not modeled (its cross-asset portfolio is the venue's own accounting); use unifiedAccount",
        ));
    }
    Ok(())
}

/// USDC: the venue's collateral token for the default dex (the consumer
/// default, `collateral_token = 0`).
pub const COLLATERAL_TOKEN: u32 = 0;


/// The pool behind [`available_after_maintenance`], each term passed through
/// `term`: the wire's rounding for the served figure, the identity for the
/// bound the venue itself moves money against ([`spot_bridge_bound`]), which
/// must not gain what a rounding adds. It is the pool's balance
/// ([`unified_balances`]) less its requirement. Pure.
pub fn pool_after_maintenance(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    term: fn(Decimal) -> Decimal,
) -> Result<Vec<(u32, Decimal)>> {
    pool_terms(account, feed, rules, term)?
        .into_iter()
        .map(|(token, balance, requirement)| {
            Ok((
                token,
                sub(balance, requirement, "unified pool after maintenance")?,
            ))
        })
        .collect()
}

/// A unified account's **balance** of each collateral token, the spot row's
/// served `total`: the token's equity — what was deposited, less fees, plus
/// realised profit and funding, plus every position's unrealised profit at
/// the served mark on every dex margining against the token. Each term passes
/// through `term` (the wire's rounding for the served row). Empty for a
/// standard account, whose spot row is its stored balance. Pure. Read by the
/// served spot rows (`spotClearinghouseState` and its websocket push).
///
/// Decided 20 Dec 2026: under unified the spot `total` moves with unrealised
/// profit, and `tokenToAvailableAfterMaintenance` is that total less the
/// requirement (`available + crossMaintenanceMarginUsed + Σ isolated
/// marginUsed == total`, the venue's ratio `available = spotTotal −
/// isolatedMargin`). Evidence: daloc's codec, decided 18 Dec 2026 on a live
/// 27-position unified account (the total moved by −3.446 as the summed
/// unrealised profit did, the total less that sum constant); the venue's
/// identity measured 2026-11-26 on three unified accounts with open positions
/// (`total 1004.29863968`, maintenance `17.287138`, available
/// `987.01150168`); and the docs ("unified account ... show all balances and
/// holds in the spot clearinghouse state. Individual perp dex user states are
/// not meaningful"). The mirror served the stored cash as the total, so a
/// 2 ETH long on k8s33 read a constant `9998.90192785` beside `unrealizedPnl`
/// +613.64, and a consumer reading the total as equity never saw the PnL.
/// Rejected: storing the unrealised profit into the balance each tick (the
/// stored balance is the cash every transfer bound and the precompile read;
/// the profit is not cash until a close realises it). The liquidation reads
/// the same equity ([`unified_equity`]: the total less isolated margins and
/// the spot orders' reserve, on a single dex). Wrong if a recorded unified
/// account's `total` is seen not to move with its unrealised profit.
pub fn unified_balances(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    term: fn(Decimal) -> Decimal,
) -> Result<Vec<(u32, Decimal)>> {
    Ok(pool_terms(account, feed, rules, term)?
        .into_iter()
        .map(|(token, balance, _)| (token, balance))
        .collect())
}

/// The unified pool of each collateral token as `(token, balance,
/// requirement)`, each term through `term`: the one computation the served
/// total ([`unified_balances`]) and the served available
/// ([`pool_after_maintenance`]) are read from, so the venue's identity
/// `available + requirement == total` holds over the served terms. Pure.
fn pool_terms(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    term: fn(Decimal) -> Decimal,
) -> Result<Vec<(u32, Decimal, Decimal)>> {
    if account.mode != AccountMode::UnifiedAccount {
        return Ok(Vec::new());
    }
    // The unified pool is **one**: what a dex's ledger still carries — an
    // isolated leg's parked margin, or a deficit the spot balance could not
    // pay ([`Account::fold_ledgers_into_spot`]) — is the same USDC the spot
    // entry holds. The withdrawal bound is the pool, not the spot entry alone,
    // or a negative ledger leaves money the account does not have withdrawable
    // (measured 2026-11-23: a −28.41 perp class under a 35.82 spot entry let
    // the enforcement recall 35.82 and strand the loss on the venue's ledger;
    // the pool bound delivers 7.41 and the venue ends at zero). The caller's
    // own `held` term still caps the bridge at what the spot class physically
    // holds.
    //
    // **The figure is the venue's identity, built from the served terms:**
    //
    // ```text
    // available = (spot total − served hold) + spot order reserve
    //             + Σ_dex marginSummary.accountValue
    //             − Σ_dex (crossMaintenanceMarginUsed + Σ isolated marginUsed)
    // ```
    //
    // (`served hold − spot order reserve` is the perp part of the hold.)
    //
    // which the consumer gates on and the committed captures close. It is
    // `spot free + Σ ledger + cross unrealized − cross maintenance`: the
    // isolated legs' equity is excluded once (it lives on the positions). The
    // old sum `spot total + Σ ledger − (cross maintenance + Σ isolated
    // marginUsed)` excluded an isolated margin **twice** (the open had already
    // debited it from the ledger) and ignored every unrealized pnl, so the
    // identity missed by `Σ isolated marginUsed + Σ cross uPnL` (measured
    // 2026-11-24: `0xc86c`'s isolated HYPE short, residual −3.647123333).
    let mapped = feed.collateral_tokens();
    let perp_pool = perp_pool(account, feed, rules, term, &mapped)?;
    let mut collateral: Vec<u32> = mapped.into_iter().map(|(_, token)| token).collect();
    collateral.push(COLLATERAL_TOKEN);
    let mut out = Vec::new();
    for (token, entry) in &account.spot {
        if !collateral.contains(token) {
            continue;
        }
        let spot_side = spot_side(account, feed, entry, *token, term)?;
        let (value, required) = perp_pool.get(token).copied().unwrap_or_default();
        out.push((*token, add(spot_side, value, "unified pool")?, required));
    }
    Ok(out)
}

/// The spot side of a collateral token's unified pool: the stored total less
/// the perp part of the served hold, each term through `term`. Pure. Read by
/// [`pool_terms`].
///
/// Only the **perp part** of the hold is the overlap with the perp ledgers.
/// The other part — what the account's resting spot orders reserve
/// (`entry.hold`) — is in no perp `accountValue`, and the venue does not
/// deduct it from the available figure: measured on the venue 2026-11-24,
/// four unified accounts with resting spot buys served `available +
/// maintenance == (total − hold) + Σ limitPx·sz + Σ accountValue` to 0.0, i.e.
/// `available == total` on an account with only a resting bid. Subtracting the
/// served hold made the figure `venue − R`. The served row's hold is the
/// reserve and the perp part as one number, so the perp part enters as that
/// number less the reserve.
fn spot_side(
    account: &Account,
    feed: &dyn Market,
    entry: &SpotEntry,
    token: u32,
    term: fn(Decimal) -> Decimal,
) -> Result<Decimal> {
    let perp_hold = sub(
        term(served_hold(account, feed, entry, token)?),
        entry.hold,
        "the perp part of the served hold",
    )?;
    sub(term(entry.total), perp_hold, "spot after the perp hold")
}

/// The perp side of each collateral token's unified pool, `token → (Σ served
/// marginSummary.accountValue, Σ (crossMaintenanceMarginUsed + Σ isolated
/// marginUsed))` over every dex with activity margining against it, each term
/// through `term`; `mapped` is the feed's `(dex, collateral token)` list. Pure.
/// Read by [`pool_terms`].
fn perp_pool(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    term: fn(Decimal) -> Decimal,
    mapped: &[(String, u32)],
) -> Result<BTreeMap<u32, (Decimal, Decimal)>> {
    let position_dexs = account.position_dexs();
    let mut perp_pool: BTreeMap<u32, (Decimal, Decimal)> = BTreeMap::new();
    for dex in account.dexs_with_activity() {
        // A dex the feed maps margins against its token; a ledger on a dex the
        // feed does not list has no known token and is skipped (a position
        // there still counts, under the token the feed resolves for it).
        let token = match mapped.iter().find(|(d, _)| *d == dex) {
            Some((_, token)) => *token,
            None if position_dexs.contains(&dex) => feed.collateral_token_of(&dex),
            None => continue,
        };
        let v = view(account, feed, rules, &dex)?;
        let isolated = v
            .asset_positions
            .iter()
            .filter(|row| row.mode == MarginMode::Isolated)
            .try_fold(Decimal::ZERO, |acc, row| {
                add(acc, term(row.margin_used), ISOLATED_MARGIN)
            })?;
        let requirement = add(
            term(v.cross_maintenance_margin_used),
            isolated,
            "maintenance",
        )?;
        let (value, required) = perp_pool
            .entry(token)
            .or_insert((Decimal::ZERO, Decimal::ZERO));
        *value = add(
            *value,
            term(v.margin_summary.account_value),
            "unified perp pool",
        )?;
        *required = add(*required, requirement, "unified requirement")?;
    }
    Ok(perp_pool)
}

/// The spot balance of `token` free for margin: total minus hold (zero when
/// the account holds none).
fn spot_collateral(account: &Account, token: u32) -> Result<Decimal> {
    match account.spot.get(&token) {
        Some(entry) => sub(entry.total, entry.hold, "spot hold"),
        None => Ok(Decimal::ZERO),
    }
}

/// The initial margin the account's positions hold on every dex that margins
/// against `token`, except `except` (the dex under check).
fn pooled_margin(
    account: &Account,
    feed: &dyn Market,
    token: u32,
    except: Option<&str>,
) -> Result<Decimal> {
    let mut tokens: BTreeMap<String, u32> = BTreeMap::new();
    let mut total = Decimal::ZERO;
    for (coin, p) in &account.positions {
        let dex = scope_of(coin);
        if Some(dex) == except || p.szi.is_zero() {
            continue;
        }
        let of_dex = *tokens
            .entry(dex.to_string())
            .or_insert_with(|| feed.collateral_token_of(dex));
        if of_dex == token {
            total = add(total, p.margin_used, "pooled margin")?;
        }
    }
    Ok(total)
}

/// The spot collateral a unified account's dex can margin against. THE ONE
/// PLACE that encodes the non-USDC collateral rule, which is modeled, not
/// measured (no sampled account held a position on a USDH dex): a dex
/// margins against the spot balance of its own `collateralToken`, and the
/// balance is pooled across every dex sharing that token, so the margin the
/// account's other dexes hold on the same token is not available to this one.
fn unified_spot_available(account: &Account, feed: &dyn Market, dex: &str) -> Result<Decimal> {
    let token = feed.collateral_token_of(dex);
    sub(
        spot_collateral(account, token)?,
        pooled_margin(account, feed, token, Some(dex))?,
        "pooled spot collateral",
    )
}

/// The spot `hold` a unified account's collateral `token` carries: the margin
/// its positions hold on every dex margining against the token (the venue's
/// `hold` rises with margin used). The served spot rows may read it per token;
/// the order lane does not (it nets margin itself, see
/// [`available_margin`]).
pub fn unified_hold(account: &Account, feed: &dyn Market, token: u32) -> Result<Decimal> {
    if account.mode != AccountMode::UnifiedAccount {
        return Ok(Decimal::ZERO);
    }
    let mut total = Decimal::ZERO;
    for dex in spot_margined_dexs(account, feed, token) {
        total = add(
            total,
            spot_funded_margin(account, feed, token, &dex)?,
            "unified hold",
        )?;
    }
    Ok(total)
}

/// The **position margin a dex reserves from the spot token**, as opposed to
/// the margin its own perp wallet already carries. This is the figure the
/// unified perp summary must carry back as cash (the real venue's
/// `accountValue` is `hold + unrealized`) and the spot row's hold adds.
///
/// The two funding shapes are measured, not assumed: a cross open reserves
/// against the perp ledger's own cash (the committed `4a` capture: perp raw
/// `1.25`, spot `1.25`, hold `0`), while a `unifiedAccount` switch folds the
/// cash into spot and the margin then reads as spot hold (live 2026-11-22:
/// spot `294.76203024`, hold `290.99832`, perp ledger `0`). The margin a dex
/// funds from spot is therefore `margin − its positive perp cash`, and it is
/// bounded by the token's free balance (a reserve cannot exceed the holding;
/// the indexer refuses `hold > total`). The bound is allocated in dex order
/// (`""` first) so the per-dex adds sum exactly to the served hold even in
/// the undercollateralized shape, and the consumer's
/// `(spot_total − spot_hold) + Σ perp_account_value` stays `spot + cash + pnl`
/// in every shape.
pub fn spot_funded_margin(
    account: &Account,
    feed: &dyn Market,
    token: u32,
    dex: &str,
) -> Result<Decimal> {
    if account.mode != AccountMode::UnifiedAccount {
        return Ok(Decimal::ZERO);
    }
    let bounds = account.spot.get(&token);
    let total = bounds.map_or(Decimal::ZERO, |e| e.total);
    let orders = bounds.map_or(Decimal::ZERO, |e| e.hold);
    let mut remaining = sub(total, orders, "spot free for margin")?.max(Decimal::ZERO);
    for d in spot_margined_dexs(account, feed, token) {
        let share = spot_shortfall(account, feed, token, &d)?.min(remaining);
        remaining = sub(remaining, share, "spot margin allocation")?;
        if d == dex {
            return Ok(share);
        }
    }
    Ok(Decimal::ZERO)
}

/// The dexes holding a non-flat position on the token, sorted (`""` first) —
/// the allocation order that makes the spot hold exactly the sum of its
/// per-dex shares.
fn spot_margined_dexs(
    account: &Account,
    feed: &dyn Market,
    token: u32,
) -> std::collections::BTreeSet<String> {
    account
        .positions
        .iter()
        .filter(|(_, p)| !p.szi.is_zero())
        .map(|(coin, _)| scope_of(coin).to_string())
        .filter(|dex| feed.collateral_token_of(dex) == token)
        .collect()
}

/// The margin a dex's positions hold and the part of it parked on isolated
/// legs: `(Σ marginUsed, Σ isolatedMargin)` over the dex's non-flat
/// positions. The hold rule ([`spot_shortfall`]) and the unified seed's
/// inversion of it read the same pair.
pub fn dex_margin(account: &Account, dex: &str) -> Result<(Decimal, Decimal)> {
    let (mut margin, mut isolated) = (Decimal::ZERO, Decimal::ZERO);
    for (coin, p) in &account.positions {
        if p.szi.is_zero() || scope_of(coin) != dex {
            continue;
        }
        margin = add(margin, p.margin_used, "dex margin on the token")?;
        isolated = add(isolated, p.isolated_margin, "dex isolated margin")?;
    }
    Ok((margin, isolated))
}

/// The margin a dex's own perp cash does not cover: `margin − max(0, wallet)`
/// with `wallet = ledger + isolated margin` (an isolated open moves its margin
/// off the ledger onto the position; it is still the dex's cash).
///
/// **Position notional is never cash.** The rule once netted the cost basis
/// (`wallet − Σ szi·entry`, the dex's `totalRawUsd`): for a short that adds
/// the sale proceeds, which the venue books against the short's own liability,
/// so a short's proceeds "covered" its margin and the served hold collapsed to
/// 0 (measured 2026-11-24: `0xc86c`'s isolated 3x HYPE short served hold `0.0`
/// beside `marginUsed 3.647123333`); for a long it subtracted the notional and
/// over-held a margin the ledger's cash already covered.
fn spot_shortfall(account: &Account, feed: &dyn Market, token: u32, dex: &str) -> Result<Decimal> {
    if feed.collateral_token_of(dex) != token {
        return Ok(Decimal::ZERO);
    }
    let (margin, isolated) = dex_margin(account, dex)?;
    let wallet = add(account.perp_balance(dex), isolated, "dex wallet")?;
    Ok(sub(margin, wallet.max(Decimal::ZERO), "spot-funded margin")?.max(Decimal::ZERO))
}

/// The account's free margin for an order: the perp sub-ledger's value, plus a
/// **unified** account's spot collateral (the venue's single balance), less
/// the positions' initial margin. A standard account's spot holdings are not
/// margin and contribute nothing.
///
/// This is deliberately separate from [`view`]'s `marginSummary`: the venue
/// serves the perp sub-ledger's summary alone (a unified account with only
/// spot collateral serves `accountValue = 0` beside its spot balance), but the
/// same account can still trade perps against that spot collateral. The order
/// lane's placement and post-fill checks read this figure; the served summary
/// does not change.
///
/// Per dex: `dex`'s own ledger, plus (unified) the spot collateral of the
/// dex's token net of the margin the account's other dexes hold on that token.
pub fn available_margin(
    account: &Account,
    feed: &dyn Market,
    dex: &str,
    view: &AccountView,
) -> Result<Decimal> {
    let mut value = view.perp_account_value;
    if account.mode == AccountMode::UnifiedAccount {
        value = add(
            value,
            unified_spot_available(account, feed, dex)?,
            "unified spot collateral",
        )?;
    }
    sub(
        value,
        view.margin_summary.total_margin_used,
        "available margin",
    )
}

/// One dex's cross equity against its own cross maintenance: what the served
/// cross `liquidationPx` is solved on, and the liquidation record's figure. A
/// standard account's is the dex's cross value. A **unified** account's is
/// its pool's equity less the cross maintenance of the pool's other dexes
/// ([`unified_pool`]), so this dex's leg is below its own maintenance exactly
/// when the pool is below the pool's, and a price solved on it moves this
/// dex's coin alone. Pure. Read by the served view and the waterfall.
pub fn unified_equity(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
    view: &AccountView,
) -> Result<Decimal> {
    match unified_pool(account, feed, rules, dex)? {
        Some(pool) => {
            let others = sub(
                pool.maintenance,
                view.cross_maintenance_margin_used,
                "the pool's other dexes' maintenance",
            )?;
            sub(pool.equity, others, "the dex's share of the pool")
        }
        None => Ok(view.perp_cross_value),
    }
}

/// A unified account's cross pool on one collateral token: the figures the
/// venue liquidates it on. Read by [`unified_equity`] and the waterfall's
/// cross leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnifiedPool {
    /// The token's spot balance less the spot orders' reserve, plus every
    /// dex's cross value (its ledger and its cross unrealised profit) over the
    /// dexes margining against the token. Isolated margin is excluded: it is
    /// parked on its position (the ledger rests at minus it).
    pub equity: Decimal,
    /// Every such dex's `crossMaintenanceMarginUsed`, summed.
    pub maintenance: Decimal,
    /// Every such dex's cross close-out requirement, summed; `None` when the
    /// schedule defines no close-out level.
    pub close_out: Option<Decimal>,
}

/// The cross pool of `dex`'s collateral token for a unified account; `None`
/// for a standard account, whose dexes are margined each on its own. Pure.
///
/// Decided 20 Dec 2026: under unified, every cross position on every dex
/// margining against one token shares that token's balance, and the pool is
/// liquidated on the pool's equity against the pool's summed cross
/// maintenance (docs, account abstraction modes: "This balance collateralizes
/// all cross margin positions in that asset"; margining, HIP-3 margin modes:
/// "For unified account and portfolio margin, the user's cross margin
/// positions in DEXs with the same collateral all share margin"; the docs'
/// Unified Account Ratio: Σ crossMaintenanceMarginUsed over `spotTotal −
/// isolatedMargin`, per collateral token). This is daloc's reading too
/// (endpoints/hyperliquid codec, 18 Dec 2026: the total against the summed
/// maintenance). Every rung of the ladder judges a dex's cross leg on the pool's
/// pair, so the pool breaches as one, and each of its dexes' cross legs is
/// rescued in the pass that sees the breach. Rejected: each dex on its own
/// cross value plus the spot balance less the other dexes' initial margin
/// (the earlier rule). It ignored another dex's unrealised profit and loss,
/// so a winner on one dex did not keep a loser on another alive, and a loss
/// on one dex never reached the other. Wrong if the venue is seen to liquidate
/// a unified account's dex while its pool's ratio is below one, or to leave a
/// dex alone while the ratio is above it.
pub fn unified_pool(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
) -> Result<Option<UnifiedPool>> {
    if account.mode != AccountMode::UnifiedAccount {
        return Ok(None);
    }
    let token = feed.collateral_token_of(dex);
    let mut dexs: std::collections::BTreeSet<String> = account
        .dexs_with_activity()
        .into_iter()
        .filter(|d| feed.collateral_token_of(d) == token)
        .collect();
    dexs.insert(dex.to_string());
    let mut pool = UnifiedPool {
        equity: spot_collateral(account, token)?,
        maintenance: Decimal::ZERO,
        close_out: Some(Decimal::ZERO),
    };
    for d in &dexs {
        let v = view_unfilled(account, feed, rules, d)?;
        pool.equity = add(pool.equity, v.perp_cross_value, "unified pool equity")?;
        pool.maintenance = add(
            pool.maintenance,
            v.cross_maintenance_margin_used,
            "unified pool maintenance",
        )?;
        for (coin, p) in &account.positions {
            if p.leverage != MarginMode::Cross || scope_of(coin) != d.as_str() {
                continue;
            }
            let Some(facts) = v.facts.get(coin) else {
                continue;
            };
            pool.close_out = match (pool.close_out, facts.close_out) {
                (Some(sum), Some(own)) => Some(add(sum, own, "unified pool close-out")?),
                _ => None,
            };
        }
    }
    Ok(Some(pool))
}

/// The Core→EVM spot bridge bound: the collateral token's
/// `tokenToAvailableAfterMaintenance` for a unified account — the venue's own
/// figure for what spot may leave after the perp book's maintenance is kept.
/// `None` for a standard account: its spot holdings are not margin, so the
/// balance alone bounds the move.
///
/// **Not `withdrawable`.** The served `withdrawable` is the *perp class's*
/// transferable figure; a unified account can hold free spot while its perp
/// wallet is empty (the live `cf16` recovery shape: 240.510247 spot against
/// 0.000000455 perp). Gating a spot→EVM bridge on the perp figure refused the
/// whole spot balance, which is exactly the recovery leg `recallAllFromCore`
/// exists to move.
pub fn spot_bridge_bound(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    token: u32,
) -> Result<Option<Decimal>> {
    if account.mode != AccountMode::UnifiedAccount {
        return Ok(None);
    }
    // The served figure counts what resting spot orders reserve (the venue's
    // own identity); a reservation cannot leave the venue, so the bridge bound
    // takes it off again.
    let reserved = account
        .spot
        .get(&token)
        .map_or(Decimal::ZERO, |entry| entry.hold);
    pool_after_maintenance(account, feed, rules, |exact| exact)?
        .into_iter()
        .find(|(t, _)| *t == token)
        .map(|(_, available)| sub(available, reserved, "bridge bound after the order reserve"))
        .transpose()
}

/// What one dex's perp wallet may send out now: the docs' transfer rule at the
/// live marks, the served `withdrawable` (the margin floor; "transferring
/// includes ... transfer to spot wallet"), so the margin in use never leaves.
/// A unified account's perp view is one slice of a pool and may go negative,
/// so the floor alone bounds it; a standard account's wallet also never sends
/// more than its cash. `None` when a mark behind the dex's positions is not
/// served: the caller refuses rather than guesses. The sibling unified figure
/// is [`available_after_maintenance`].
pub fn perp_transfer_bound(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
) -> Option<Decimal> {
    let withdrawable = view(account, feed, rules, dex).ok()?.withdrawable;
    Some(if account.mode == AccountMode::UnifiedAccount {
        withdrawable
    } else {
        withdrawable.min(account.perp_balance(dex).max(Decimal::ZERO))
    })
}

/// An instrument registry read through the venue's margin schedule: how the
/// account math asks for a coin's requirement. The registry is the live meta
/// (the coin's leverage table and max leverage); the schedule turns the table
/// into tiers ([`MarginSchedule::tiers`]).
#[derive(Clone, Copy)]
pub struct Margining<'a> {
    pub schedule: &'a MarginSchedule,
    pub meta: Option<&'a Registry>,
}

impl Margining<'_> {
    /// The asset's maintenance tiers, ascending by lower bound. There is no
    /// honest requirement without the live meta: a missing meta is warming, a
    /// missing asset (or a zero max leverage) is a named refusal. Returning
    /// zero would understate maintenance and let the liquidation check skip a
    /// real shortfall.
    pub fn tiers(self, coin: &str) -> Result<Vec<MaintenanceTier>> {
        let meta = self.meta.ok_or(Error::Warming)?;
        let asset = meta
            .instrument(coin)
            .ok_or_else(|| Error::NotFound {
                what: format!("asset `{coin}` in the live meta (maintenance rate)"),
            })?;
        let mut leverages: Vec<(Decimal, u32)> =
            meta.margin_table(coin).map(<[_]>::to_vec).unwrap_or_default();
        leverages.sort_by_key(|(lower_bound, _)| *lower_bound);
        // A table that does not start at zero (or no table) leaves the bottom
        // of the range to the asset's own max leverage.
        if leverages
            .first()
            .is_none_or(|(lower_bound, _)| *lower_bound > Decimal::ZERO)
        {
            leverages.insert(0, (Decimal::ZERO, asset.max_leverage));
        }
        self.schedule.tiers(asset, &leverages)
    }

    /// The close-out requirement of a notional of `coin` (`None` under a
    /// schedule that defines no close-out level).
    pub fn close_out(self, coin: &str, notional: Decimal) -> Result<Option<Decimal>> {
        let meta = self.meta.ok_or(Error::Warming)?;
        let asset = meta.instrument(coin).ok_or_else(|| Error::NotFound {
            what: format!("asset `{coin}` in the live meta (close-out requirement)"),
        })?;
        self.schedule.close_out(asset, notional)
    }

    /// The maintenance margin of a notional: `notional·rate − deduction` of
    /// its tier (continuous across tiers).
    pub fn maintenance(self, coin: &str, notional: Decimal) -> Result<Decimal> {
        maintenance_of(&self.tiers(coin)?, notional)
    }

    /// The max leverage of the tier a notional sits in (`None` when the
    /// registry does not carry the coin).
    pub fn max_leverage_at(self, coin: &str, notional: Decimal) -> Option<u32> {
        let tiers = self.tiers(coin).ok()?;
        Some(tier_at(&tiers, notional).max_leverage)
    }
}

/// Whether the asset is *strict isolated* (docs): its margin cannot be
/// removed by hand, and it is released proportionally as the position is
/// closed. The flag is the live meta's (`onlyIsolated`); a warming meta or an
/// unknown coin reads false.
pub fn strict_isolated(coin: &str, meta: Option<&Registry>) -> bool {
    meta.and_then(|m| m.instrument(coin))
        .is_some_and(|a| a.isolation.strict())
}

/// Only isolated margin is allowed for the asset: the deprecated
/// `onlyIsolated` flag or a live `strictIsolated`/`noCross` mode (docs:
/// "noCross" "does not allow cross margin").
pub fn isolated_only(coin: &str, meta: Option<&Registry>) -> bool {
    meta.and_then(|m| m.instrument(coin))
        .is_some_and(|a| a.isolation.isolated_only())
}

/// The coin's live max leverage — `None` when the live meta does not carry
/// the coin (a seeded position in a coin no dex lists: the feed is
/// warming). Callers pick their own bounded fallback; a fabricated default
/// here would be a silent lie about a margin bound.
pub fn max_leverage(coin: &str, meta: Option<&Registry>) -> Option<u32> {
    meta.and_then(|m| m.instrument(coin)).map(|a| a.max_leverage)
}

/// An isolated position's liquidation price: its own margin plus its own pnl
/// against its own maintenance (docs: "the only inputs ... are the isolated
/// margin and the notional value of the isolated position").
fn isolated_liquidation_px(
    coin: &str,
    p: &Position,
    facts: &PositionFacts,
    margining: Margining<'_>,
) -> Result<Option<Decimal>> {
    // The leg's equity is the waterfall's (`Sim::check_isolated_legs`): the
    // position's own margin plus its unrealized pnl at the mark.
    let equity = add(
        p.isolated_margin,
        p.unrealized_pnl(facts.mark)?,
        "isolated equity",
    )?;
    solve_liquidation_px(&LiquidationLeg {
        tiers: &margining.tiers(coin)?,
        equity,
        other_maintenance: Decimal::ZERO,
        direction: p.direction(),
        size: p.szi.abs(),
        mark: facts.mark,
    })
}

/// Apply one fill to the account (the matching lane's single mutation): the
/// position's size and size-weighted entry update; a reducing fill realizes
/// its closed part's PnL into the perp balance, so the measured identity
/// (`accountValue == totalRawUsd + Σ signed positionValue`) stays exact; the
/// initial margin follows `|szi|·entry/leverage`. A flip (through zero) opens
/// the remainder at the fill price.
/// Whether the new signed size keeps the position's direction (a flat
/// position has none): the reduce-only, fill and cap checks' shared
/// predicate.
pub fn same_direction(old: Decimal, new: Decimal) -> bool {
    old.is_zero() || sign(old) == sign(new)
}

/// The sign of a decimal (−1/0/1); `rust_decimal` has no `signum`.
pub fn sign(d: Decimal) -> i8 {
    if d > Decimal::ZERO {
        1
    } else if d < Decimal::ZERO {
        -1
    } else {
        0
    }
}

/// One fill's facts (what the matching lane hands the account math): the
/// market, the direction, the filled size, the size-weighted price, the
/// leverage a new position takes, and the reduce-only flag.
#[derive(Debug, Clone)]
pub struct FillFacts {
    pub coin: String,
    pub side: crate::engine::order::Side,
    pub size: Decimal,
    pub px: Decimal,
    pub leverage: u32,
    /// The margin mode a new position opens in (the account's setting for the
    /// coin, else the market's default); an existing position keeps its own.
    pub mode: MarginMode,
    pub reduce: crate::engine::order::Reduce,
    /// The trading fee (venue base tier; charged on top of the fill — the
    /// plan's `closedPnl = fee + side·(mark−entry)·size`).
    pub fee: Decimal,
    /// The builder fee the fill's order carries, computed (`None` for an
    /// order without a builder, and for every liquidation, ADL and
    /// settlement fill). Debited with the trading fee, on top of it.
    pub builder: Option<crate::engine::order::BuilderCharge>,
}

impl FillFacts {
    /// A reduce-only close at `px` with no fee: the waterfall's shape (the ADL
    /// pairs and the book's reduce closes).
    pub fn close(
        coin: &str,
        side: crate::engine::order::Side,
        sz: Decimal,
        px: Decimal,
        leverage: u32,
    ) -> Self {
        Self {
            coin: coin.to_string(),
            side,
            size: sz,
            px,
            leverage,
            mode: MarginMode::Cross,
            reduce: crate::engine::order::Reduce::Only,
            fee: Decimal::ZERO,
            builder: None,
        }
    }
}

/// Apply one fill to the account; the effect (the size before, the realized
/// PnL of the closed part, the direction) is what the ledger records.
#[allow(clippy::too_many_lines)] // one ledger update: position, margin and realized pnl
pub fn apply_fill(
    account: &mut Account,
    fill: &FillFacts,
    meta: Option<&Registry>,
) -> Result<FillEffect> {
    let signed = fill.size * fill.side.sign();
    let old = account
        .positions
        .get(&fill.coin)
        .map(|p| p.szi)
        .unwrap_or(Decimal::ZERO);
    refuse_non_reducing(old, signed, fill)?;
    // The fill settles in its own dex's clearinghouse.
    let dex = scope_of(&fill.coin).to_string();
    let position = account
        .positions
        .entry(fill.coin.clone())
        .or_insert_with(|| fresh_position(fill));
    let mut allocated = Decimal::ZERO;
    let (closed, realized) = if same_direction(old, signed) {
        allocated = apply_increase(position, old, fill)?;
        position.isolated_margin = add(
            position.isolated_margin,
            allocated,
            "isolated margin allocation",
        )?;
        (Decimal::ZERO, Decimal::ZERO)
    } else {
        let closed = old.abs().min(fill.size);
        let realized = apply_reduction(position, old, fill)?;
        credit_ledger(&mut account.perps, &dex, (realized, account.cash), "realized PnL")?;
        (closed, realized)
    };
    // An isolated position funds its own margin: the increase's initial margin
    // leaves the cross balance for the position (the venue's isolated open).
    if !allocated.is_zero() {
        credit_ledger(
            &mut account.perps,
            &dex,
            (-allocated, account.cash),
            "isolated margin allocation",
        )?;
    }
    // The trading fee (the venue's base tier): charged on the fill's notional,
    // on both sides of a trade, in the dex's collateral token — so a closing
    // fill pays it too.
    if !fill.fee.is_zero() {
        credit_ledger(&mut account.perps, &dex, (-fill.fee, account.cash), "trading fee")?;
    }
    // The builder fee rides on top of the trading fee (the order's `builder`),
    // debited from the same balance; the builder's credit is the caller's.
    if let Some(charge) = &fill.builder {
        credit_ledger(&mut account.perps, &dex, (-charge.amount, account.cash), "builder fee")?;
    }
    // The position's last use: the borrow ends here, so the release (which
    // re-looks the position up) can borrow the account whole.
    let flat = position.szi.is_zero();
    release_isolated_margin(account, &fill.coin, old, closed, meta)?;
    let effect = FillEffect::of(old, signed, realized);
    if flat {
        account.positions.remove(&fill.coin);
        return Ok(effect);
    }
    if let Some(position) = account.positions.get_mut(&fill.coin) {
        settle_margin(position)?;
    }
    Ok(effect)
}

/// The margin a close releases (docs): a fully closed isolated position
/// returns its whole isolated margin to the cross balance — the margin is the
/// trader's collateral, only the position is gone. A *strict isolated* asset
/// releases it proportionally as the position closes (there the margin cannot
/// be moved out by hand); a normal isolated position's margin is the trader's
/// to move (`updateIsolatedMargin`), so a partial close keeps it. A fill that
/// closes nothing (an increase) releases nothing.
fn release_isolated_margin(
    account: &mut Account,
    coin: &str,
    old: Decimal,
    closed: Decimal,
    meta: Option<&Registry>,
) -> Result<()> {
    let Some(position) = account.positions.get_mut(coin) else {
        return Ok(());
    };
    if position.leverage != MarginMode::Isolated || position.isolated_margin.is_zero() {
        return Ok(());
    }
    let released = if position.szi.is_zero() {
        position.isolated_margin
    } else if !closed.is_zero() && strict_isolated(coin, meta) {
        mul(
            position.isolated_margin,
            div(closed, old.abs(), "isolated release fraction")?,
            "isolated margin release",
        )?
    } else {
        Decimal::ZERO
    };
    if released.is_zero() {
        return Ok(());
    }
    position.isolated_margin = sub(
        position.isolated_margin,
        released,
        "isolated margin release",
    )?;
    account.credit_perp(scope_of(coin), released, "isolated margin release")?;
    Ok(())
}

/// The reduce-only guard: the venue's own string when the fill
/// would not reduce the position it names.
fn refuse_non_reducing(old: Decimal, signed: Decimal, fill: &FillFacts) -> Result<()> {
    if fill.reduce == crate::engine::order::Reduce::Only
        && (same_direction(old, signed) || fill.size > old.abs())
    {
        return Err(Error::refused(
            crate::Refusal::ReduceOnly,
            "Reduce only order would increase position.",
        ));
    }
    Ok(())
}

/// A position's first appearance: the fill's margin mode, at the fill's price
/// and the fill's leverage (the account's setting decides later fills'
/// leverage, not this).
fn fresh_position(fill: &FillFacts) -> Position {
    Position {
        szi: Decimal::ZERO,
        entry_px: fill.px,
        leverage: fill.mode,
        leverage_value: fill.leverage.max(1),
        margin_used: Decimal::ZERO,
        isolated_margin: Decimal::ZERO,
        funding_all_time: Decimal::ZERO,
        funding_since_open: Decimal::ZERO,
        funding_since_change: Decimal::ZERO,
    }
}

/// The post-fill margin settlement: `cumFunding.sinceChange` restarts at every
/// size change (the fill *is* the change; the funding up to it is settled
/// first — the lane accrues before applying, see `land_fill`), and the margin
/// follows — the isolated margin when the account moved one on
/// (`updateIsolatedMargin`, the docs' `leverage.rawUsd`), else notional over
/// leverage (checked: a zero leverage is a named fault, never a panic).
fn settle_margin(position: &mut Position) -> Result<()> {
    position.funding_since_change = Decimal::ZERO;
    position.margin_used =
        if position.leverage == MarginMode::Isolated && !position.isolated_margin.is_zero() {
            position.isolated_margin
        } else {
            div(
                mul(position.szi.abs(), position.entry_px, "margin notional")?,
                Decimal::from(position.leverage_value),
                "margin notional",
            )?
        };
    Ok(())
}

/// An increase (or a fresh position): the entry becomes the size-weighted
/// average of the old notional and the fill; an isolated position returns the
/// fill's own initial margin (moved out of the cross balance by the caller).
fn apply_increase(position: &mut Position, old: Decimal, fill: &FillFacts) -> Result<Decimal> {
    let signed = fill.size * fill.side.sign();
    let old_notional = mul(old.abs(), position.entry_px, "entry notional")?;
    let fill_notional = mul(fill.size, fill.px, FILL_NOTIONAL)?;
    let new_szi = add(old, signed, "position size")?;
    position.entry_px = div(
        add(old_notional, fill_notional, "entry notional total")?,
        new_szi.abs(),
        "entry price",
    )?;
    position.szi = new_szi;
    // An isolated position funds its own margin: the increase's initial margin
    // leaves the cross balance for the position (the venue's isolated open).
    if position.leverage == MarginMode::Isolated {
        return div(
            fill_notional,
            Decimal::from(position.leverage_value),
            "isolated margin allocation",
        );
    }
    Ok(Decimal::ZERO)
}

/// A reduction (or a flip): the closed part's realized PnL (returned for the
/// caller to credit — the measured identity stays exact); a flip opens the
/// remainder at the fill price.
fn apply_reduction(position: &mut Position, old: Decimal, fill: &FillFacts) -> Result<Decimal> {
    let signed = fill.size * fill.side.sign();
    let closed = old.abs().min(fill.size);
    let realized = mul(
        mul(
            closed,
            sub(fill.px, position.entry_px, "px − entry")?,
            "closed PnL",
        )?,
        Decimal::from(sign(old)),
        "signed PnL",
    )?;
    let new_szi = add(old, signed, "position size")?;
    if sign(new_szi) != sign(old) && !new_szi.is_zero() {
        position.entry_px = fill.px;
    }
    position.szi = new_szi;
    Ok(realized)
}

/// The maintenance check + the test-only full-close: when the account value
/// falls below its maintenance requirement, every position closes at the
/// mark. An account with no positions is never "below maintenance": negative
/// equity alone is a state the venue reports, not a liquidation to re-run
/// every tick. The full-close is the account-plane tests' path — the sim's
/// tick runs the venue's waterfall instead (`Sim::check_all`: partial closes,
/// the backstop, ADL).
pub fn liquidate_if_needed(
    account: &mut Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
) -> Result<Option<Liquidation>> {
    if account.positions.is_empty() {
        return Ok(None);
    }
    let v = view(account, feed, rules, dex)?;
    let maintenance = add(
        v.cross_maintenance_margin_used,
        isolated_maintenance(account, &v)?,
        "maintenance total",
    )?;
    if v.margin_summary.account_value >= maintenance {
        return Ok(None);
    }
    let closed: Vec<String> = account
        .positions
        .keys()
        .filter(|coin| scope_of(coin) == dex)
        .cloned()
        .collect();
    let mut realized = Decimal::ZERO;
    for (coin, p) in &account.positions {
        // The facts cover every non-flat position; a flat row contributes no
        // PnL (and has no facts — the view skips flat rows).
        if let Some(facts) = v.facts.get(coin) {
            realized = add(realized, p.unrealized_pnl(facts.mark)?, "realized PnL")?;
        }
    }
    account.positions.retain(|coin, _| scope_of(coin) != dex);
    account.credit_perp(dex, realized, "liquidated balance")?;
    account.settle(feed)?;
    Ok(Some(Liquidation {
        positions_closed: closed,
        account_value: v.margin_summary.account_value,
        maintenance,
    }))
}

/// The isolated positions' maintenance total, from the view's own facts (the
/// cross side is already in `cross_maintenance_margin_used`). A flat isolated
/// row has no facts and contributes zero. Production's waterfall reads the
/// per-leg `facts.maintenance` directly; the account-plane test helper
/// (`liquidate_if_needed`) sums here.
pub fn isolated_maintenance(account: &Account, v: &AccountView) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for (coin, p) in &account.positions {
        if p.leverage != MarginMode::Isolated {
            continue;
        }
        if let Some(facts) = v.facts.get(coin) {
            total = add(total, facts.maintenance, "isolated maintenance")?;
        }
    }
    Ok(total)
}

/// What a liquidation moved (for the control response and the metrics).
#[derive(Debug, Clone, Serialize)]
pub struct Liquidation {
    pub positions_closed: Vec<String>,
    pub account_value: Decimal,
    pub maintenance: Decimal,
}

/// The account's mode for `userAbstraction` (unknown users are the caller's
/// business — the sim only answers for accounts it owns).
pub fn mode_of(account: &Account) -> AccountMode {
    account.mode
}


/// The address-keyed registry type (shared by the sim state and the API).
pub type Accounts = BTreeMap<AccountId, Account>;
