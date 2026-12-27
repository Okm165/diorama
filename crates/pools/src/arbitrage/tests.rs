//! The rule, against a pool without a node: a constant-liquidity v3 pool and a
//! faucet behind the [`Chain`] seam, and a fixed table of the venues'
//! reference prices. Every number a test starts from is one the live
//! substrate showed on 2026-11-25. (How a venue's held price becomes a
//! reference is the market core's: `diorama_market::reference`'s tests.)
use super::*;
use alloy_primitives::{address, U512};

const WHYPE: Address = address!("5555555555555555555555555555555555555555");
const USDC: Address = address!("b88339CB7199b77E23DB6E890353E22632Ba630f");
const USDT0: Address = address!("B8CE59FC3717ada4C02eaDF9682A9e934F625ebb");
const WHYPE_POOL: Address = address!("e712D505572b3f84C1B4deB99E1BeAb9dd0E23c9");
const USDT_POOL: Address = address!("55443b2A8Ee28dc35172d9e7D8982b4282415356");
/// The live pools' in-range liquidity.
const WHYPE_LIQUIDITY: u128 = 305_317_473_717_995_395;
const USDT_LIQUIDITY: u128 = 41_855_673_686_288;

const NOW: u64 = 1_795_640_000_000;

/// Chain 1's tokens and pools (Ethereum mainnet's).
const MAINNET_USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
const WETH_POOL: Address = address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640");
const WBTC_POOL: Address = address!("CBCdF9626bC03E24f779434178A73a0B4bad62eD");

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).expect("a decimal")
}

/// The table under test: both chain-999 pools, the stock given per test.
fn table(whype_kept: bool, stock: &[(Address, u64)]) -> ScenarioTable {
    let stock: String = stock
        .iter()
        .map(|(token, amount)| {
            format!("[[chain.999.arbitrageur.stock]]\ntoken = \"{token}\"\namount = {amount}\n")
        })
        .collect();
    let src = format!(
        r#"
[chain.999]
swap_router = "0x6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77"
swap_quoter = "0x03A918028f22D9E1473B7959C927AD7425A45C7C"

[chain.999.arbitrageur]
account = "0x00000000000000000000000000000000005ce0a1"
interval_ms = 2000
gas_stipend_wei = "1000000000000000000"
# These laws are about the band: one swap makes any move.
max_step_bps = 10000

{stock}
[asset.WHYPE]
venue = "alpha"
markets = "HYPE @107"
pool_999 = "{WHYPE_POOL}"
token_999 = "{WHYPE}"
arbitrage = {whype_kept}

[asset.USDT]
venue = "alpha"
markets = "@166"
pool_999 = "{USDT_POOL}"
token_999 = "{USDT0}"
arbitrage = true
"#
    );
    ScenarioTable::parse(&src, "test").expect("the test table loads")
}

const FULL_STOCK: [(Address, u64); 3] = [(USDC, 1_000_000), (WHYPE, 16_000), (USDT0, 1_000_000)];

struct FakePool {
    facts: PoolFacts,
    sqrt: U256,
    liquidity: u128,
    /// Where the pool's liquidity ends on the way down (`None` = nowhere).
    floor: Option<U256>,
}

#[derive(Default)]
struct FakeState {
    pools: HashMap<Address, FakePool>,
    balances: HashMap<Address, U256>,
    refills: Vec<(Address, U256)>,
    /// `(pool, token in, amount spent)` per sent swap.
    swaps: Vec<(Address, Address, U256)>,
    faucet_down: bool,
    /// Somebody else's swap landing right after a quote: the pool is here
    /// when the quoted swap is sent.
    after_quote: Option<U256>,
    /// A forked pool's sparse tick liquidity: a quote or a swap that moves
    /// the price by more than this many basis points reverts `LS` (Uniswap
    /// v3's liquidity underflow while crossing ticks).
    revert_beyond_bps: Option<u32>,
    /// The next this many quotes revert whatever their size.
    failing_quotes: u32,
    /// The next this many reads of a pool's facts fail as a chain still
    /// starting does (`eth_call: transport`).
    failing_facts: u32,
    /// The next this many swaps are sent and never mine (the shared sender's
    /// replacements spent).
    unmined_swaps: u32,
    /// The sizes (bps of price) the swaps were sent at, mined or not.
    sent_steps: Vec<u32>,
    /// The pools of each bundle sent ([`Chain::swap_together`]), in order.
    bundles: Vec<Vec<Address>>,
}

/// A pool whose liquidity is constant across the range a test moves it, a
/// balance sheet, and a faucet.
#[derive(Default)]
struct FakeChain {
    state: Mutex<FakeState>,
}

impl FakeChain {
    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_pool(self, pool: Address, facts: PoolFacts, liquidity: u128, sqrt: U256) -> Self {
        self.state().pools.insert(
            pool,
            FakePool {
                facts,
                sqrt,
                liquidity,
                floor: None,
            },
        );
        self
    }

    fn give(&self, token: Address, whole: u64, decimals: u8) {
        let raw = U256::from(whole) * U256::from(10u8).pow(U256::from(decimals));
        self.state().balances.insert(token, raw);
    }

    /// Somebody else's swap: the pool is at `sqrt` now.
    fn push(&self, pool: Address, sqrt: U256) {
        self.state().pools.get_mut(&pool).expect("the pool").sqrt = sqrt;
    }

    fn swaps(&self) -> usize {
        self.state().swaps.len()
    }

    /// The input a move from `now` to `target` takes, fee included.
    fn need(pool: &FakePool, target: U256) -> U256 {
        let (now, target, liquidity) = (U512::from(pool.sqrt), U512::from(target), U512::from(pool.liquidity));
        let q96 = U512::from(1u8) << 96usize;
        let net = if target > now {
            (liquidity * (target - now)).div_ceil(q96)
        } else {
            (liquidity * q96 * (now - target)).div_ceil(now * target)
        };
        let fee = U512::from(pool.facts.fee_pips);
        let million = U512::from(1_000_000u32);
        U256::uint_try_from((net * million).div_ceil(million - fee)).expect("fits")
    }
}

use alloy_primitives::ruint::UintTryFrom;

/// Whether a move from `now` to `target` (sqrt words) moves the price by more
/// than `bps` basis points.
fn beyond(now: U256, target: U256, bps: u32) -> bool {
    let (now2, target2) = (U512::from(now) * U512::from(now), U512::from(target) * U512::from(target));
    let gap = if target2 > now2 { target2 - now2 } else { now2 - target2 };
    gap * U512::from(10_000u32) > now2 * U512::from(bps)
}

fn reverted() -> Error {
    Error::bad_request("execution reverted: LS")
}

/// Uniswap v3's `SPL`: a swap's price limit must lie beyond the pool's
/// price, on the side the swap moves it (down when token0 goes in).
fn past_limit(pool: &FakePool, leg: &Leg, limit: U256) -> Option<Error> {
    let falls = leg.token_in == pool.facts.token0;
    let valid = if falls { limit < pool.sqrt } else { limit > pool.sqrt };
    (!valid).then(|| Error::bad_request("execution reverted: SPL"))
}

impl Chain for FakeChain {
    fn pool_facts(&self, pool: Address) -> BoxFuture<'_, Result<PoolFacts>> {
        let mut state = self.state();
        if state.failing_facts > 0 {
            state.failing_facts -= 1;
            return Box::pin(async move { Err(Error::bad_request("eth_call: transport (the chain is starting)")) });
        }
        let facts = state.pools.get(&pool).map(|p| p.facts);
        drop(state);
        Box::pin(async move { facts.ok_or_else(|| Error::bad_request("no such pool")) })
    }

    fn decimals(&self, token: Address) -> BoxFuture<'_, Result<u8>> {
        let places = match token {
            WHYPE | WETH => 18,
            WBTC => 8,
            _ => 6,
        };
        Box::pin(async move { Ok(places) })
    }

    fn sqrt_price(&self, pool: Address) -> BoxFuture<'_, Result<U256>> {
        let sqrt = self.state().pools.get(&pool).map(|p| p.sqrt);
        Box::pin(async move { sqrt.ok_or_else(|| Error::bad_request("no such pool")) })
    }

    fn input_to_reach(&self, leg: Leg, target: U256) -> BoxFuture<'_, Result<Reach>> {
        let mut state = self.state();
        let sparse = state.revert_beyond_bps.is_some_and(|bps| beyond(state.pools[&leg.pool].sqrt, target, bps));
        if sparse || state.failing_quotes > 0 {
            state.failing_quotes = state.failing_quotes.saturating_sub(1);
            return Box::pin(async move { Err(reverted()) });
        }
        let pool = &state.pools[&leg.pool];
        if let Some(spl) = past_limit(pool, &leg, target) {
            return Box::pin(async move { Err(spl) });
        }
        let reached = match pool.floor {
            Some(floor) if target < floor => floor,
            _ => target,
        };
        let reach = Reach {
            amount_in: Self::need(pool, reached),
            sqrt_after: reached,
        };
        if let Some(moved) = state.after_quote.take() {
            state.pools.get_mut(&leg.pool).expect("the pool").sqrt = moved;
        }
        Box::pin(async move { Ok(reach) })
    }

    fn balance(&self, token: Address) -> BoxFuture<'_, Result<U256>> {
        let held = self.state().balances.get(&token).copied().unwrap_or_default();
        Box::pin(async move { Ok(held) })
    }

    fn refill(&self, token: Address, amount: U256) -> BoxFuture<'_, Result<()>> {
        let mut state = self.state();
        let outcome = if state.faucet_down {
            Err(Fault::Faucet {
                token,
                status: 503,
                answer: "down".into(),
            }
            .into())
        } else {
            state.balances.insert(token, amount);
            state.refills.push((token, amount));
            Ok(())
        };
        Box::pin(async move { outcome })
    }

    fn swap(&self, leg: Leg, amount_in: U256, target: U256) -> BoxFuture<'_, Result<()>> {
        let mut state = self.state();
        let bps = math::gap(math::price_at(state.pools[&leg.pool].sqrt, WHYPE_ORIENTATION).unwrap_or_default(), math::price_at(target, WHYPE_ORIENTATION).unwrap_or_default())
            .map_or(0, |gap| u32::try_from((gap.abs() * Decimal::from(10_000)).round().mantissa()).unwrap_or(u32::MAX));
        state.sent_steps.push(bps);
        if state.unmined_swaps > 0 {
            state.unmined_swaps -= 1;
            let unmined = diorama_anvil::Error::WriteUnmined { tx: "0xc70e".into(), timeout_ms: 90_000 };
            return Box::pin(async move { Err(unmined.into()) });
        }
        if state.revert_beyond_bps.is_some_and(|bps| beyond(state.pools[&leg.pool].sqrt, target, bps)) {
            return Box::pin(async move { Err(reverted()) });
        }
        if let Some(spl) = past_limit(&state.pools[&leg.pool], &leg, target) {
            return Box::pin(async move { Err(spl) });
        }
        Self::apply(&mut state, leg, amount_in, target);
        Box::pin(async move { Ok(()) })
    }

    fn swap_together(&self, swaps: Vec<Swap>) -> BoxFuture<'_, Result<()>> {
        let mut state = self.state();
        state.bundles.push(swaps.iter().map(|swap| swap.leg.pool).collect());
        // One transaction: a leg that reverts reverts them all.
        if let Some(refused) = swaps.iter().find_map(|swap| past_limit(&state.pools[&swap.leg.pool], &swap.leg, swap.limit)) {
            return Box::pin(async move { Err(refused) });
        }
        for swap in swaps {
            Self::apply(&mut state, swap.leg, swap.amount_in, swap.limit);
        }
        Box::pin(async move { Ok(()) })
    }
}

impl FakeChain {
    /// A mined swap: the pool moves to the limit, or part of the way when
    /// the input is short of the move, and the account pays what it spent.
    fn apply(state: &mut FakeState, leg: Leg, amount_in: U256, target: U256) {
        let need = Self::need(&state.pools[&leg.pool], target);
        let spent = need.min(amount_in);
        let pool = state.pools.get_mut(&leg.pool).expect("the pool");
        pool.sqrt = if spent == need {
            target
        } else if target > pool.sqrt {
            pool.sqrt + (target - pool.sqrt) * spent / need
        } else {
            pool.sqrt - (pool.sqrt - target) * spent / need
        };
        let held = state.balances.entry(leg.token_in).or_default();
        *held -= spent;
        state.swaps.push((leg.pool, leg.token_in, spent));
    }
}

const WHYPE_FACTS: PoolFacts = PoolFacts {
    token0: WHYPE,
    token1: USDC,
    decimals0: 18,
    decimals1: 6,
    fee_pips: 3000,
};
const USDT_FACTS: PoolFacts = PoolFacts {
    token0: USDC,
    token1: USDT0,
    decimals0: 6,
    decimals1: 6,
    fee_pips: 100,
};
const WHYPE_ORIENTATION: Orientation = Orientation {
    base_is_token0: true,
    decimals0: 18,
    decimals1: 6,
};
const USDT_ORIENTATION: Orientation = Orientation {
    base_is_token0: false,
    decimals0: 6,
    decimals1: 6,
};

fn whype_at(price: &str) -> U256 {
    math::sqrt_price_for(d(price), WHYPE_ORIENTATION).expect("a limit")
}
fn usdt_at(price: &str) -> U256 {
    math::sqrt_price_for(d(price), USDT_ORIENTATION).expect("a limit")
}

/// The venue the tables' rows hold their pools to.
const VENUE: &str = "alpha";

/// One market's reference, as the venue serves it while it hears it.
fn quoted(market: &str, price: &str) -> diorama_market::reference::Reference {
    diorama_market::reference::Reference {
        market: market.into(),
        reference: Some(d(price)),
        oracle: Some(d(price)),
        oracle_live: true,
    }
}

/// The venues' references: HYPE's oracle and the USDT0/USDC pair's mid.
fn venue(hype_oracle: &str, usdt_mid: &str) -> Arc<Prices> {
    let prices = Prices::default();
    prices.set(VENUE, quoted("HYPE", hype_oracle));
    prices.set(VENUE, quoted("@166", usdt_mid));
    Arc::new(prices)
}

struct World {
    chain: Arc<FakeChain>,
    feed: Arc<Prices>,
    arbitrageur: Arbitrageur,
}

impl World {
    /// Both pools where the fork pin left them, the venue where it was at the
    /// evidence, a funded account.
    fn new(whype_pool: &str, hype_oracle: &str) -> Self {
        Self::with_table(&table(true, &FULL_STOCK), whype_pool, hype_oracle)
    }

    fn with_table(table: &ScenarioTable, whype_pool: &str, hype_oracle: &str) -> Self {
        let chain = Arc::new(
            FakeChain::default()
                .with_pool(WHYPE_POOL, WHYPE_FACTS, WHYPE_LIQUIDITY, whype_at(whype_pool))
                .with_pool(USDT_POOL, USDT_FACTS, USDT_LIQUIDITY, usdt_at("0.998975")),
        );
        chain.give(USDC, 1_000_000, 6);
        chain.give(WHYPE, 16_000, 18);
        chain.give(USDT0, 1_000_000, 6);
        let feed = venue(hype_oracle, "0.998975");
        let arbitrageur = Arbitrageur::from_table(table, ("999", chain.clone()), feed.clone())
            .expect("the table declares pools");
        Self {
            chain,
            feed,
            arbitrageur,
        }
    }

    fn hype_oracle(&self, price: &str, _at_ms: u64) {
        self.feed.set(VENUE, quoted("HYPE", price));
    }

    async fn whype_price(&self) -> Decimal {
        let sqrt = self.chain.sqrt_price(WHYPE_POOL).await.expect("slot0");
        math::price_at(sqrt, WHYPE_ORIENTATION).expect("a price")
    }

    async fn whype_gap(&self, reference: &str) -> Decimal {
        math::gap(self.whype_price().await, d(reference)).expect("a gap")
    }

    async fn state_of(&self, asset: &str, now_ms: u64) -> report::PoolStatus {
        let status = self.arbitrageur.status(now_ms).await;
        status
            .pools
            .into_iter()
            .find(|pool| pool.asset == asset)
            .expect("the pool is declared")
    }
}

/// On the reference to within the limit's own flooring.
fn at_reference(gap: Decimal) -> bool {
    gap.abs() < d("0.000000000001")
}

// ---- the band -------------------------------------------------------------

#[tokio::test]
async fn a_pool_inside_its_own_fee_band_is_left_alone() {
    // 61.80 against 61.932 is −0.21 %: inside 0.30 %.
    let world = World::new("61.80", "61.932");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0, "nothing trades inside the band");
    assert_eq!(world.state_of("WHYPE", NOW).await.state, "inside");
}

/// Today's evidence: the pool at 61.210960, the venue's HYPE oracle at
/// 61.9995, −1.272 %. One pass trades it to the reference — not to the band's
/// edge — and the next pass has nothing to do.
#[tokio::test]
async fn a_pool_outside_its_band_is_swapped_to_the_reference_not_to_the_edge() {
    let world = World::new("61.210960", "61.9995");
    assert_eq!(world.state_of("WHYPE", NOW).await.state, "outside");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    let gap = world.whype_gap("61.9995").await;
    assert!(at_reference(gap), "the pool is at the reference, gap {gap}");
    // Bought back up with USDC: the pool was cheap.
    let (pool, token_in, spent) = world.chain.state().swaps[0];
    assert_eq!((pool, token_in), (WHYPE_POOL, USDC));
    assert!(spent > U256::ZERO);
    let status = world.state_of("WHYPE", NOW).await;
    assert_eq!(status.state, "inside");
    let moved = status.last_move.expect("the swap is reported");
    assert_eq!(moved.price_before, d("61.21096"));
    assert_eq!(moved.target, d("61.9995"));
    assert_eq!(moved.price_after, d("61.9995"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1, "an idle pass sends nothing");
}

/// The margin the reference buys: after a correction the venue may tick the
/// whole fee tier either way before the pool is outside again.
#[tokio::test]
async fn after_a_correction_the_next_oracle_ticks_stay_inside_the_band() {
    let world = World::new("61.210960", "62.000");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    for tick in ["62.050", "62.180", "61.830", "61.815"] {
        world.hype_oracle(tick, NOW);
        world.arbitrageur.pass(NOW).await;
        assert_eq!(world.chain.swaps(), 1, "{tick} is inside 0.30 % of 62.000");
    }
    // 62.20 is 0.32 % above where the pool was left.
    world.hype_oracle("62.200", NOW);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 2);
    assert!(at_reference(world.whype_gap("62.200").await));
}

/// USDT0/USDC is held to the venue's pair, not to parity: 0.998867 (the fork
/// pin) against the pair's 0.998975 is 1.1 bp, outside the pool's 1 bp tier,
/// and the swap ends at the pair's price. The asset is `token1` here, so this
/// is also the other orientation.
#[tokio::test]
async fn the_stable_pool_is_held_to_the_venues_pair_not_to_parity() {
    let world = World::new("61.932", "61.932");
    world.chain.push(USDT_POOL, usdt_at("0.998867"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    // USDT0 was cheap in the pool: USDC goes in.
    assert_eq!(world.chain.state().swaps[0].1, USDC);
    let sqrt = world.chain.sqrt_price(USDT_POOL).await.expect("slot0");
    let price = math::price_at(sqrt, USDT_ORIENTATION).expect("a price");
    assert!(at_reference(math::gap(price, d("0.998975")).expect("a gap")));
    assert!(math::outside_band(math::gap(price, Decimal::ONE).expect("a gap"), 100));
}

// ---- scenarios ------------------------------------------------------------

/// A swap that moves the pool away from the venue — a liquidation's sale —
/// is traded back, so the next sale starts from the oracle's price.
#[tokio::test]
async fn a_liquidations_sale_is_traded_back() {
    let world = World::new("61.932", "61.932");
    world.chain.push(WHYPE_POOL, whype_at("60.70"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    assert!(at_reference(world.whype_gap("61.932").await));
}

/// A scenario that dislocates the pool holds it: the scenario's own step
/// puts the pool 5 % under the venue, and the passes leave it there until
/// the hold's expiry — then trade it back.
#[tokio::test]
async fn a_held_pool_keeps_its_dislocation_until_the_hold_expires() {
    let world = World::new("61.932", "61.932");
    let hold = world
        .arbitrageur
        .hold("WHYPE", 600, "thin-pool drill", NOW)
        .expect("held");
    assert_eq!((hold.until_ms, hold.seconds_left), (NOW + 600_000, 600));
    let moved = world
        .arbitrageur
        .step("WHYPE", Some(d("58.8354")))
        .await
        .expect("the scenario's own step moves a held pool");
    assert!(moved.swapped);
    // The venue keeps speaking throughout: the hold is what stops the trade.
    for elapsed in [0, 2_000, 599_999, 300_000] {
        world.hype_oracle("61.932", NOW + elapsed);
        world.arbitrageur.pass(NOW + elapsed).await;
        assert_eq!(world.chain.swaps(), 1, "held at +{elapsed} ms");
    }
    let midway = world.state_of("WHYPE", NOW + 300_000).await;
    assert_eq!(midway.state, "held");
    let served = midway.hold.expect("the hold is served");
    assert_eq!((served.seconds_left, served.reason.as_str()), (300, "thin-pool drill"));
    assert_eq!(midway.gap, Some(d("-0.05")));
    // The other pool is not held.
    assert_eq!(world.state_of("USDT", NOW).await.state, "inside");
    world.hype_oracle("61.932", NOW + 600_000);
    world.arbitrageur.pass(NOW + 600_000).await;
    assert_eq!(world.chain.swaps(), 2, "the hold expired");
    assert!(at_reference(world.whype_gap("61.932").await));
    assert_eq!(world.state_of("WHYPE", NOW + 600_000).await.state, "inside");
}

#[tokio::test]
async fn a_release_ends_a_hold_at_once() {
    let world = World::new("60.70", "61.932");
    world.arbitrageur.hold(&WHYPE_POOL.to_string(), 600, "drill", NOW).expect("held by address");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    assert!(world.arbitrageur.release("WHYPE").expect("known"));
    assert!(!world.arbitrageur.release("WHYPE").expect("known"), "nothing left to release");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
}

#[tokio::test]
async fn a_hold_needs_an_expiry_and_a_declared_pool() {
    let world = World::new("61.932", "61.932");
    assert!(world.arbitrageur.hold("WHYPE", 0, "forever", NOW).is_err());
    assert!(world.arbitrageur.hold("WBTC", 60, "no such pool", NOW).is_err());
    assert!(world.arbitrageur.step("WBTC", None).await.is_err());
}

/// A venue nobody is hearing is no reference: a market the venues serve no
/// reference for (a stalled plane's last oracle aged out of their window, or
/// the venues unreachable) is not traded against.
#[tokio::test]
async fn a_silent_venue_is_no_reference() {
    let world = World::new("60.70", "61.932");
    let stale = NOW + 30_001;
    world.feed.forget(VENUE, "HYPE");
    world.arbitrageur.pass(stale).await;
    assert_eq!(world.chain.swaps(), 0);
    let status = world.state_of("WHYPE", stale).await;
    assert_eq!(status.state, "silent");
    assert!(status.said.expect("said once").contains("no live price for HYPE"));
    assert!(matches!(
        world.arbitrageur.step("WHYPE", None).await,
        Err(Error::Arbitrage(fault)) if matches!(*fault, Fault::NoReference { .. })
    ));
    // The venue speaks again: the pool is kept again and the note is gone.
    world.hype_oracle("61.932", stale);
    world.arbitrageur.pass(stale).await;
    assert_eq!(world.chain.swaps(), 1);
    assert_eq!(world.state_of("WHYPE", stale).await.said, None);
}

/// Readiness (`GET /readyz`) says whether the keeper can hold its pools now:
/// not before its pools are read from the chain, not while a kept pool's
/// venue is silent (naming the pool and the market), and again once it speaks.
#[tokio::test]
async fn the_keeper_is_ready_only_while_it_can_hold_every_kept_pool() {
    let world = World::new("61.80", "61.932");
    let unread = world.arbitrageur.unready();
    assert!(unread.len() == 1 && unread[0].contains("not read from the chain"), "{unread:?}");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.arbitrageur.unready(), Vec::<String>::new(), "read and priced: ready");
    world.feed.forget(VENUE, "HYPE");
    let silent = world.arbitrageur.unready();
    assert!(silent.len() == 1 && silent[0].contains("WHYPE") && silent[0].contains("HYPE"), "{silent:?}");
    world.hype_oracle("61.932", NOW);
    assert_eq!(world.arbitrageur.unready(), Vec::<String>::new(), "the venue speaks again");
}

/// `arbitrage = false`: the passes leave the pool to drift, and the scenario
/// verb's step still moves it — through the same sender.
#[tokio::test]
async fn a_pool_that_is_not_kept_drifts_and_the_scenario_step_still_moves_it() {
    let world = World::with_table(&table(false, &FULL_STOCK), "60.70", "61.932");
    assert_eq!(world.arbitrageur.kept(), vec!["USDT (@166 on alpha)".to_string()]);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    assert_eq!(world.state_of("WHYPE", NOW).await.state, "off");
    let moved = world.arbitrageur.step("WHYPE", None).await.expect("the step");
    assert!(moved.swapped);
    assert!(at_reference(world.whype_gap("61.932").await));
}

/// The scenario's step lands on the exact word a price maps to, and a second
/// step to the same price sends nothing.
#[tokio::test]
async fn a_step_to_a_price_is_exact_and_sends_nothing_twice() {
    let world = World::new("61.932", "61.932");
    let first = world.arbitrageur.step("WHYPE", Some(d("52"))).await.expect("moved");
    assert!(first.swapped);
    assert_eq!(world.chain.sqrt_price(WHYPE_POOL).await.expect("slot0"), whype_at("52"));
    let again = world.arbitrageur.step("WHYPE", Some(d("52"))).await.expect("a no-op");
    assert!(!again.swapped);
    assert_eq!(world.chain.swaps(), 1);
}

/// Law: a joint step moves every pool in ONE transaction. Chain 1's
/// USDC/WETH and WBTC/WETH pools stepped together are both at their prices
/// after one bundle carrying both swaps, and no swap is sent alone
/// (2026-12-10 23:03Z: two pools swapped one by one took a 12 s block each,
/// 41.9 s a step against 13 s planned).
#[tokio::test]
async fn a_joint_step_moves_every_pool_in_one_transaction() {
    let mainnet = mainnet_chain();
    let feed = venue("62.20", "0.998975");
    let lane = Arbitrageur::from_table(&two_chain_table(), ("1", mainnet.clone() as Arc<dyn Chain>), feed).expect("chain 1");
    let wanted = [("WETH".to_string(), d("1690")), ("WBTC".to_string(), d("52.8"))];
    let moved = lane.step_together(&wanted).await.expect("moved");
    assert_eq!(mainnet.state().bundles, vec![vec![WETH_POOL, WBTC_POOL]], "one transaction, both swaps");
    assert!(mainnet.state().sent_steps.is_empty(), "no swap sent alone");
    let at = |price: &str, orientation| math::sqrt_price_for(d(price), orientation).expect("a limit");
    assert_eq!(mainnet.sqrt_price(WETH_POOL).await.expect("slot0"), at("1690", WETH_ORIENTATION));
    assert_eq!(mainnet.sqrt_price(WBTC_POOL).await.expect("slot0"), at("52.8", WBTC_ORIENTATION));
    assert!(moved.iter().all(|m| m.swapped && m.complete && m.steps == 1), "{moved:?}");
}

/// Law: a joint step wider than one swap (`max_step_bps`, 200 here) is
/// never left short: the bundle carries each pool's first swap, the rest
/// is settled alone, and each move counts every swap it took.
#[tokio::test]
async fn a_joint_step_wider_than_one_swap_settles_the_rest_alone() {
    let mainnet = mainnet_chain();
    let lane = Arbitrageur::from_table(&two_chain_table(), ("1", mainnet.clone() as Arc<dyn Chain>), venue("62.20", "0.998975")).expect("chain 1");
    let wanted = [("WETH".to_string(), d("1600")), ("WBTC".to_string(), d("55"))];
    let moved = lane.step_together(&wanted).await.expect("moved");
    assert_eq!(mainnet.state().bundles, vec![vec![WETH_POOL, WBTC_POOL]], "the first swaps bundled");
    let at = |price: &str, orientation| math::sqrt_price_for(d(price), orientation).expect("a limit");
    assert_eq!(mainnet.sqrt_price(WETH_POOL).await.expect("slot0"), at("1600", WETH_ORIENTATION));
    assert_eq!(mainnet.sqrt_price(WBTC_POOL).await.expect("slot0"), at("55", WBTC_ORIENTATION));
    assert!(moved.iter().all(|m| m.swapped && m.complete && m.steps > 1), "{moved:?}");
}

// ---- inventory ------------------------------------------------------------

/// Short of a move's input, the account is refilled to the declared stock —
/// once, by the faucet — and the swap goes through.
#[tokio::test]
async fn inventory_short_of_a_move_is_refilled_to_the_declared_stock() {
    let world = World::new("61.210960", "61.9995");
    world.chain.give(USDC, 100, 6);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    let million_usdc = U256::from(1_000_000_000_000u64);
    assert_eq!(world.chain.state().refills, vec![(USDC, million_usdc)]);
    // The stock now funds the next move without the faucet.
    world.chain.push(WHYPE_POOL, whype_at("61.21"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 2);
    assert_eq!(world.chain.state().refills.len(), 1);
}

/// A move that needs more than the declared stock is a loud fault naming the
/// amount: nothing is minted, nothing is sent, and the status carries it.
#[tokio::test]
async fn a_move_the_declared_stock_cannot_fund_is_refused_with_the_amount_needed() {
    let small = [(USDC, 1_000), (WHYPE, 16_000), (USDT0, 1_000_000)];
    let world = World::with_table(&table(true, &small), "61.210960", "61.9995");
    world.chain.give(USDC, 250, 6);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0, "nothing is sent");
    assert!(world.chain.state().refills.is_empty(), "nothing is minted");
    let said = world.state_of("WHYPE", NOW).await.said.expect("the fault stands");
    assert!(said.starts_with("insufficient inventory"), "{said}");
    assert!(said.contains("the arbitrageur holds 250 and the token's declared stock is 1000"), "{said}");
    // The amount the move needed, to the token's last unit.
    let needed = FakeChain::need(&world.chain.state().pools[&WHYPE_POOL], whype_at("61.9995"));
    assert!(said.contains(&format!("needs {} of token {USDC}", report::whole(needed, 6))), "{said}");
    // The scenario's step is refused the same way, as a typed fault.
    let refused = world.arbitrageur.step("WHYPE", None).await;
    assert!(matches!(refused, Err(Error::Arbitrage(fault)) if matches!(*fault, Fault::Inventory { .. })));
}

#[tokio::test]
async fn a_faucet_that_does_not_deal_is_a_fault_and_nothing_is_sent() {
    let world = World::new("61.210960", "61.9995");
    world.chain.give(USDC, 0, 6);
    world.chain.state().faucet_down = true;
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    let said = world.state_of("WHYPE", NOW).await.said.expect("the fault stands");
    assert!(said.contains("the engine's faucet could not set"), "{said}");
}

/// The pool moves away between the quote and the swap, and the account held
/// only what the quote asked for: the swap spends all of it and ends short,
/// a refused step; the next, smaller step starts from where the pool is,
/// refills the stock and reaches the reference.
/// Law: a write that does not mine says nothing about its size: the step is
/// kept, the pass ends, and the next pass sends the same step again (a test deployment,
/// 2026-12-09: each timeout halved the WETH pool's step, 5,000 bps to 9). A
/// revert, a refused request and a short quote are what shrink a step.
#[tokio::test]
async fn a_write_that_does_not_mine_keeps_its_step() {
    let world = World::new("60.70", "61.932");
    world.chain.state().unmined_swaps = 1;
    world.arbitrageur.pass(NOW).await;
    let first = world.chain.state().sent_steps.clone();
    assert_eq!(first.len(), 1, "one send, no halving after it: {first:?}");
    assert!(!at_reference(world.whype_gap("61.932").await), "not moved yet");
    world.arbitrageur.pass(NOW).await;
    let steps = world.chain.state().sent_steps.clone();
    assert_eq!(steps[1], steps[0], "the next pass sends the same step: {steps:?}");
    assert!(at_reference(world.whype_gap("61.932").await), "and the pool reaches the reference");
    let unmined: Error = diorama_anvil::Error::WriteUnmined { tx: "0x".into(), timeout_ms: 1 }.into();
    let reverted: Error = diorama_anvil::Error::WriteReverted { tx: "0x".into() }.into();
    let starved: Error = diorama_anvil::Error::WriteOutOfGas { tx: "0x".into() }.into();
    assert!(!super::size_refused(&unmined) && super::size_refused(&reverted) && super::size_refused(&self::reverted()));
    assert!(!super::size_refused(&starved), "out of gas is the gas given, not the size asked");
}

#[tokio::test]
async fn a_swap_that_falls_short_is_continued_by_a_smaller_step() {
    let world = World::new("61.210960", "61.9995");
    let quoted = FakeChain::need(&world.chain.state().pools[&WHYPE_POOL], whype_at("61.9995"));
    world.chain.state().balances.insert(USDC, quoted);
    world.chain.state().after_quote = Some(whype_at("60.0"));
    let moved = world.arbitrageur.step("WHYPE", None).await.expect("the move completes");
    assert!(moved.complete && moved.steps >= 1, "{moved:?}");
    assert!(world.chain.swaps() >= 2, "the short swap and the steps after it");
    assert!(at_reference(world.whype_gap("61.9995").await));
}

// ---- the pool and the table ------------------------------------------------

/// A pool whose liquidity ends at 50 is moved toward 40 as far as its
/// liquidity goes (each quote that falls short is a refused step, halved),
/// reported short of the target; from there no step moves it, and the next
/// move is the fault naming where a swap stops, with nothing sent.
#[tokio::test]
async fn a_pool_without_liquidity_to_the_price_is_moved_to_where_it_ends() {
    let world = World::new("61.932", "61.932");
    world.chain.state().pools.get_mut(&WHYPE_POOL).expect("the pool").floor = Some(whype_at("50"));
    let moved = world.arbitrageur.step("WHYPE", Some(d("40"))).await.expect("moved part of the way");
    assert!(!moved.complete, "{moved:?}");
    let price = world.whype_price().await;
    assert!(price >= d("50") && price < d("50.1"), "at the liquidity's end: {price}");
    world.chain.push(WHYPE_POOL, whype_at("50"));
    let swaps = world.chain.swaps();
    let refused = world.arbitrageur.step("WHYPE", Some(d("40"))).await;
    let Err(Error::Arbitrage(fault)) = refused else {
        panic!("expected a fault, got {refused:?}");
    };
    assert!(fault.to_string().contains("has no liquidity to 40"), "{fault}");
    assert_eq!(world.chain.swaps(), swaps, "nothing sent");
}

#[tokio::test]
async fn a_row_the_chain_contradicts_is_a_fault_not_a_guess() {
    // token_999 is not one of the pool's tokens.
    let world = World::new("61.932", "61.932");
    world.chain.state().pools.get_mut(&WHYPE_POOL).expect("the pool").facts.token0 = USDT0;
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    let status = world.arbitrageur.status(NOW).await;
    assert!(status.fault.expect("the table fault").contains("is neither token of pool"));
    assert!(status.pools.iter().all(|pool| pool.state == "unread"));

    // A token a pool trades has no stock row.
    let unstocked = [(USDC, 1_000_000), (WHYPE, 16_000)];
    let world = World::with_table(&table(true, &unstocked), "61.932", "61.932");
    let status = world.arbitrageur.status(NOW).await;
    let fault = status.fault.expect("the table fault");
    assert!(fault.contains(&format!("USDT's pool trades token {USDT0}, which has no")), "{fault}");
}

/// The status document's shape: what `make substrate-attest` reads by name.
#[tokio::test]
async fn the_status_document_names_the_pools_the_holds_and_the_inventory() {
    let world = World::new("61.210960", "61.9995");
    world.arbitrageur.hold("USDT", 120, "depeg drill", NOW).expect("held");
    let doc = serde_json::to_value(world.arbitrageur.status(NOW).await).expect("json");
    assert_eq!(doc["account"], "0x00000000000000000000000000000000005ce0a1");
    assert_eq!(doc["interval_ms"], 2000);
    let whype = &doc["pools"][1];
    assert_eq!(whype["asset"], "WHYPE");
    assert_eq!(whype["pool"], serde_json::json!(WHYPE_POOL));
    assert_eq!(whype["reference_market"], "HYPE");
    assert_eq!(whype["arbitrage"], true);
    assert_eq!(whype["state"], "outside");
    assert_eq!(whype["fee_pips"], 3000);
    assert_eq!(whype["price"], "61.21096");
    assert_eq!(whype["reference"], "61.9995");
    assert_eq!(whype["gap"], "-0.01271849");
    let usdt = &doc["pools"][0];
    assert_eq!(usdt["state"], "held");
    assert_eq!(usdt["hold"]["seconds_left"], 120);
    assert_eq!(usdt["hold"]["reason"], "depeg drill");
    assert_eq!(doc["inventory"][0]["balance"], "1000000");
    assert_eq!(doc["inventory"][0]["stock"], "1000000");
}

// ---- one price across both forks -------------------------------------------

/// Both chains' tables: chain 1's USDC/WETH and WBTC/WETH, chain 999's WHYPE
/// and USDT pools.
fn two_chain_table() -> ScenarioTable {
    two_chain_table_with("", "1000000")
}

/// The two-chain table with chain 1's stepping rows (`extra`) and its WETH
/// stock in whole tokens.
fn two_chain_table_with(extra: &str, weth_stock: &str) -> ScenarioTable {
    let src = format!(
        r#"
[chain.1]
swap_router = "0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45"
swap_quoter = "0x61fFE014bA17989E743c5F6cB21bF9697530B21e"
[chain.1.arbitrageur]
account = "0x00000000000000000000000000000000005ce0a1"
interval_ms = 12000
gas_stipend_wei = "1000000000000000000"
{extra}
[[chain.1.arbitrageur.stock]]
token = "{MAINNET_USDC}"
amount = 2000000000
[[chain.1.arbitrageur.stock]]
token = "{WETH}"
amount = {weth_stock}
[[chain.1.arbitrageur.stock]]
token = "{WBTC}"
amount = 50000

[asset.WETH]
venue = "alpha"
markets = "ETH"
pool_1 = "{WETH_POOL}"
token_1 = "{WETH}"
arbitrage = true

[asset.WBTC]
venue = "alpha"
markets = "BTC"
pool_1 = "{WBTC_POOL}"
token_1 = "{WBTC}"
arbitrage = true
"#
    );
    let mut table = ScenarioTable::parse(&src, "test").expect("chain 1's rows load");
    let v = table_src_999();
    let chain_999 = ScenarioTable::parse(&v, "test").expect("chain 999's rows load");
    table.chain.extend(chain_999.chain);
    table.asset.extend(chain_999.asset);
    table
}

/// Chain 999's rows, as [`table`] writes them with the full stock.
fn table_src_999() -> String {
    let stock: String = FULL_STOCK
        .iter()
        .map(|(token, amount)| format!("[[chain.999.arbitrageur.stock]]\ntoken = \"{token}\"\namount = {amount}\n"))
        .collect();
    format!(
        r#"
[chain.999]
swap_router = "0x6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77"
swap_quoter = "0x03A918028f22D9E1473B7959C927AD7425A45C7C"
[chain.999.arbitrageur]
account = "0x00000000000000000000000000000000005ce0a1"
interval_ms = 2000
gas_stipend_wei = "1000000000000000000"
max_step_bps = 10000
{stock}
[asset.WHYPE]
venue = "alpha"
markets = "HYPE @107"
pool_999 = "{WHYPE_POOL}"
token_999 = "{WHYPE}"
arbitrage = true
"#
    )
}

const WETH_ORIENTATION: Orientation = Orientation { base_is_token0: false, decimals0: 6, decimals1: 18 };
const WBTC_ORIENTATION: Orientation = Orientation { base_is_token0: true, decimals0: 8, decimals1: 18 };

/// Chain 1 as the fork left it on 2026-12-06: USDC/WETH at 1,709.15 and
/// WBTC/WETH at its own ratio, a funded account.
fn mainnet_chain() -> Arc<FakeChain> {
    let weth_facts = PoolFacts { token0: MAINNET_USDC, token1: WETH, decimals0: 6, decimals1: 18, fee_pips: 500 };
    let wbtc_facts = PoolFacts { token0: WBTC, token1: WETH, decimals0: 8, decimals1: 18, fee_pips: 3000 };
    let at = |price: &str, orientation| math::sqrt_price_for(d(price), orientation).expect("a limit");
    let chain = Arc::new(
        FakeChain::default()
            .with_pool(WETH_POOL, weth_facts, 2_000_000_000_000_000_000, at("1709.15", WETH_ORIENTATION))
            .with_pool(WBTC_POOL, wbtc_facts, 30_000_000_000_000, at("52.0", WBTC_ORIENTATION)),
    );
    chain.give(MAINNET_USDC, 2_000_000_000, 6);
    chain.give(WETH, 1_000_000, 18);
    chain.give(WBTC, 50_000, 8);
    chain
}

/// The venues' references for ETH, BTC and HYPE.
fn authority(feed: &Prices, (eth, btc, hype): (&str, &str, &str), _at_ms: u64) {
    for (coin, price) in [("ETH", eth), ("BTC", btc), ("HYPE", hype)] {
        feed.set(VENUE, quoted(coin, price));
    }
}

/// Every declared pool on every chain, and whether each is inside its own fee
/// band of the authority.
async fn bands(arbitrageurs: &Arbitrageurs, now_ms: u64) -> Vec<(String, String, &'static str)> {
    let status = arbitrageurs.status(now_ms).await;
    status.pools.into_iter().map(|p| (p.chain, p.asset, p.state)).collect()
}

/// One price per asset reaches every pool of it on both forks: with ETH at
/// 1,396 and USDC/WETH at 1,709 (the measured defect), one step brings every
/// pool on chain 1 and chain 999 inside its own fee band of the authority,
/// WBTC/WETH to BTC / ETH; after ETH moves to 1,200, one more step brings
/// both of chain 1's pools back again (WBTC/WETH moves with ETH, not BTC).
#[tokio::test]
async fn one_step_after_a_move_keeps_every_pool_on_both_forks_inside_its_band() {
    let table = two_chain_table();
    let world = World::new("59.70", "62.20");
    let mainnet = mainnet_chain();
    authority(&world.feed, ("1396", "85000", "62.20"), NOW);
    let lanes = vec![
        Arc::new(Arbitrageur::from_table(&table, ("1", mainnet.clone() as Arc<dyn Chain>), world.feed.clone()).expect("chain 1")),
        Arc::new(Arbitrageur::from_table(&table, ("999", world.chain.clone() as Arc<dyn Chain>), world.feed.clone()).expect("chain 999")),
    ];
    let arbitrageurs = Arbitrageurs::new(lanes).expect("two chains");
    let before = bands(&arbitrageurs, NOW).await;
    assert!(before.contains(&("1".into(), "WETH".into(), "outside")), "{before:?}");
    let moved = arbitrageurs.pass(NOW).await;
    assert!(moved.iter().any(|m| m.pool == WETH_POOL), "the WETH pool was traded: {moved:?}");
    for (chain, asset, state) in bands(&arbitrageurs, NOW).await {
        assert_eq!(state, "inside", "{asset} on chain {chain} after one step");
    }
    let later = NOW + 1_000;
    authority(&world.feed, ("1200", "85000", "62.20"), later);
    assert!(bands(&arbitrageurs, later).await.iter().filter(|b| b.0 == "1").all(|b| b.2 == "outside"), "ETH moved both");
    arbitrageurs.pass(later).await;
    for (chain, asset, state) in bands(&arbitrageurs, later).await {
        assert_eq!(state, "inside", "{asset} on chain {chain} after the move's step");
    }
    let wbtc = math::price_at(mainnet.sqrt_price(WBTC_POOL).await.expect("slot0"), WBTC_ORIENTATION).expect("a price");
    assert!(math::gap(wbtc, d("85000") / d("1200")).is_some_and(|gap| gap.abs() < d("0.003")), "BTC / ETH: {wbtc}");
}

/// Law: one table, every lane. A lane's read never silences another lane's
/// pools, so at every instant `unready()` names a pool exactly when its pass
/// would find it silent. Chain 1 reads and trades, then chain 999's lane and
/// a print follow read their own markets: chain 1 stays ready (it was named
/// unready for 5 h on 2026-12-09 while its passes kept trading).
#[tokio::test]
async fn one_lanes_read_never_silences_another_lanes_pools() {
    use crate::prices::tests::{heard, venue_serving};
    let rows = [("ETH", "1396"), ("BTC", "85000"), ("HYPE", "62.20"), ("@107", "62.20"), ("@166", "0.998975")];
    let served = Arc::new(Mutex::new(std::collections::BTreeMap::from(rows.map(|(m, p)| (m.to_string(), heard(m, p))))));
    let url = venue_serving(served).await;
    let venues = std::collections::BTreeMap::from([(VENUE.to_string(), url)]);
    let prices = Arc::new(Prices::served(&venues, reqwest::Client::new()));
    let table = two_chain_table();
    let mainnet = mainnet_chain();
    let hyperevm = World::new("62.20", "62.20").chain;
    let chain_1 = Arbitrageur::from_table(&table, ("1", mainnet as Arc<dyn Chain>), prices.clone()).expect("chain 1");
    let chain_999 = Arbitrageur::from_table(&table, ("999", hyperevm as Arc<dyn Chain>), prices.clone()).expect("chain 999");
    chain_1.pass(NOW).await;
    assert_eq!(chain_1.unready(), Vec::<String>::new(), "chain 1 read and priced");
    chain_999.pass(NOW).await;
    prices.refresh(&[VenueMarket { venue: VENUE.into(), market: "xyz:TSLA".into() }]).await;
    assert_eq!(chain_1.unready(), Vec::<String>::new(), "another lane's read left chain 1's rows");
    assert_eq!(chain_999.unready(), Vec::<String>::new(), "and chain 999's");
}

// ---- bounded steps -----------------------------------------------------------

/// Chain 1's arbitrageur over `chain`, the authority at ETH 1,396 and BTC
/// 85,000 (chain 1's declared stepping: 200 bps a swap, 16 swaps a pass).
fn mainnet_lane(chain: &Arc<FakeChain>) -> (Arbitrageur, Arc<Prices>) {
    let feed = venue("62.20", "0.998975");
    authority(&feed, ("1396", "85000", "62.20"), NOW);
    let lane = Arbitrageur::from_table(&two_chain_table(), ("1", chain.clone() as Arc<dyn Chain>), feed.clone()).expect("chain 1");
    (lane, feed)
}

async fn weth_price(chain: &FakeChain) -> Decimal {
    math::price_at(chain.sqrt_price(WETH_POOL).await.expect("slot0"), WETH_ORIENTATION).expect("a price")
}

/// The live defect: one swap across a forked pool's real ticks from 1,709 to
/// 1,396 reverts `LS`. With swaps that revert past 150 bps, the move is made
/// in steps: the first 200 bps step is refused and halved, each later step
/// moves at most 100 bps, the pass's 16 swaps leave it short and say so, and
/// the next pass finishes inside the pool's band at the reference.
#[tokio::test]
async fn a_large_move_is_made_in_bounded_steps_past_a_pool_that_reverts_big_swaps() {
    let chain = mainnet_chain();
    chain.state().revert_beyond_bps = Some(150);
    let (lane, _feed) = mainnet_lane(&chain);
    lane.pass(NOW).await;
    let first = lane.moves_now().into_iter().find(|m| m.pool == WETH_POOL).expect("the WETH pool moved");
    assert!(!first.complete, "16 steps of 1 % do not cover 18 %");
    assert_eq!(first.steps, 16);
    let after_one = weth_price(&chain).await;
    assert!(after_one < d("1709.15") && after_one > d("1396"), "moved part of the way: {after_one}");
    assert!(chain.state().swaps.iter().all(|s| s.0 != WETH_POOL || s.2 > U256::ZERO));
    lane.pass(NOW).await;
    let second = lane.moves_now().into_iter().find(|m| m.pool == WETH_POOL).expect("moved again");
    assert!(second.complete, "the next pass reaches the reference");
    assert!(math::gap(weth_price(&chain).await, d("1396")).is_some_and(|gap| gap.abs() < d("0.0005")));
}

/// A pool whose every step is refused in one pass (each halving down to one
/// basis point reverts) is not moved and says so; the next pass tries it
/// again, and once the chain takes the swaps the pool is back at the
/// reference.
#[tokio::test]
async fn a_pool_that_failed_is_retried_on_the_next_pass() {
    let chain = mainnet_chain();
    // Eight refusals a pool (200 bps halved down to one), for both of chain
    // 1's pools.
    chain.state().failing_quotes = 16;
    let (lane, _feed) = mainnet_lane(&chain);
    lane.pass(NOW).await;
    assert!(math::gap(weth_price(&chain).await, d("1709.15")).is_some_and(|gap| gap.abs() < d("0.000001")), "nothing moved");
    let said = lane.status(NOW).await.pools.into_iter().find(|p| p.pool == WETH_POOL).and_then(|p| p.said);
    assert!(said.is_some_and(|said| said.contains("LS")), "the refusal is in the status");
    for _ in 0..3 {
        lane.pass(NOW).await;
    }
    assert!(math::gap(weth_price(&chain).await, d("1396")).is_some_and(|gap| gap.abs() < d("0.0005")), "retried until it moved");
}

/// The pod-start race: V does not answer the first reads of the pools'
/// facts. The pass says so and keeps nothing; the next pass reads them again
/// and keeps the pools.
#[tokio::test]
async fn the_chains_facts_are_read_again_after_a_startup_fault() {
    let world = World::new("59.70", "62.20");
    world.chain.state().failing_facts = 1;
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0, "nothing kept while the chain is unread");
    let status = world.arbitrageur.status(NOW).await;
    assert!(status.fault.is_none(), "read again by the status itself once the chain answers");
    world.arbitrageur.pass(NOW).await;
    assert!(at_reference(world.whype_gap("62.20").await), "kept once the facts are read");
}

/// The live 2026-12-06 17:00:14 trace: another swap takes USDC/WETH to the
/// reference between the quote and the arbitrageur's swap, whose limit is
/// then behind the price (`SPL`). The move is done, not a failure: no
/// halving, no fault in the status, nothing swapped back, and the pool
/// stays where the other swap left it.
#[tokio::test]
async fn a_pool_another_swap_took_to_the_target_is_done() {
    let chain = mainnet_chain();
    let at = math::sqrt_price_for(d("1396"), WETH_ORIENTATION).expect("a limit");
    chain.state().after_quote = Some(at);
    let (lane, _feed) = mainnet_lane(&chain);
    let moved = lane.step("WETH", None).await.expect("done, not refused");
    assert!(moved.complete && !moved.swapped && moved.steps == 0, "{moved:?}");
    assert_eq!(chain.state().swaps.iter().filter(|s| s.0 == WETH_POOL).count(), 0);
    assert_eq!(chain.sqrt_price(WETH_POOL).await.expect("slot0"), at);
    let said = lane.status(NOW).await.pools.into_iter().find(|p| p.pool == WETH_POOL).and_then(|p| p.said);
    assert!(said.is_none(), "no fault said: {said:?}");
}

/// Past the target too: another swap overshoots it (1,390 against 1,396)
/// mid-move. The next step is sized from where the pool reads, so it asks
/// for nothing beyond the target and swaps nothing back; the move is done.
#[tokio::test]
async fn no_step_asks_past_the_target() {
    let chain = mainnet_chain();
    let past = math::sqrt_price_for(d("1390"), WETH_ORIENTATION).expect("a limit");
    let (lane, _feed) = mainnet_lane(&chain);
    // One step of 2 % first; the other swap lands after the second quote.
    lane.step("WETH", Some(d("1675"))).await.expect("one step");
    chain.state().after_quote = Some(past);
    let moved = lane.step("WETH", Some(d("1396"))).await.expect("done");
    assert!(moved.complete, "{moved:?}");
    assert_eq!(chain.sqrt_price(WETH_POOL).await.expect("slot0"), past, "not swapped back toward 1,396");
}


/// Chain 1's stepping rows as the tracked table declares them.
fn tracked_chain_1_stepping() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/scenario.toml");
    let table = ScenarioTable::load(&path).expect("config/scenario.toml loads");
    let declared = &table.chain["1"].arbitrageur;
    format!("max_step_bps = {}\nmax_swaps_per_pass = {}", declared.max_step_bps, declared.max_swaps_per_pass)
}

/// Chain 1 alone, its pools inside their bands at ETH 1,396, and its keeper.
async fn settled_mainnet(table: &ScenarioTable) -> (Arc<FakeChain>, Arc<Prices>, Arbitrageurs) {
    let chain = mainnet_chain();
    let feed = venue("62.20", "0.998975");
    authority(&feed, ("1396", "85000", "62.20"), NOW);
    let lane = Arbitrageur::from_table(table, ("1", chain.clone() as Arc<dyn Chain>), feed.clone()).expect("chain 1");
    let arbitrageurs = Arbitrageurs::new(vec![Arc::new(lane)]).expect("one chain");
    for _ in 0..3 {
        arbitrageurs.pass(NOW).await;
    }
    for (chain_id, asset, state) in bands(&arbitrageurs, NOW).await {
        assert_eq!(state, "inside", "{asset} on chain {chain_id} before the gap");
    }
    (chain, feed, arbitrageurs)
}

fn eth_at(price: &str) -> Vec<NewPrice> {
    vec![NewPrice { venue: VENUE.into(), market: "ETH".into(), price: d(price) }]
}

/// A real market can gap 40 % in one move, and the lever must follow it:
/// with chain 1's tracked stepping (T mines one block in twelve seconds, so
/// each swap is a block), a -40 % ETH gap (1,396 -> 837.6) puts every chain-1
/// pool back inside its band in one pass - USDC/WETH at the new price,
/// WBTC/WETH at the new ratio (+67 %) - in a handful of swaps. At 2 % a swap
/// it needed 26 for USDC/WETH alone, past the 16 a pass sends, and the
/// scenario verb's call ran out of time half-applied (s11, 2026-12-08).
#[tokio::test]
async fn a_forty_percent_gap_lands_on_every_pool_in_one_pass() {
    let table = two_chain_table_with(&tracked_chain_1_stepping(), "1000000");
    let (chain, feed, arbitrageurs) = settled_mainnet(&table).await;
    let checked = arbitrageurs.check(&eth_at("837.6"), NOW).await;
    assert!(checked.ok, "the gap can be made whole: {checked:?}");
    assert!(checked.pools.iter().filter(|v| v.chain == "1").all(|v| v.state == "moves"), "both pools must trade: {checked:?}");
    let before = chain.swaps();
    let later = NOW + 1_000;
    authority(&feed, ("837.6", "85000", "62.20"), later);
    arbitrageurs.pass(later).await;
    for (chain_id, asset, state) in bands(&arbitrageurs, later).await {
        assert_eq!(state, "inside", "{asset} on chain {chain_id} one pass after the gap");
    }
    assert!(chain.swaps() - before <= 6, "a handful of swaps, not dozens: {}", chain.swaps() - before);
}

/// A gap the declared stock cannot cover is refused whole by the check, with
/// the pool and the reason, and nothing is sent: the scenario verb asks before
/// it moves any plane, so no plane moves.
#[tokio::test]
async fn a_gap_the_stock_cannot_cover_is_refused_before_any_swap() {
    let table = two_chain_table_with(&tracked_chain_1_stepping(), "1");
    let (chain, _feed, arbitrageurs) = settled_mainnet(&table).await;
    chain.give(WETH, 0, 18);
    let before = chain.swaps();
    let checked = arbitrageurs.check(&eth_at("837.6"), NOW).await;
    assert!(!checked.ok, "{checked:?}");
    let weth = checked.pools.iter().find(|v| v.pool == WETH_POOL).expect("the WETH pool's verdict");
    assert_eq!(weth.state, "refused");
    assert!(weth.reason.as_deref().is_some_and(|r| r.contains("declared stock gives")), "{weth:?}");
    assert_eq!(chain.swaps(), before, "the check sends nothing");
}

/// Law (the owner's decision, 2026-12-13): a step to a stated price, a
/// joint step and a hold are refused outside an open test run naming the
/// pool (403); a step to the venue's price is not; inside a run the hold is
/// taken and logged; the run's end releases the pool and logs the restore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_moves_away_from_its_venue_only_inside_a_run() {
    let world = World::new("61.932", "61.932");
    let lanes = Arc::new(Arbitrageurs::new(vec![Arc::new(world.arbitrageur)]).expect("one lane"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = crate::api::router(lanes.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let post = |path: &'static str, body: serde_json::Value| {
        let url = format!("{base}{path}");
        async move { reqwest::Client::new().post(url).json(&body).send().await.unwrap().status().as_u16() }
    };
    let hold = serde_json::json!({"pool": "WHYPE", "seconds": 60, "reason": "run"});
    assert_eq!(post("/control/arbitrage/hold", hold.clone()).await, 403);
    assert_eq!(post("/control/arbitrage/step", serde_json::json!({"pool": "WHYPE", "price": "50"})).await, 403);
    assert_eq!(post("/control/arbitrage/steps", serde_json::json!({"pools": [{"pool": "WHYPE", "price": "50"}]})).await, 403);
    assert_ne!(post("/control/arbitrage/step", serde_json::json!({"pool": "WHYPE"})).await, 403, "to the venue's price");
    let start = serde_json::json!({"id": "r1", "asset": "WHYPE", "names": ["WHYPE"], "moves": "PCT=-18 STEPS=2", "steps": 2, "by": "master", "deadline_secs": 600});
    assert_eq!(post("/control/run/start", start).await, 200);
    assert_eq!(post("/control/arbitrage/hold", hold).await, 200, "inside the run");
    assert_eq!(post("/control/run/end", serde_json::json!({"id": "r1"})).await, 200);
    assert!(lanes.runs.open_runs().is_empty());
    let events: Vec<String> = lanes
        .runs
        .log()
        .iter()
        .map(|entry| serde_json::to_value(entry).unwrap()["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(events, ["refused", "refused", "refused", "started", "moved", "ended"]);
}
