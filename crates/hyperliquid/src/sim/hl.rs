//! Hyperliquid's verbs on the engine and the types they take: the control
//! door's `deal` and account patch, CoreWriter's USD-class transfer (action
//! 7), API wallets (action 9), builder-fee approvals (action 12), and the
//! venue's nonce rule. The engine (`super::Sim`) knows none of these; this
//! module implements them over its primitives.
use crate::sim::TransferBook as _;
use super::account;
use super::fees;
use super::seed::{self, AccountSeed};
use super::{order, stamp_funding_baseline, Sim, TokenRef};
use alloy_primitives::Address;
use diorama_market::id::AccountId;
use diorama_market::signer::{Delegate, NonceRefusal, SignerKey, Slot};
use diorama_market::market::Market;
use diorama_market::{Error, Result};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Which wallet a USD-class transfer moves funds to (CoreWriter action 7's
/// `toPerp` flag, named).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Direction {
    ToPerp,
    ToSpot,
}

/// Whether an action applied: a transfer's source side must hold the funds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Applied {
    Applied,
    Refused,
}

/// The venue's refusal of an action a unified account cannot take (measured on
/// testnet, 2026-11-18): `usdClassTransfer` (perp→spot; the action is one for
/// both directions) and the API-signed `spotSend`, whatever the token and the
/// destination, a token's system address included. `sendAsset` is accepted, and
/// so are a contract's CoreWriter `spotSend` (action 6) and `sendAsset`
/// (action 13), which is how the margin agents recall.
pub(crate) const UNIFIED_ACTION_REFUSAL: &str = "Action disabled when unified account is active";

/// The venue's answer to a refused nonce. "Nonce already used." is the
/// venue's; the window's other refusals are not published and are named
/// here (a nonce at or below the smallest of the 100 kept could replay an
/// action pushed out of the set).
fn nonce_refusal(refusal: NonceRefusal) -> Error {
    Error::bad_request(match refusal {
        NonceRefusal::Used => "Nonce already used.".to_string(),
        NonceRefusal::TooLow => "Nonce is too low (the venue keeps the 100 highest per signer).".to_string(),
        NonceRefusal::OutsideWindow => "Nonce is outside the accepted window.".to_string(),
        NonceRefusal::NotNext { expected } => format!("Nonce is not the next ({expected})."),
    })
}

/// A delegate as Hyperliquid's API wallet: its address and its name.
fn api_wallet(delegate: &Delegate) -> Option<(Address, String)> {
    match (&delegate.key, &delegate.slot) {
        (SignerKey::Address(wallet), Slot::Named(name)) => Some((*wallet, name.clone())),
        _ => None,
    }
}

/// The default perp dex's name (the venue's `""`).
pub(crate) const DEFAULT_DEX: &str = "";

/// One USD-class transfer's inputs (CoreWriter action 7 applied): the token
/// moved, the amount, and the direction. One struct keeps the applied
/// signature inside the repo's five-argument scope.
pub(crate) struct ClassTransfer<'a> {
    pub token: TokenRef<'a>,
    pub amount: Decimal,
    pub direction: Direction,
}

/// One `deal`: mint funds into the account (perp wallet or spot token).
/// Absolute-additive: it raises the balance by `amount` (the harness's
/// `add_erc20` semantics; draining is `amount` negative or a `set_account`
/// seed). A **spot** drain may not take the balance below zero: a spot balance
/// is a holding, not a signed equity, and the venue cannot owe the trader a
/// negative token balance. The control route's request body is this type — one
/// shape for the wire and the call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Deal {
    pub address: Address,
    pub class: DealClass,
    /// The spot coin (`None` = USDC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coin: Option<String>,
    /// The perp dex a `perp` deal funds (`None` = the default dex). The dex's
    /// ledger is denominated in its own collateral token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dex: Option<String>,
    pub amount: Decimal,
}

/// Which side of the venue `deal` mints into.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DealClass {
    /// The perp wallet (`totalRawUsd`; the enforcement's recall source).
    Perp,
    /// The spot wallet (by token; USDC is token 0).
    Spot,
}

/// Hyperliquid's own verbs on the engine: the control door's deal and
/// patch, CoreWriter's class transfer, API wallets, builder fees and the
/// nonce rule. The engine knows none of them; this adapter implements them
/// over its primitives.
pub(crate) trait HyperliquidSim {
    /// The account a recovered `/exchange` signer acts for (the venue's
    /// rule): the account that registered it as an API wallet (CoreWriter
    /// action 9), else its own account. `None` when it is neither — the
    /// venue's "User or API Wallet … does not exist". An API wallet two
    /// accounts registered is refused by name rather than guessed.
    fn signer_account(&self, signer: Address) -> Result<Option<AccountId>>;

    fn deal(&self, feed: &dyn Market, deal: &Deal) -> Result<Decimal>;

    /// `set_account`: seed an account from the hl_mock-compatible shape. The
    /// seed is a **patch** (their `venue_mock::set_venue_account` contract and
    /// their mock's own apply): a field the caller does not name keeps its
    /// previous value — a perp-only seed must not wipe the account's spot
    /// balances. The field names are the patch shape's (`userAbstraction`,
    /// `spotBalances`). An all-empty seed is refused: it would silently
    /// register a zero account.
    fn set_account(&self, address: impl Into<AccountId>, seed: AccountSeed) -> Result<()>;

    /// Clear only the control-fixture provenance, keeping the account's
    /// balances and positions. This is the acknowledgement for a **setup**
    /// patch (a mode or a deliberate fixture) whose state is the intended live
    /// state; it must never be used to launder a balance mutation. A destructive
    /// balance patch is cleared with [`Self::clear_account`] and re-funded.
    fn clear_control_fixture(&self, address: impl Into<AccountId>) -> Result<bool>;

    /// The account's control fixture (the merged patch), when set.
    fn control_fixture(&self, address: impl Into<AccountId>) -> Result<Option<AccountSeed>>;

    /// Credit a spot token (creates the account on first touch): the tests'
    /// funding helper. The bridge's EVM→Core credit is
    /// [`Sim::credit_evm_deposit`] (it owes the activation and writes the
    /// ledger row).
    #[cfg(test)]
    fn credit_spot(
        &self,
        address: impl Into<AccountId>,
        token: TokenRef<'_>,
        amount: Decimal,
    ) -> Result<()>;

    /// USD class transfer (CoreWriter action 7): spot USDC ↔ perp wallet.
    /// `Refused` when the move exceeds the mode's bound.
    ///
    /// The bound depends on the mode. A **standard** account has two ledgers:
    /// the perp view's cash bounds the draw. A **unified** account's USDC is
    /// ONE pool (the docs: "USDC unifies perps + spot"; the fold treats the
    /// collateral spot side as part of the raw balance), so a perp→spot class
    /// transfer re-splits the pool's views — the pool's cash and every served
    /// figure (`accountValue`, `withdrawable`, the identity) are
    /// view-invariant by construction — and the docs' transfer rule (the
    /// margin floor: "transferring includes ... transfer to spot wallet")
    /// bounds it. The perp view may go negative: the pool still holds the
    /// value, exactly as the venue's cross ledger runs a negative balance
    /// under water. The perp view's cash alone is not the unified bound — the
    /// product's recall lands its note on the spot side, so the perp view
    /// routinely holds a fraction of the pool, and a perp-cash bound would
    /// refuse a withdrawal the venue's own rule allows.
    fn usd_class_transfer(
        &self,
        address: impl Into<AccountId>,
        transfer: &ClassTransfer<'_>,
        feed: &dyn Market,
    ) -> Result<Applied>;

    /// The `accountClassTransfer` row a class transfer writes (the venue's
    /// `userNonFundingLedgerUpdates` row) and the sender's existence.
    fn record_class_transfer(
        &self,
        address: AccountId,
        transfer: &ClassTransfer<'_>,
        clock: u64,
    ) -> Result<()>;

    /// Record an API wallet (CoreWriter action 9). The **name is the
    /// binding**: re-approving a name rotates that name's agent, and the
    /// superseded wallet's authority dies with the row it replaced — the
    /// venue's own rotation semantics, and the premise of the enforcement's
    /// revocation (`revokeAgentWallets` re-points each tracked name at
    /// `DEAD_ADDRESS`). Deduplicating by wallet instead kept both rows, and
    /// the revoked key kept authenticating (measured 2026-11-23: after the
    /// full liquidation waterfall, the old agent's signed order still resolved
    /// to the account).
    fn note_agent(&self, address: impl Into<AccountId>, wallet: Address, name: &str) -> Result<()>;

    /// The account's registered API wallets, in registration order — the
    /// `extraAgents` read's own source. Empty for an account that never
    /// registered one, which is the account's state, not a read failure.
    fn agents_of(&self, address: impl Into<AccountId>) -> Vec<(Address, String)>;

    /// Record a builder-fee approval (CoreWriter action 12, the margin
    /// agent's `approveBuilderFee`): the account's approved maximum for
    /// `builder`, in tenths of a basis point. The venue *sets* the maximum, so
    /// a later approval for the same builder overwrites the earlier one; an
    /// approval of 0 revokes it.
    fn approve_builder_fee(
        &self,
        address: impl Into<AccountId>,
        builder: Address,
        max_fee_rate: u64,
    ) -> Result<()>;

    /// The account's approved maximum builder fee for `builder` (the info
    /// `maxBuilderFee` answer: 0 when never approved); `None` when the sim
    /// never touched the account.
    fn max_builder_fee(
        &self,
        address: impl Into<AccountId>,
        builder: Address,
    ) -> Result<Option<u64>>;

    /// The builder-fee gate of an order action: the fee must be within the
    /// venue's perp cap and within what the account approved for the builder.
    /// The refusals are the venue's envelope text (`err` response).
    fn authorize_builder(
        &self,
        address: impl Into<AccountId>,
        builder: Address,
        f: u64,
    ) -> Result<order::BuilderFee>;

    /// The venue's nonce rule: the 100 highest nonces per signer,
    /// accepted in the window (T − 2 d, T + 1 d); a duplicate is refused by
    /// name. Called only when the body carries a nonce (their harness's
    /// nonce-less shape stays accepted — the devnet's impersonation analogue).
    fn use_nonce(&self, signer: impl Into<AccountId>, nonce: u64, now_ms: u64) -> Result<()>;

    /// The venue's order entry for a client's order (`/exchange` and
    /// CoreWriter): the engine's placement, and an order it refuses recorded
    /// as Hyperliquid records it (`orderStatus` by oid and by cloid,
    /// `historicalOrders`: `iocCancelRejected`, `tickRejected`, …,
    /// `crate::api::info::rejected_label`), the refusal returned unchanged.
    /// Before 2026-12-10 a refused order was recorded nowhere: on k8s-8 a
    /// CoreWriter IOC that did not cross answered `unknownOid` by its cloid.
    /// A record that fails to write is a WARN; the refusal stands.
    fn place_recorded(
        &self,
        feed: &dyn Market,
        address: AccountId,
        order: &order::Order,
        builder: Option<order::BuilderFee>,
    ) -> Result<order::Placed>;
}

impl HyperliquidSim for Sim {
    fn place_recorded(
        &self,
        feed: &dyn Market,
        address: AccountId,
        order: &order::Order,
        builder: Option<order::BuilderFee>,
    ) -> Result<order::Placed> {
        let placed = self.place_with_builder(feed, address, order, builder);
        if let Some(refusal) = placed.as_ref().err().and_then(Error::refusal) {
            match self.record_rejected(address, order, refusal) {
                Ok(oid) => tracing::info!(account = %address, coin = %order.coin, oid, cloid = ?order.cloid, status = crate::api::info::rejected_label(refusal), "order refused at placement, recorded"),
                Err(fault) => tracing::warn!(account = %address, coin = %order.coin, error = %fault, "a refused order could not be recorded"),
            }
        }
        placed
    }

    fn signer_account(&self, signer: Address) -> Result<Option<AccountId>> {
        self.with_state(|state| {
            let mut owners = state
                .accounts
                .iter()
                .filter(|(_, account)| account.delegates.signs_as(signer))
                .map(|(owner, _)| *owner);
            match (owners.next(), owners.next()) {
                (Some(owner), None) => Ok(Some(owner)),
                (Some(_), Some(_)) => Err(Error::bad_request(format!(
                    "venue-sim: API wallet {signer} is registered by more than one account"
                ))),
                (None, _) => {
                    let own = AccountId::from(signer);
                    Ok(state.accounts.contains_key(&own).then_some(own))
                }
            }
        })
    }

    fn deal(&self, feed: &dyn Market, deal: &Deal) -> Result<Decimal> {
        let now = self.now();
        let clock = self.clock(now)?;
        let dex = deal.dex.as_deref().unwrap_or("");
        if !dex.is_empty() && feed.registry_of(dex).is_none() {
            return Err(Error::bad_request(format!(
                "perp dex `{dex}` is not in the venue's dex registry"
            )));
        }
        let after = self.with_account(deal.address, |account| {
            stamp_funding_baseline(account, clock);
            match deal.class {
                DealClass::Perp => {
                    let after = account.credit_perp(dex, deal.amount, "perp deal")?;
                    // The first funding of a dex starts its funding clock.
                    stamp_funding_baseline(account, clock);
                    Ok(after)
                }
                DealClass::Spot => {
                    let coin = deal.coin.as_deref().unwrap_or("USDC");
                    let index = feed.token_of(coin).ok_or_else(|| Error::bad_request(format!(
                            "spot coin `{coin}` is not in the venue's token registry yet"
                        ),))?;
                    let entry = account::spot_entry(account, TokenRef { index, coin });
                    let after = account::add(entry.total, deal.amount, "spot deal")?;
                    // A spot balance is a **holding**: the venue's own spot state cannot carry a
                    // negative token balance, and a negative row makes the indexer's series reject
                    // the tick (`hold <= total`) — the measured 2026-10-27 `2dbf72` hole. The
                    // primitive is the one place every caller reaches, so the refusal lives here
                    // rather than only on the control route.
                    if after < Decimal::ZERO {
                        return Err(Error::bad_request(format!(
                            "spot deal would overdraw {coin}: balance {}, amount {}, after {after}; a spot balance is a holding and cannot go negative",
                            entry.total, deal.amount
                        )));
                    }
                    entry.total = after;
                    Ok(after)
                }
            }
        })?;
        self.mark_dirty()?;
        Ok(after)
    }

    fn set_account(&self, address: impl Into<AccountId>, seed: AccountSeed) -> Result<()> {
        let address: AccountId = address.into();
        if seed.is_empty() {
            return Err(Error::bad_request("the patch is empty (no field named)"));
        }
        let now = self.now();
        let clock = self.clock(now)?;
        self.with_account(address, |account| {
            let before_perp = account.perps.clone();
            let before_spot = account.spot.clone();
            let before_positions = account.positions.len();
            let patch = seed.clone();
            seed.apply_to(account, clock)?;
            // Remember the patch as the control fixture, merged over the
            // previous one (hl_mock's rule: a named field replaces, an
            // unnamed one keeps).
            let merged = seed.merged_with(seed::fixture_of(account.control.take()));
            account.scripted = merged.changes_account_state();
            account.control = Some(seed::fixture_value(&merged)?);
            // The control plane is a test surface, and a balance patch is a
            // scenario input, not a market observation. Log it with the exact
            // before/after figures and the patch id so an operator can
            // attribute the state change even when the caller's identity is
            // not authenticated.
            tracing::warn!(
                account = %address,
                patch_id = now,
                before_perp = ?before_perp,
                after_perp = ?account.perps,
                before_spot = ?before_spot,
                after_spot = ?account.spot,
                before_positions,
                after_positions = account.positions.len(),
                patch = ?patch,
                "control: set_account patch applied"
            );
            Ok(())
        })?;
        self.mark_dirty()
    }

    fn clear_control_fixture(&self, address: impl Into<AccountId>) -> Result<bool> {
        let address: AccountId = address.into();
        let cleared = self.with_account(address, |account| {
            account.scripted = false;
            Ok(account.control.take().is_some())
        })?;
        if cleared {
            tracing::warn!(
                account = %address,
                "control: fixture provenance cleared (balances and positions kept)"
            );
            self.mark_dirty()?;
        }
        Ok(cleared)
    }

    fn control_fixture(&self, address: impl Into<AccountId>) -> Result<Option<AccountSeed>> {
        let address: AccountId = address.into();
        Ok(self
            .lock_state()?
            .accounts
            .get(&address)
            .and_then(|a| seed::fixture_of(a.control.clone())))
    }

    #[cfg(test)]
    fn credit_spot(
        &self,
        address: impl Into<AccountId>,
        token: TokenRef<'_>,
        amount: Decimal,
    ) -> Result<()> {
        let address: AccountId = address.into();
        // Read the clock *before* taking the state lock: `clock()` locks the
        // same mutex, and a std Mutex is not reentrant.
        let clock = self.clock(self.now())?;
        self.mutate_account(address, |account| {
            stamp_funding_baseline(account, clock);
            account::credit_entry(account, token, amount, "spot credit")?;
            Ok(())
        })
    }

    fn usd_class_transfer(
        &self,
        address: impl Into<AccountId>,
        transfer: &ClassTransfer<'_>,
        feed: &dyn Market,
    ) -> Result<Applied> {
        let address: AccountId = address.into();
        let clock = self.clock(self.now())?;
        let applied = self.with_account(address, |account| {
            // The **API layer** refuses a user-signed class transfer for a unified
            // account (`user_actions::refuse_on_unified`) — a unified account's funds
            // are contract-controlled, so the wallet cannot move classes itself. This
            // function is also the **CoreWriter action 7** path: the margin agent
            // contract's own `transferUsdClass`, which is exactly how a unified agent
            // recalls its perp-class cash (realized PnL) to spot for the Core→EVM
            // bridge. Refusing here stranded that cash: measured 2026-11-22, a unified
            // book's recall asked for spot 43.328106 + perp cash 0.287176 = 43.615282
            // against a 43.328106 available, the class leg was refused by this arm,
            // and the close deferred forever (the perp ledger was positive — every
            // earlier close had a *negative* one, which is why it never showed).
            stamp_funding_baseline(account, clock);
            match transfer.direction {
                Direction::ToPerp => {
                    let entry = account::spot_entry(account, transfer.token);
                    if entry.total < transfer.amount {
                        return Ok(Applied::Refused);
                    }
                    entry.total = account::sub(entry.total, transfer.amount, "usd class transfer")?;
                    account.credit_perp(DEFAULT_DEX, transfer.amount, "usd class transfer")?;
                    stamp_funding_baseline(account, clock);
                }
                Direction::ToSpot => {
                    // A mark not yet served (`view` faults) is a refusal,
                    // never a guess; the caller re-sends. The margin in use
                    // stays on the dex (the docs' transfer floor); a standard
                    // account's wallet also never sends more than its cash.
                    let Some(bound) = account::perp_transfer_bound(account, feed, self.rules(), DEFAULT_DEX)
                    else {
                        tracing::warn!(account = %address, amount = %transfer.amount,
                            "usd class transfer refused: the account's marks are not served yet");
                        return Ok(Applied::Refused);
                    };
                    if transfer.amount > bound {
                        tracing::warn!(account = %address, amount = %transfer.amount, withdrawable = %bound,
                            "usd class transfer refused: the amount exceeds what the default dex may send (the docs' transfer floor)");
                        return Ok(Applied::Refused);
                    }
                    account.credit_perp(DEFAULT_DEX, -transfer.amount, "usd class transfer")?;
                    account::credit_entry(account, transfer.token, transfer.amount, "usd class transfer")?;
                }
            }
            Ok(Applied::Applied)
        })?;
        if matches!(applied, Applied::Applied) {
            self.record_class_transfer(address, transfer, clock)?;
        }
        Ok(applied)
    }

    fn record_class_transfer(
        &self,
        address: AccountId,
        transfer: &ClassTransfer<'_>,
        clock: u64,
    ) -> Result<()> {
        let delta = serde_json::json!({
            "type": "accountClassTransfer",
            "usdc": fees::real_text(transfer.amount),
            "toPerp": transfer.direction == Direction::ToPerp,
        });
        self.with_state(|state| {
            state.activated.insert(address);
            state.record_ledger(&[address], clock, &delta);
            Ok(())
        })?;
        self.touch();
        Ok(())
    }

    fn note_agent(&self, address: impl Into<AccountId>, wallet: Address, name: &str) -> Result<()> {
        let address: AccountId = address.into();
        self.mutate_account(address, |account| {
            account.delegates.install(Slot::Named(name.to_string()), SignerKey::Address(wallet));
            Ok(())
        })
    }

    fn agents_of(&self, address: impl Into<AccountId>) -> Vec<(Address, String)> {
        let address: AccountId = address.into();
        self.with_state(|state| {
            Ok(state
                .accounts
                .get(&address)
                .map(|account| account.delegates.iter().filter_map(api_wallet).collect())
                .unwrap_or_default())
        })
        .unwrap_or_default()
    }

    fn approve_builder_fee(
        &self,
        address: impl Into<AccountId>,
        builder: Address,
        max_fee_rate: u64,
    ) -> Result<()> {
        let address: AccountId = address.into();
        self.mutate_account(address, |account| {
            if max_fee_rate == 0 {
                account.builder_approvals.remove(&builder);
            } else {
                account.builder_approvals.insert(builder, max_fee_rate);
            }
            Ok(())
        })
    }

    fn max_builder_fee(
        &self,
        address: impl Into<AccountId>,
        builder: Address,
    ) -> Result<Option<u64>> {
        let address: AccountId = address.into();
        self.with_state(|state| {
            Ok(state
                .accounts
                .get(&address)
                .map(|a| a.builder_approvals.get(&builder).copied().unwrap_or(0)))
        })
    }

    fn authorize_builder(
        &self,
        address: impl Into<AccountId>,
        builder: Address,
        f: u64,
    ) -> Result<order::BuilderFee> {
        let address: AccountId = address.into();
        let cap = self.rules().fees.builder_cap;
        if f > cap {
            return Err(Error::bad_request(format!(
                "venue-sim: the builder fee {f} exceeds the perp builder fee cap of {cap} \
                 tenths of a basis point (0.1%)."
            )));
        }
        match self.max_builder_fee(address, builder)?.unwrap_or(0) {
            0 => Err(Error::bad_request("Builder fee has not been approved.")),
            max if f > max => Err(Error::bad_request(format!(
                "venue-sim: the builder fee {f} exceeds the {max} tenths of a basis point \
                 the account approved for builder {builder}."
            ))),
            _ => Ok(order::BuilderFee { builder, f }),
        }
    }

    fn use_nonce(&self, signer: impl Into<AccountId>, nonce: u64, now_ms: u64) -> Result<()> {
        let signer: AccountId = signer.into();
        let rule = self.rules().nonces;
        self.mutate_state(|st| {
            let book = st.nonces.entry(signer).or_default();
            rule.check(book, nonce, now_ms).map_err(nonce_refusal)?;
            rule.spend(book, nonce);
            Ok(())
        })
    }
}
