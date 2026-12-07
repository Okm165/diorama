# Architecture review: one market simulation, three venues

Measured 2026-12-06 on `port/herodotus-venue-parity` at `fbd4244`. The goal it
reviews against: one market-simulation codebase that simulates Hyperliquid,
Lighter and the Ethereum mirror at once, from common concepts; each venue's
specialisation configured as data so its markets behave as that venue's do;
CCTP between the chains in every direction; and a crisp boundary between
Diorama (a faithful simulator of the outside world, controlled only through
interfaces production also has) and its consumer (which must never depend on a
behaviour only the mirror has).

`docs/market-core.md` is the design this review measures; this page says
where the code stands against it, what is defined twice, and the order of the
remaining moves.

## 1. The map

Production code lines (non-blank, non-comment; `*_tests.rs` files and
`#[cfg(test)]` modules excluded) and all lines with tests, per crate:

| Crate | Production | With tests | Holds |
|---|---:|---:|---|
| `crates/venue` | 17,727 | 42,976 | Hyperliquid: rules (`hyperliquid.rs`), listing (`instruments.rs`), live source (`feed/`), API (`api/`, `wire.rs`, `render.rs`), HyperEVM boundary (`bridge/`), verbs over the engine (`sim/`), arbitrageur, the simulator process (`service.rs`), and the V-chain follower (`follow/`, `driver.rs`) |
| `crates/market` | 7,878 | 12,547 | the engine and the venue-neutral concepts (`docs/market-core.md`) |
| `crates/devnet` | 5,204 | 11,181 | the shared mirror machinery: journal, BAL, shadow, admin, store |
| `crates/cctp` | 4,664 | 8,467 | the CCTP V2 bridge: watcher, attester, Iris, relayer |
| `crates/mainnet` | 3,107 | 5,091 | the Ethereum mirror (T): source sync, apply, Chainlink feed bridge |
| `crates/config` | 2,876 | 5,896 | the layered TOML loader |
| `crates/anvil` | 2,799 | 5,842 | the typed RPC client and endpoint pool |
| `crates/lighter` | 2,522 | 4,072 | Lighter: rules, listing, market, follow, `sendTx`, REST API, ZkLighter gateway |
| `bins/diorama-ast-scope` | 1,655 | 2,053 | the AST fitness gate |

Test counts at `fbd4244` (`#[test]` and `#[tokio::test]` attributes): venue
485, cctp 58, market 37, lighter 24. Most of the engine's laws are still tested
in `crates/venue/src/sim/*_tests.rs` (order 2,762 lines, account 1,132,
transfer matrix 1,406, liquidation 838, waterfall 617): they were moved with
the engine but still build their markets from Hyperliquid's `MarketFeed`, so
the engine cannot be tested without the Hyperliquid adapter.

### Size census

`make ast-scope` passes (its budget counts a body without its documentation:
function ≤ 60 lines, depth ≤ 5). Read as code lines (brace-matched,
documentation and blank lines excluded), these production functions exceed 60:

| Code lines | Function |
|---:|---|
| 204 | `crates/market/src/engine/order.rs::Sim::place_spot` (allowed by name) |
| 106 | `crates/venue/src/api/ws.rs::admit` |
| 102 | `crates/venue/src/api/ws.rs::pushes` |
| 94 | `crates/market/src/engine/order.rs::Sim::settle_spot_makers` |
| 85 | `crates/venue/src/api/exchange.rs::user_action` |
| 83 | `crates/venue/src/feed/ws.rs::WsClient::session` |
| 80 | `crates/venue/src/bridge/mod.rs::Bridge::send_asset` |
| 80 | `crates/market/src/engine/account.rs::settle_spot_fill` |
| 76 | `crates/market/src/engine/funding.rs::accrue_dex` |
| 73 | `crates/market/src/engine/order.rs::Sim::place_with_builder` |
| 68 | `crates/venue/src/api/info.rs::info` |
| 61 | `crates/venue/src/api/ws.rs::session`, `crates/cctp/src/metrics.rs::render_counters` |

Files over 400 production lines: `market/engine/order.rs` 1,993,
`market/engine/account.rs` 1,390, `config/instance.rs` 1,312,
`anvil/client.rs` 1,491, `venue/api/info.rs` 1,137, `venue/api/ws.rs` 1,072,
`venue/feed/mod.rs` 1,062, `venue/bridge/mod.rs` 1,012, `venue/wire.rs` 1,011,
`market/engine/waterfall.rs` 842, `venue/api/control.rs` 812,
`cctp/service.rs` 727, `venue/api/exchange.rs` 685, `anvil/pool.rs` 657,
`cctp/watcher.rs` 634, `devnet/source.rs` 593, `venue/sim/transfer.rs` 587,
`venue/arbitrage/mod.rs` 583, `cctp/relayer.rs` 555, `venue/feed/ws.rs` 492,
`devnet/engine.rs` 478, `market/engine/mod.rs` 469, `market/plane.rs` 463,
`cctp/transfer.rs` 459, `venue/api/signing.rs` 447, `venue/service.rs` 446,
`devnet/admin.rs` 440, `cctp/control.rs` 439, `lighter/tx.rs` 438,
`config/endpoints.rs` 429, `market/engine/tick.rs` 413, `venue/feeds.rs` 412,
`devnet/bal.rs` 401. (`venue/api/parity.rs` and `liquidation_parity.rs` are
test files.)

The two largest engine files are large because the engine still carries
Hyperliquid's spot lane, builder fees, unified accounts and HIP-3 scopes
inline with the perp lane both venues use (§3).

## 2. Concepts defined twice

Each row is one concept with two homes, one in each adapter or one in an
adapter and one in the engine.

| Concept | Hyperliquid | Lighter | Finding |
|---|---|---|---|
| order refusal kind | the engine's `Error::BadRequest { reason }`, HL's own wording; `api/exchange.rs` finds the oracle band by `reason.contains("too far from oracle")` | `tx.rs::refusal_status` maps the same text to `canceled-reduce-only`, `-margin-not-allowed`, `-post-only`, `-not-enough-liquidity` by substring | **one concept read by parsing prose**: the engine knows the kind and throws it away; a reworded message silently changes Lighter's served status (resolved by move 1) |
| order admission before the lane | the lane's `OrderRules` (minimum, oracle band, max value) | `tx.rs::price_checks` (`min_base_amount`/`min_quote_amount` for an order that may rest) and `within_fat_finger` (5 % band against `min(mark, best ask)` / `max(mark, best bid)`) | the rule is data (a band, two per-market minimums) evaluated by adapter code; the minimums are listing fields the engine's `Instrument` does not carry (resolved by move 2) |
| order record | the engine's `RestingOrder` / `TerminalOrder` | `state::OrderRecord`: client index, type, nonce, expiry, created_at, **and** a fallback `status`, `filled_base`, `filled_quote` for an IOC the engine kept no terminal row for | half moved (`c312dc4`); the engine's direct take path records no terminal order, so Lighter keeps a second status for it |
| account existence | the engine's `SimState.activated` / `activation_owed` | `LighterState.accounts` (index → L1 owner, created_at) | two registries of "this account exists"; the engine's is HL's activation rule |
| replay rule (nonces) | the engine's `SimState.nonces`: the 100 highest per signer (`sim/hl.rs::use_nonce`) | `LighterState.nonces`: sequential per (account, API key) | one concept, two rules, one in the engine and one in an adapter; a closed `NonceRule` in `Rules` would hold both (resolved: `market::signer::NonceRule` and one `NonceBook` per signer) |
| delegated signer | `Account.agents` (approveAgent) in the engine | `LighterState.api_keys` | same concept, two shapes |
| chain-boundary cursor and dedupe | `SimState.bridge_cursor` (in the engine) | `LighterState.gateway_block`, `deposits` | the HL bridge's cursor sits inside the engine's state; Lighter's in its adapter (resolved: each boundary owns a `ChainCursor`, which the shared engine file writes in the engine's own write) |
| pending withdrawal | `bridge/` (withdraw3, Core→EVM) | `LighterState.withdrawals` with the batch interval | same lifecycle (debited, claimable after a delay, paid on L1), two models |
| transfer history | `SimState.transfer_ledger` holding HL's JSON `delta` | `LighterState.txs` | the engine stores a venue's wire JSON |
| engine persistence | `sim/mod.rs::load` | `venue.rs::Venue::load` | the same 15 lines: load `SimState`, wrap the store's fault as `Error::Venue`, `Sim::new` (resolved: `diorama_devnet::venue_store::open_engine`) |
| plane persistence | `feed/mod.rs::MarketFeed::{load, persist}` (two files) | `market.rs::LighterMarket::{load, persist}` (one file) | the same `Overrides` + journal, two layouts (resolved: `venue_store::PlaneFile`, one layout; HL's two files read once) |
| wall clock | `diorama_config::boot::now_ms`, re-exported as `crate::now_ms` | `lib.rs::now_ms`, its own body | one definition copied, three times with `anvil::pool::now_ms` (resolved by move 3) |
| self-advance loop | `service.rs::spawn_tick` | `service.rs::spawn_tick` | the same loop around `Sim::evaluate` |
| ADL ranking | HL's `(mark/entry)·(notional/account value)` | the same formula | not configurable: a `Ladder` names ADL's price but not its ranking (resolved: `Adl { price, rank }`) |

## 3. Engine logic in adapters, adapter logic in the engine

**In the adapters:**

- `crates/lighter/src/tx.rs`: the fat-finger band and the resting minimums
  (above); the refusal-status mapping by substring (both moved by moves 1
  and 2).
- `crates/venue/src/api/exchange.rs`: the oracle-band special case by
  substring (move 1).
- `crates/venue/src/sim/{transfer, fees}.rs`: HL's transfer rules (the
  activation fee, Core→EVM gas, `sendAsset` shapes) as code; they are HL's
  and belong to it, but as rules they are code, not data (move 7 of
  `docs/market-core.md`).

**Venue specifics in the engine** (`crates/market/src/engine`):

- the spot lane (`order.rs::place_spot`, `settle_spot_makers`,
  `account.rs::settle_spot_fill`), builder fees, unified accounts and the
  HIP-3 `dex:COIN` scopes: Hyperliquid's, carried by every engine;
- literals of Hyperliquid's: the spot minimum `Decimal::from(10)` in
  `place_spot` (the perp lane reads `OrderRules.minimum`), the 1,000
  open-order limit, the activation fee;
- wire spellings: `Tif::from_wire` (`"Ioc" | "Gtc" | "Alo"`) and
  `Tif::from_corewriter` (CoreWriter's byte), `TerminalStatus::MarginCanceled`
  serialised as HL's `marginCanceled`;
- the chain boundary's cursor (`SimState.bridge_cursor`) and HL's transfer
  ledger rows.

## 4. The boundary with the consumer

Diorama's contract is `docs/INTEGRATION.md`: a consumer relies on the real
services' interfaces only, and every divergence is a row of its table. Three
divergences are the ones a consumer is most likely to come to depend on
without noticing, and each can only be proven harmless on the real endpoint:

1. **Signatures are never verified**, on Hyperliquid's `/exchange` or on
   Lighter's `sendTx`. A consumer whose signing is wrong passes on the mirror
   and fails on the venue. Lighter's key registry is enforced (`21108`), its
   signature is not.
2. **Hyperliquid fills are one fill at the average price**; the real venue
   reports one per crossed level.
3. **CCTP executes every burn at finality 2000** after the configured delay;
   a fast burn is not fast here.

The controls (`/control`, `/admin`, anvil cheatcodes) are on their own ports
and never reached by product code; nothing in the tracked tree names a
consumer (`3bd2cde`).

## 5. The target layering

```
 wire adapters   HL /info /exchange /ws (venue/api, wire.rs)   Lighter REST + sendTx (lighter/api, tx.rs)
                 decode a request, encode an answer, map a closed refusal to the venue's code; nothing else
 venue rules     HL Rules (venue/hyperliquid.rs)               Lighter Rules (lighter/rules.rs)
                 data only: margin schedule, transfer floor, ladder, fees, order and admission rules,
                 funding rule, replay rule; one instance per venue
 engine          book, matching, margin, funding, liquidation, ledger, refusals   (crates/market)
                 pure: no IO, no clock it is not handed, no venue named, no wire spelling
 chain boundary  HyperEVM ↔ HyperCore (venue/bridge)  Ethereum ↔ Lighter (lighter/gateway)  Ethereum ↔ HyperEVM (cctp)
                 a deposit credits through the engine's verbs; a withdrawal is a pending movement paid on chain
```

A venue is: one `Rules` value, one listing reader, one live source, one wire
adapter and one chain boundary. Each venue is its own pod (`crates/venues`,
one venue unit per process, since the restructure), serving its own control
API; a scenario moves an asset on every venue by asking each one.

## 6. The moves, in order

| # | Move | State |
|---|---|---|
| 1 | Order refusals as a closed kind the engine names (`Refusal`); both adapters map the kind, none parses text | done, `848e1c4` |
| 2 | Lighter's API admission (fat-finger band, resting minimums) as rule data the engine evaluates (`Rules.admission`, `engine::admission`); the minimums as `Instrument` fields from the listing | done, `8855326` |
| 3 | One wall clock (`diorama_anvil::now_ms`, re-exported by config and Lighter) | done, `0f2e09b` |
| 4 | The cross-venue law: one process, one price authority, the same account concept on both venues; the CCTP round trip Ethereum → HyperEVM → Ethereum | done, `fcac2b3`, `a428cba` |
| 5 | The engine's direct take path records a terminal order (with its refusal kind), so Lighter's `OrderRecord` keeps static fields only; it changes Hyperliquid's served `orderStatus` for an IOC, so it needs a parity reading of the real venue first | remains |
| 6 | One engine store helper and one plane store, used by both venues | done |
| 7 | A closed `NonceRule` and one delegated-signer concept in `Rules`/the engine; the chain cursor out of `SimState` | the cursor done; the rest next |
| 8 | The spot lane, builder fees, unified accounts out of the perp engine into a module only Hyperliquid's rules switch on; `Tif` wire spellings into the HL adapter | remains |
| 9 | The engine's tests over the engine's own fixture (`market::engine::fixture`), not HL's `MarketFeed` | remains |
| 10 | The ADL ranking as a ladder parameter | done |
| 11 | Move 7 of `docs/market-core.md`: HL's remaining values as data | remains |

One engine instance hosting both venues (rules per collateral scope instead
of per `Sim`) is not on this list: the venues share no account (an HL account
is an EVM address, a Lighter account an index owned by one), so two engines of
one type, each in its own pod, give the same laws with less coupling. It becomes worth doing only if a cross-venue margin rule (one
collateral pool across venues) is ever simulated, which neither venue has.

## 7. After the moves

`cargo test --workspace`: 854 passed, 0 failed, 1 ignored (850 before the
moves; the four new laws are the refusal statuses, the admission, the
cross-venue trader and the CCTP round trip). `make lint`: clean.
