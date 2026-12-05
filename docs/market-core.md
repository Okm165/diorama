# One market core, a thin adapter per venue

The mirror simulates one perp venue today, Hyperliquid's HyperCore
(`crates/venue`). The owner wants Lighter beside it on the same mirror, from
the same code. This note names the concepts that code is made of, gives each
one owner, draws the seam between the venue-agnostic core and a venue's
adapter, and orders the moves that get there without changing what the
mirror serves.

## What is venue-agnostic and what is Hyperliquid's

Read from `crates/venue/src` (55k lines):

| Today | What it is | Belongs to |
|---|---|---|
| `sim/account.rs` | accounts, positions, the per-dex ledgers, the margin math, the liquidation price | core (its served shapes are HL's wire) |
| `sim/order.rs`, `sim/validate.rs` | the matching lane: the walk of the served book plus resting orders, resting, triggers, cancels; order refusals | core (the refusal strings and limits are HL's) |
| `sim/funding.rs` | one payment per boundary crossed, oracle-priced, all-or-nothing per dex | core |
| `sim/waterfall.rs` | the liquidation ladder walked per (account, dex) and per isolated leg | core |
| `sim/fees.rs`, `sim/transfer.rs` | activation fee, Core→EVM gas, the ledger rows; moves between wallets | HL (gateway economics) over a core ledger |
| `sim/tick.rs`, `sim/ledger.rs`, `sim/seed.rs` | the 1 Hz automaton; fills and funding history; the control patch | core; `seed` is HL's clearinghouse shape |
| `feed/mod.rs` (overrides, consumptions), `feed/hold.rs` | the price plane: live cache plus scenario-owned prices, books and funding | core |
| `feed/{rest, ws, relay, l2, dex, budget}.rs` | following live Hyperliquid market data | HL adapter (Follow) |
| `api/`, `wire.rs` | HL's `/info`, `/exchange`, websocket shapes | HL adapter (Wire) |
| `bridge/` | HyperEVM ↔ HyperCore: CoreWriter, precompiles, system addresses | HL adapter (Gateway) |

## The concepts, one owner each

| Concept | Owner | Is |
|---|---|---|
| `Rules` = `MarginSchedule`, `TransferRule`, `Ladder`, `FeeSchedule` | `market::rules` | a venue's rules as data: closed enums, one instance per venue |
| `Share` | `market::rules` | a fraction compared by cross-multiplication, never divided |
| `MaintenanceTier`, `LiquidationLeg`, `ZeroPriceLeg` | `market::margin` | the requirement of a notional, the price at which a leg meets it, the zero price of a liquidation close |
| checked money arithmetic | `market::money` | `add`/`sub`/`mul`/`div`: overflow and zero division are named faults, never panics |
| `Side`, `Direction` | `market::side` | the side an order takes, the direction a position holds |
| `Hold`, `Posture`, `Scope`, `JournalEntry` | `market::hold` | a held price's provenance in the price plane (time handed in) |
| Instrument (designed) | `market` | id, collateral token, size and price scales, margin parameters (HL: its leverage table; Lighter: its three fractions) |
| PricePlane (designed) | `market` | marks, oracles, books, funding: the followed values under scenario overrides and holds |
| Book walk (designed move) | `market` | the merged walk of the served book and resting orders, with per-level consumption |
| Ledger, Engine (designed move) | `market` | accounts by id, collateral scopes, positions; `place`/`cancel`/`tick`/`credit`/`debit` → events |
| `Follow`, `Wire`, `Gateway` (designed) | traits in `market`, one implementation per venue crate | the live source, the served API, the chain boundary |

### Rules as data

`MarginSchedule::Tiered { maintenance }` is Hyperliquid's: an instrument's
leverage table, each tier's maintenance rate `maintenance / max leverage`
(½ for HL), the deduction keeping the requirement continuous.
`MarginSchedule::Fractions { initial, maintenance, close_out }` is Lighter's:
three fractions of notional, one flat tier; the close-out fraction defines
the ladder's `CloseOut` level. (Lighter's fractions are per market; until the
Instrument move carries them, `Fractions` holds one set for the venue.)

`TransferRule::InitialOrNotional { notional }` is HL's (what stays behind is
`max(initial, 10 % of notional)`); `TransferRule::Initial` is the plain
initial-margin floor.

The `Ladder` is walked only below maintenance (both venues' first threshold;
Lighter's pre-liquidation band between initial and maintenance is the order
lane's margin check, which both already share, not a rung). Each rung names a
level (`Maintenance(share)`, `CloseOut`, `Zero`), an action (`CancelAll`,
`BookClose { price: Market | ZeroPrice, partial, fee }`, `Backstop { vault }`,
`Adl`) and what an idle action does: `Escalate` to the next rung or `Defer`
the leg for `retry_after_ms`. The first crossed rung whose action closes
something ends the walk.

| | Hyperliquid (`crates/venue/src/hyperliquid.rs`) | Lighter (shape, test-only) |
|---|---|---|
| margin | `Tiered { maintenance: 1/2 }` | `Fractions { 2 %, 1.2 %, 0.8 % }` |
| transfer | `InitialOrNotional { 0.1 }` | `Initial` |
| ladder | below maintenance: `BookClose { Market, partial 20 % above $100k with 30 s cooldown, fee 0 }`, escalate; below zero: `Adl`, defer; below ⅔ maintenance: `Backstop { HLP }`, defer; retry after 30 s | below close-out: `Backstop { LLP }`, escalate; below zero: `Adl`, defer; below maintenance: `CancelAll`, escalate, then `BookClose { ZeroPrice, whole, fee }`, defer |
| fees | perp 4.5/1.5 bp, spot 7/4 bp, HIP-3 deployer scale (`1+s` below 1, `2s` above, growth mode ×0.1), builder cap 10 bp | flat, no deployer scale, no builder fee |

The zero price is Lighter's own: `mark·(1 ∓ Mᵢ·AV/MMR)`, `Mᵢ` the position's
maintenance over its notional (docs.lighter.xyz, Liquidations & LLP).

## The seam

The core never does IO, never reads a clock it is not handed, never names a
venue. An adapter is three trait implementations plus a `Rules` instance:

- `Follow`: the live source. Writes followed values into the PricePlane
  (HL: `feed/{rest, ws, relay, l2, dex}`; Lighter: its REST/WS order books
  and `orderBookDetails` for instruments).
- `Wire`: the served API. Renders core state in the venue's shapes and
  decodes the venue's actions into core calls (HL: `api/`, `wire.rs`; the
  served-only rules such as the unified hold carry and the nine-digit text
  live here).
- `Gateway`: the chain boundary over anvil. Credits and debits collateral
  from chain events and answers the chain's reads (HL: `bridge/`, CoreWriter,
  precompiles; Lighter: its L1 contracts on the Ethereum fork).

## The order of moves

1. **Rules as data** (done, `0c7d436`): the four schedules above are closed types the
   sim reads from `Sim::rules`; Hyperliquid's values are one instance; a
   Lighter-shaped instance runs through the same code in the tests.
2. **`crates/market`, the pure part** (done): the rules, checked
   arithmetic, the margin, liquidation-price and zero-price math, the
   side/direction vocabulary and the hold provenance live in a crate with no
   IO, no clock and no HL vocabulary (a test holds its manifest to pure
   dependencies); `crates/venue` depends on it and keeps the old paths as
   re-exports, its own error taking the core's one to one.
3. **Instrument**: a neutral instrument registry the account math reads
   (margin parameters, scales, collateral), filled from HL's `meta` by the
   adapter; Lighter's per-market fractions arrive here.
4. **PricePlane**: split `MarketFeed` into the core's plane (overrides,
   consumptions, holds, the funding history; a read trait the account math
   takes) and HL's `Follow` (REST client, relay leases, the watch channel).
5. **A core error and a neutral account view**: `sim` stops producing
   `wire::ClearinghouseState`; the HL rendering (and its served-only carries)
   moves to `Wire`. Persistence (`diorama_devnet::store`, `Shared`) stays in
   the adapter.
6. **The engine**: `account`, `order`, `validate`, `funding`, `waterfall`,
   `tick`, `ledger` move into `market` keyed by an account id, emitting
   events; `crates/venue` keeps `Sim` as the HL adapter's shell.
7. **The rest of HL's values as data**: order rules ($10 minimum, 80 % oracle
   band, the max order value by leverage, 5 significant figures, 6/8 price
   decimals, 1,000 open orders, default leverage 20×), the funding interval,
   the activation fee and Core→EVM gas.
8. **`venue-lighter`**: `Follow`, `Wire`, `Gateway` and its `Rules`.

## What resisted

- The ADL ranking is HL's (`(mark/entry)·(notional/account value)` at the
  previous mark); Lighter ranks by leverage and pnl and matches at zero
  prices. It is engine code, not yet a rule.
- Lighter's full liquidation takes over positions in ascending pnl only while
  the LLP stays above its initial margin; HL's vault takes everything. The
  backstop's own health is not modelled.
- Lighter's liquidation fee is charged only on the improvement over the zero
  price (up to 1 %); `BookClose::fee` is a flat rate of the close's notional.
- `dex_of_coin` (`"dex:COIN"`) is HL's naming of a clearinghouse; the core's
  collateral scope is still spelled as an HL dex.
- The account math returns HL wire types and margins a unified account the
  way HL does; both wait for move 5.
