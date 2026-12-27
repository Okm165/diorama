# One market core, a thin adapter per venue

The mirror simulates two perp venues from one engine: Hyperliquid's
HyperCore (`crates/hyperliquid`) and Lighter (`crates/lighter`), peers in one
process (`crates/venues`, each started by its row's `protocol`). What differs between them is data and a thin adapter.
This note names the concepts the code is made of, gives each one owner,
draws the seam between the venue-agnostic core (`crates/market`) and a
venue's adapter, records the moves that got there, and says exactly what of
Lighter is simulated, what is not, and where Lighter's documentation is
silent.

## Where things live

| Crate | Holds | Does IO |
|---|---|---|
| `crates/market` (`diorama-market`) | the engine and every concept below | no: time is handed in, persistence is the adapter's `Saver`; a test holds its manifest to pure dependencies |
| `crates/hyperliquid` (`diorama-hyperliquid`) | Hyperliquid: its rules (`rules.rs`), its listing (`instruments.rs`), its live source (`feed/`), its API (`api/`, `wire.rs`, `render.rs`), its chain boundary (`bridge/`), its verbs over the engine (`sim/`); its start (`service.rs`: `open`, then `serve` over the process's price authority) | yes |
| `crates/follow` (`diorama-follow`) | the tape follower both venues share: the websocket session to the real venue (`session::Follower`: endpoints, deadlines, backoff), what one socket carries and the requests that bring it to what is wanted (`stream::Socket`), all spent from the upstream IP's meter; a venue supplies only its wire (`stream::Protocol`) | yes (the session) |
| `crates/venues` (`diorama-venues`) | the venue process, one pod per venue unit: its `[venue]` started by its protocol's adapter (`adapters.rs`, the one dispatch), and its control API (`control/`): the venue-neutral routes over the adapter's `VenueControl`, the venue's own routes merged in | no (its adapters do) |
| `crates/lighter` (`diorama-lighter`) | Lighter: its rules, listing, market, live source, API and Ethereum gateway | yes |

## The concepts, one owner each

| Concept | Owner | Is |
|---|---|---|
| `Rules` = `MarginSchedule`, `TransferRule`, `Ladder`, `FeeSchedule`, `OrderRules`, `FundingRule`, `Admission`, `NonceRule`, `pre_liquidation` | `market::rules` | a venue's rules as data: closed enums, one instance per venue |
| `Share`, `LegFigures` | `market::rules` | a fraction compared by cross-multiplication; a leg's equity, maintenance and close-out requirement |
| `Instrument`, `Registry`, `Fractions`, `Minimums`, `Isolation` | `market::instrument` | one market as the engine margins and trades it (scales, leverage table or fractions, fee rates, price decimals, the minimums of an order that may rest); one collateral scope's listing |
| `MaintenanceTier`, `LiquidationLeg`, `ZeroPriceLeg` | `market::margin` | the requirement of a notional, the liquidation price of a leg, the zero price of a close |
| `PricePlane`, `Overrides`, `Quote` | `market::plane` | one venue's followed values with the scenario's owned values on top |
| `Hold`, `Posture`, `Scope`, `JournalEntry` | `market::hold` | a held price's provenance |
| `VenueControl` | `market::control` | a venue as its own control API drives it: price holds on its book, probes, metrics, a deal, a reset |
| `Reference` | `market::reference` | a market's reference price read off a venue's plane (what the pool keeper holds pools and prints to) |
| `Meter`, `UpstreamLimits`, `Class` | `market::meter` | one upstream IP's budget from the venue's published limits (REST weight a minute; websocket connections, new connections a minute, subscriptions, client messages a minute); the follower may spend the whole REST minute, a relay only what the follower's reserve leaves |
| `Protocol`, `Socket`, `Op`, `Frame`, `Event`, `Follower` | `follow::{stream, session}` | a venue's websocket wire (implemented once per venue), the venue-independent socket and the session over it |
| `backfill_paid_rates` | `follow::funding` | the hours a sim was down across charged at the rate its venue paid (Hyperliquid's `fundingHistory`, Lighter's `fundings`), read back at its start into the plane (`PricePlane::put_paid_rates`, preferred by `funding_at`) before its tick charges them |
| `FollowMetrics` | `follow::metrics` | the follower's series, one set for both sims labelled by venue: `venue_follow_ws_up`, `_sessions_total`, `_disconnects_total`, `_streams`, the meter's `_rest_used`/`_rest_limit`/`_rest_overrun_total`/`_ws_connections`/`_ws_subscriptions` |
| `Cache`, `Read`, `Answer` | `follow::relay` | a read a sim has no tape for, relayed from the venue: one cache, the relays' share of the meter, a stale answer with its age, CloudFront's `X-Cache`/`Age` |
| `Served`, `session` | `follow::serve` | a venue's served websocket channels, and the one session loop both sims serve their clients on |
| `Interest`, `Lease`, `Refusals` | `follow::interest` | what a sim wants streamed, by demand: a market leased by a downstream subscription or touched by an order, a position or a read, for a grace after its last user; a refused stream's cooldown |
| `Market` | `market::market` | a venue's market as the engine reads it: its plane and its listing |
| `NonceRule`, `NonceBook`, `NonceRefusal` | `market::signer` | the replay rule a signer's nonces are held to (Hyperliquid's window of the 100 highest within two days back and one ahead; Lighter's sequence per API key from 0), one book per signer, refused in each venue's words |
| `AccountId`, `Scope` (collateral) | `market::id`, `market::scope` | an account whatever key its venue uses (`Evm`, `Index`); one clearinghouse of an account |
| `Sim`, `SimState`, `Account`, `Order`, … | `market::engine` | accounts, the matching lane, funding, the ladder, the tick |
| `Error`, `Refusal` | `market::error` | the core's faults, and a refusal's closed kind (reduce-only, margin, post-only, no liquidity, oracle band); each adapter maps them one to one, never by the reason's text |
| checked money, `Side`/`Direction`, decimal text, the neutral account view | `market::{money, side, text, view, mode}` | |

### Rules as data

`MarginSchedule::Tiered { maintenance }` is Hyperliquid's: an instrument's
leverage table, each tier's maintenance rate `maintenance / max leverage`
(½ for HL), the deduction keeping the requirement continuous.
`MarginSchedule::Fractions` is Lighter's: each instrument's own `Fractions`
(default and least initial, maintenance, close-out) as one flat tier. The
close-out requirement of a leg is the sum of its positions'
(`Σ S_i × mark_i × C_i`), carried in `LegFigures`; a tiered schedule has none
and a ladder that names one is refused by name. A market that lists its own
`price_decimals` is held to them (Hyperliquid's: five significant figures
and `6 − szDecimals` decimals), and a zero-price limit rounds to the tick on
the side that only improves the close. A market that lists its own fee
rates is charged them (`engine::order::perp_rates`).

`TransferRule::InitialOrNotional { notional }` is HL's (`max(initial, 10 % of
notional)` stays behind); `TransferRule::Initial` is the plain floor.

`OrderRules` is what the order lane refuses as the venue matches: a
`minimum` notional (a reduce-only order that closes its position exempt),
an `oracle_band`, and a `max_value` by the instrument's max leverage
(`MaxValue { tiers, limit_multiple }`); each `None` checks nothing. A venue
that judges an order at its API, before the transaction queues, names none
here and names its checks as `Admission` instead: `resting_minimums` (an
order that may rest carries at least its instrument's `Minimums`) and
`fat_finger` (a limit inside a band around the mark and the book's best
opposite price). The engine evaluates it (`engine::admission`, `Sim::admit`)
and the adapter answers its `BelowMinimum` and `FatFinger` refusals in the
venue's codes; Hyperliquid names `Admission::NONE`.

`FundingRule` is how funding is paid: the `interval_ms` between whole
payments. Both venues publish their hourly rate (Hyperliquid's
`activeAssetCtx` funding, Lighter's `market_stats` `current_funding_rate`),
each follower writes it into the plane, and the engine's one
[`crate::engine::funding`] lane charges a whole payment per interval
boundary crossed from it. `Rules.pre_liquidation` names
Lighter's `21111`: an account between its initial and maintenance
requirements may only trade so that no position grows and its account-value
to-maintenance ratio does not fall.

The `Ladder` is walked only below maintenance. Each rung names a level
(`Maintenance(share)`, `CloseOut`, `Zero`), an action and what an idle
action does (`Escalate` or `Defer` for `retry_after_ms`); the first crossed
rung whose action closes something ends the walk. The actions:

- `CancelAll`: the account's resting orders on the leg's scope.
- `BookClose { price: Market | ZeroPrice, partial, sequence: Together |
  OneByOne, fee: Notional(rate) | Improvement { cap, to } }`. `OneByOne`
  closes one position per pass, the largest maintenance requirement first;
  `Improvement` takes up to `cap` of the notional out of what the fill
  improved on the limit and pays it to `to`.
- `Backstop { vault, guard: TakesAll | InitialMargin }`. `InitialMargin`
  (`engine/takeover.rs`) takes positions in ascending unrealized pnl, each
  only while the vault's account value stays at or above its margin used;
  each changes hands at the mark, and the leg's equity follows once all are
  taken.
- `Adl { price: PreviousMark | ZeroPrice, rank }`: the opposite side,
  ranked by `rank` (`ProfitTimesLeverage`, Hyperliquid's
  `(mark/entry)·(notional/account value)`; or `LeverageThenPnl`, leverage
  first and unrealized pnl breaking ties), closed against the underwater
  account at the previous mark or at the underwater position's zero price.

| | Hyperliquid (`crates/hyperliquid/src/rules.rs`) | Lighter (`crates/lighter/src/rules.rs`) |
|---|---|---|
| margin | `Tiered { maintenance: 1/2 }` | `Fractions` (per market, from `orderBookDetails`) |
| transfer | `InitialOrNotional { 0.1 }` | `Initial` |
| ladder | below maintenance: `BookClose { Market, 20 % above $100k with a 30 s cooldown, Together, Notional(0) }`, escalate; below zero: `Adl { PreviousMark, ProfitTimesLeverage }`, defer; below ⅔ maintenance: `Backstop { HLP, TakesAll }`, defer; retry after 30 s | below close-out: `Backstop { LLP, InitialMargin }`, escalate, then `Adl { ZeroPrice, ProfitTimesLeverage }`, defer; below maintenance: `CancelAll`, escalate, then `BookClose { ZeroPrice, whole, OneByOne, Improvement { 1 %, LLP } }`, defer; retry after 30 s |
| fees | perp 4.5/1.5 bp, spot 7/4 bp, HIP-3 deployer scale, builder cap 10 bp | each market's own rates (`taker_fee`/`maker_fee`: 0 on all 254 perps, 2026-12-05); no spot, no deployer scale, no builder fee |
| orders | in the lane: $10 minimum, 80 % oracle band, $30M / $5M / $2M / $500k by max leverage (25×, 20×, 10×, below), 10× for a limit | none in the lane; at the API: the market's `min_base_amount` and `min_quote_amount` for an order that may rest (`21706`), the 5 % fat-finger band for a limit order (`21733`) |
| funding | the venue's published rate (`activeAssetCtx`) | the venue's published rate (`market_stats` `current_funding_rate`, percent an hour) |

## The seam

The core never does IO, never reads a clock it is not handed, never names a
venue. A venue's adapter supplies a `Rules` instance and implements two core
traits: `Market` (its plane and listing, read by the engine) and
`VenueControl` (how it names and holds an asset, its probes and its account
controls, read by its process's control API).
Around them it keeps its own live source, served API and chain boundary:

| | Hyperliquid | Lighter |
|---|---|---|
| `Market` | `feed::MarketFeed` | `market::LighterMarket` |
| `VenueControl` | `api::ApiState` | `venue::Venue` (deal and reset refused: its accounts hold only its gateway's deposits) |
| live source | `feed/{rest, ws, relay, l2, dex, candles}`: its wire (`ws::MarketStream`) on the shared follower (the `candle` streams sessions listen to ride the same socket), with a REST backfill, both spending the upstream meter | `stream.rs`: its wire (`stream::MarketStream`: `market_stats/all`, `order_book/{id}` by demand) on the shared follower; `follow.rs`: the REST listing and the reconciliation of a stale quote or book; both spending the upstream meter |
| served API | `/info`, `/exchange`, `/ws` (on the shared served session, `follow::serve`) | Lighter's REST paths and `/stream` (below; on the same session) |
| chain boundary | `bridge/`: HyperEVM (V) system addresses, CoreWriter, precompiles | `gateway.rs`: `ZkLighter` on the Ethereum fork (T) |

The plan named `Follow`, `Wire` and `Gateway` as traits. They were not
extracted: the two sources share nothing but the plane they write, the
routes are each venue's own, and the two chain boundaries have no common
operation. Each trait would have two implementations and no caller that
holds either generically.

Each venue is its own pod and its control API acts on its own book: a hold
moves that venue's mark, oracle or index, and book. A scenario that moves an
asset everywhere asks every venue's control API (`scripts/price.sh` fans an
asset-wide move out to each venue pod, and a venue that does not list the
asset answers 404); a perp-only move goes to the asset row's own venue. Each
venue resolves the row's canonical symbol or `dex:COIN` to its own book
(Lighter's `instrument_of` maps canonical names such as `XYZ100`, `GOLD` and
`OAI` or prefixed `xyz:GOLD` / `io:OAI` to its native `US100`, `XAU`, `OPENAI`
through the Lighter unit's `[venue.adapter] aliases` rows, and keeps any
native symbol it lists as precedence), so one asset-wide move holds Hyperliquid's
`xyz:GOLD` and Lighter's `XAU` together. A venue that does not list the
underlying answers 404. The pools and the prints follow the asset-wide hold of
the venue their row names (`GET /control/references` of that venue, which
resolves the same aliases while echoing the asked market).

## The moves

| # | Move | Commits |
|---|---|---|
| 1 | Rules as data | `0c7d436` |
| 2 | `crates/market`, the pure part | `e7cbd8e` |
| 3 | Instrument, `AccountId`, collateral `Scope` | `d44b46e`, `76cfbde` |
| 4 | The price plane and the `Market` trait | `18be915`, `f09a4fc` |
| 5 | A core error and a neutral account view | `cbff5f3`, `72eb494` |
| 6 | The engine moved into the core | `14ca799`, `6fe0a5f`, `159f415` |
| 7 | The rest of HL's values as data: the $10 minimum, the 80 % oracle band, the max order value by leverage (`OrderRules`) and the funding interval (`FundingRule`); 1,000 open orders, the activation fee and Core→EVM gas not done | in part (`OrderRules`, `FundingRule`) |
| 8 | Lighter | `e55769c` (fractions, close-out), `e0086fa` (its ladder), `098caaa` (fees, premium funding), `0ce0da9` (price authority), `8af84e0` (the venue), `1d0ae93` (the LLP) |

## Lighter

Sources: the docs (<https://docs.lighter.xyz>; `llms.txt` indexes them), the
OpenAPI document embedded in each API page, lighter-go's `txtypes`
(<https://github.com/elliottech/lighter-go/tree/main/types/txtypes>), the
contracts (<https://github.com/elliottech/lighter-contracts>), and live reads
of `mainnet.zklighter.elliot.ai` and Ethereum on 2026-12-05.

### What is simulated

- **Markets**: every perp Lighter lists (`orderBookDetails`), each margined
  by its own fractions (in 1/10 000: ETH 500 / 200 / 120 / 80 = 5 % default,
  2 % least initial, 1.2 % maintenance, 0.8 % close-out), traded at its size
  and price decimals, at its own fee rates. The marks and index prices are
  the venue's `market_stats`; the books are its `order_book` stream (the top
  `book_depth` levels a side), streamed for the unit's `markets` always and
  for any other market while an order, a position or a read needs it; a book
  the stream has not delivered is read once from `orderBookOrders`.
- **Margin figures**, Lighter's own and checked against a live account:
  `total_asset_value = collateral + Σ unrealized pnl`, initial and
  maintenance requirements `Σ position_value × fraction` at the mark (the
  initial fraction the position's `1 / leverage`), `available_balance =
  cross_asset_value − initial requirement`, floored at zero.
- **Liquidations**, the whole waterfall of Liquidations & LLP: below
  maintenance the account's orders are canceled, then its positions closed
  one by one by IOCs at their zero prices, the LLP taking up to 1 % out of
  the improvement; below close-out the LLP takes positions over in
  ascending unrealized pnl while it keeps its initial margin, and what it
  refuses is deleveraged at the zero price against the opposite side.
- **Funding**: the venue's own rate, `market_stats` `current_funding_rate`
  (its estimate of the payment at the hour, in percent an hour), paid as
  `−position × index × rate` at the boundary.
- **Transactions** through `sendTx`: `CreateOrder` (14) as limit or market
  (`Type` 0/1), IOC, GTT or post-only (`TimeInForce` 0/1/2), reduce-only,
  with a `ClientOrderIndex`; `CancelAllOrders` (16) immediate, for every
  market or one (`L2TxAttributes` 5); `Withdraw` (13), secure, USDC on the
  perps route; `ChangePubKey` (8), a 40-byte Schnorr key (an ECgFp5
  point's encoding, or the zero key to revoke: Lighter mainnet's scheme),
  and `ChangeECDSAPubKey` (54), a 33-byte compressed ECDSA key (a
  secp256k1 point, or the revoked key `0x02` and 32 zero bytes: testnet's),
  installed at an index. Each is admitted as Lighter admits it: the account
  exists (`21100`), `ExpiredAt` has not passed (`20011`), the nonce is the
  API key's next (`21104`, per account and key, from 0). Every type but the
  registration needs its key already registered at that index and not
  revoked (`21108`), and `apikeys` serves the keys an account has (each
  with its `key_type` and hex public key). With `verify_signatures` (on by
  default), each transaction's `Sig` is its key's signature of the
  transaction's 40-byte Poseidon2 hash at `chain_id` (`21120 invalid
  signature` otherwise, spending no nonce): a Schnorr key signs the hash
  over ECgFp5, 80 bytes `s ‖ e` (`crate::ecgfp5`, from poseidon_crypto
  v0.0.15); an ECDSA key signs it as an EIP-191 personal message, 64 bytes
  `r ‖ s`, low-s (80 with 16 zero bytes accepted, 65 refused). A
  registration is signed by the key it installs and its L1 message
  (Lighter's registration template, per scheme) by the account's owner
  (`21504 fail to l1 signature`); a revocation by the key it revokes, with
  no L1 signature. A transaction is known by its signed hash, 40 bytes as
  80 lowercase hex digits (`tx_hash`, `tx?by=hash`). The private reads
  (`accountActiveOrders`, `accountOrders`, `accountOrderFills`) take the
  `authorization` header's token, `{deadline}:{account}:{key}:{hex sig}`:
  an ECDSA key's personal signature of the text before the signature, a
  Schnorr key's signature of that text's Poseidon2 hash (`20013 invalid
  auth` when it is missing, malformed, expired, for another account, or
  not the registered key's). Sources: the ECDSA API keys guide
  (<https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys>)
  and lighter-go v1.0.14; the hashes and signatures are held to
  lighter-go's own outputs (`crates/lighter/fixtures/lighter-go.json`,
  `lighter-go-schnorr.json`). A `CreateOrder` is
  also held to Lighter's price checks at the API: an order that may rest
  (good-till-time, post-only) is at least the market's `min_base_amount`
  and `min_quote_amount` (`21706`), and a limit order's price is inside the
  fat-finger band, an ask at least `max(mark, best bid) × 0.95`, a bid at
  most `min(mark, best ask) × 1.05` (`21733`). Those refusals spend no
  nonce. An order is also held to pre-liquidation (`21111`): while the
  account's value sits between its initial and maintenance requirements, an
  order may only leave every position no larger and not lower the value to
  maintenance ratio, judged at the order's limit (a market order's worst
  price). The engine's lane makes none of Hyperliquid's order checks on a
  Lighter order (no $10 minimum, no oracle band, no max value by
  leverage). An admitted
  transaction executes at once: `tx` serves status 2 (executed) — a safe
  fact for the reader — and the nonce is spent. An order the engine refuses
  is the order's own `canceled-…` status, not a refused transaction.
- **Accounts** keyed by index with their L1 owner, created by a deposit.
- **Deposits and secure withdrawals** on the Ethereum fork, against
  Lighter's real `ZkLighter` proxy (below), and their **history**
  (`deposit/history`, `withdraw/history`), built from the account plane:
  each credit and each secure withdrawal writes its row into the engine's
  transfer ledger (`market::engine::transfers`, Hyperliquid's
  `userNonFundingLedgerUpdates` ledger), with its move; moves made before
  the history existed are backfilled once (a withdrawal from its
  transaction, a deposit from its L1 log).
- **Read-only tokens** (`ro:{account}:{single|all}:{expiry}:{hex}`): created,
  listed and revoked by an API key's token, kept in the venue's state, read
  (`read.*`) but never sign.
- **Scenarios**: crash, rally and price holds move Lighter's listed
  market with Hyperliquid's (the authority); the stall drill stops the
  Lighter source when its plane is stalled.

### What is not

- Read-only API tokens (`tokens_create`) are not served. Every
  transaction type not listed above is `21505 unsupported tx type`.
- Order types other than limit and market (stop-loss, take-profit, TWAP),
  scheduled cancel-all (`21501`), modify, cancel one order, grouped orders,
  leverage and margin-mode updates, isolated margin set by transaction,
  sub-accounts, transfers, fast withdrawals, spot markets, public pools,
  staking, RFQ, integrators, binary options. A GTT order rests until it is
  canceled or filled: its `OrderExpiry` is recorded, not enforced.
- The limit-order mark filter (`21734`; Lighter publishes no threshold) and
  `price_protection=false` (`sendTx` always checks the fat-finger band).
- Open-interest limits, the order quote limit, `force_reduce_only`, trading
  hours, and Lighter's volume quotas and speed bumps (an order executes at
  once).
- The LLP's own pool economics (shares, APY): it is an account with
  collateral, seeded once.
- Assets other than USDC: a deposit of another asset or to the spot route is
  logged and not credited; a withdrawal of one is `21137`.

### Where Lighter's docs are silent, and what the venue does

| Silent on | The venue |
|---|---|
| whether a taker is held to the market's minimums ("Minimums apply to maker orders") | an order that may rest (good-till-time, post-only) is; an IOC or market order is not |
| whether a market order's worst price is held to the fat-finger band (it "applies to new perps limit orders") | it is not |
| the order in which a partial liquidation closes positions ("a heuristic") | the largest maintenance requirement first, one landed close per pass; the next pass re-judges the leg |
| the price an LLP takeover happens at | the mark; the leg's equity moves to the LLP once every position is taken, and stays with the account while one is refused |
| how the LLP's initial margin is measured for its guard | its account value against its margin used, after the takeover |
| the ADL ranking ("by leverage and unrealized PnL") and whose zero price binds | Hyperliquid's ranking `(mark/entry)·(notional/account value)` at the current mark (`AdlRank::ProfitTimesLeverage`; `LeverageThenPnl` is the other reading of Lighter's words, one rules row away); both sides close at the underwater position's zero price; the counterparty's own zero price is not checked |
| the liquidation fee beyond "up to 1 %" | `min(market's liquidation_fee × notional, improvement over the zero price)`: each market's own field (253 of 254 perps list 1 %, MKR lists 0 % and pays 0) |
| the transaction hash | the signed hash, as lighter-go computes it: 40 bytes (the Poseidon2 hash of the transaction's fields, its attributes aggregated) as 80 lowercase hex digits without `0x` |
| the units of `queued_at`, `executed_at`, `committed_at`, `verified_at` | milliseconds; `verified_at` is always 0, as mainnet's (LIGHTER, 27 Dec 2026: 297 txs over 5.6 h, none set; a batch's verification is an L1 event, never this field); `transaction_time` is microseconds (documented) |
| the units of an order's `created_at`, `updated_at` | seconds, as its `timestamp` (documented) |
| the deposit and withdrawal history's `timestamp`, order, page and `id` | Unix seconds (the docs' example is 1640995200); newest first, 100 items a page; `cursor` opaque (base64 of the last item's `{index, timestamp}`), empty after the last page; `id` the row's number in the venue's transfer ledger, as decimal text; `amount` trimmed decimal text (the example `"0.1"`) |
| a deposit's history status, and a secure withdrawal's L1 hashes | a credited deposit is `completed` (the sim credits at its first pass after the block); a secure withdrawal's `l1_tx_hash` is empty (no L1 batch transaction pays it here), as are `l1_claim_tx_hash` and `l1_claim_amount` (claims are not indexed: the docs allow it for withdrawals "executed before claim indexing started") |
| what `l1_address` must be on `deposit/history` | the account's own owner; another is `20001` |
| the status of an IOC that filled in part | `canceled-not-enough-liquidity`, with its filled amounts |
| `realized_pnl`, `total_funding_paid_out` of a position | the market's realized pnl over the account's fills; the funding since the position opened, positive when paid |
| `liquidation_price` of a position that has none | `"0"` |
| `event_info` of a transaction | the venue's own JSON of what it did (the order's index, client index, status and filled amounts; the canceled count; the withdrawal) |
| the L1 batch interval (a secure withdrawal's wait) | the real venue's `withdrawalDelay`, read every minute and kept across restarts (`crate::delay`); a withdrawal waits the value in force when it is requested. Before the first read, the deployment's `withdrawal_delay_secs`, a value the venue served (1537 s on 2026-12-09) |
| which account the LLP is | mainnet's 281474976710654 ("Lighter Liquidity Provider (LLP)"; a market's `insurance_fund_account_index` is it or nil); account 1 is the insurance fund's operator |

### The served API

Lighter's paths on the section's `api` port, query parameters as Lighter's.
A missing or malformed parameter is `20001`; every refusal is HTTP 400 with
`{"code", "message"}` (`ResultCode`), the code and message from Lighter's
list. Decimals are text; USDC figures have six places, sizes and prices the
market's decimals.

| Endpoint | Answers |
|---|---|
| `GET /api/v1/orderBookDetails?market_id=` | `{code, order_book_details: [source document], spot_order_book_details: []}`: the source's own perp documents, a quoted market's `mark_price`/`index_price` the plane's (a held price included) |
| `GET /api/v1/orderBookOrders?market_id=&limit=` | `{code, total_asks, asks, total_bids, bids}`, each `SimpleOrder {order_index, order_id, owner_account_index, initial_base_amount, remaining_base_amount, price, order_expiry, transaction_time}`, one per level of the served book |
| `GET /api/v1/account?by=index\|l1_address&value=` | `DetailedAccounts {code, total, accounts: [DetailedAccount]}`: `code, account_type (0), account_trading_mode (0), index, l1_address (checksummed), cancel_all_time, total_order_count, total_isolated_order_count, pending_order_count, status (1), account_index, name, description, can_invite, referral_points_percentage, created_at, transaction_time, available_balance, collateral, total_asset_value, cross_asset_value, cross_initial_margin_requirement, cross_maintenance_margin_requirement, positions, assets, shares, pending_unlocks, approved_integrators, can_rfq, can_rfq_market_ids, metadata {color}, agent_enabled, bo_positions`. `positions: [{market_id, symbol, initial_margin_fraction (percent), open_order_count, pending_order_count, position_tied_order_count, sign (±1), position (unsigned), avg_entry_price, position_value, unrealized_pnl, realized_pnl, liquidation_price, total_funding_paid_out, margin_mode (0 cross), allocated_margin, margin_set_flag}]`; `assets`: the classic account's USDC row, all zero, `margin_mode: "disabled"` (as live classic accounts serve) |
| `GET /api/v1/accountsByL1Address?l1_address=` | `SubAccounts {code, l1_address, sub_accounts: [Account]}`, `Account` the identity fields above with `available_balance` and `collateral` |
| `GET /api/v1/accountActiveOrders?account_index=&market_id=` | `Orders {code, orders: [Order]}`, the resting orders |
| `GET /api/v1/accountOrders?account_index=&client_order_indexes=a,b` | `Orders`, the orders with those client order indexes (at most 20), resting or ended |
| `GET /api/v1/accountOrderFills?account_index=&market_id=&between_timestamps=s-e&limit=` | `OrderFills {code, market_id, fills: [{market_id, timestamp (ms), is_ask, base_amount, quote_amount, type: order\|deleverage, order_id, trade_id}]}`, newest first; ADL closes and LLP takeovers are `deleverage` |
| `GET /api/v1/tx?by=hash\|sequence_index&value=` | `EnrichedTx {code, hash, type, info (tx_info as sent), event_info, status (2), transaction_index, l1_address, account_index, nonce, expire_at, block_height, queued_at, executed_at, sequence_index, parent_hash, api_key_index, transaction_time, committed_at, verified_at}`; unknown: `21500` |
| `GET /api/v1/nextNonce?account_index=&api_key_index=` | `{code, nonce}` |
| `POST /api/v1/sendTx` (form `tx_type`, `tx_info`) | `{code, tx_hash, predicted_execution_time_ms}` |
| `GET /api/v1/withdrawalDelay` | `{seconds}`: the batch interval |
| `GET /api/v1/deposit/history?account_index=&l1_address=&cursor=&filter=` | `DepositHistory {code, deposits: [{id, amount, timestamp, status, l1_tx_hash, asset_id}], cursor}` (auth) |
| `GET /api/v1/withdraw/history?account_index=&cursor=&filter=` | `WithdrawHistory {code, withdraws: [{id, amount, timestamp, status (pending, then claimable), type (secure), l1_tx_hash, l2_tx_hash, l1_claim_tx_hash, l1_claim_amount, asset_id}], cursor}` (auth) |
| `GET /stream` (websocket) | `connected {session_id}`; `order_book/{id}` (the served book, then the changed levels, a removed one at size zero, `begin_nonce` the previous `nonce`), `market_stats/{id}` and `market_stats/all` (the venue's entries, the plane's mark, index and rate over them; then the changed markets), `trade/{id}` (the venue's tape: the last 50 trades and liquidations, then each new batch); `ping` → `pong`; `unsubscribed`; errors `30000 Invalid Json`, `30002 Not Subscribed to : …`, `30003 Already Subscribed to : …`, `30005 Invalid Channel[:  (marketId)]`, as measured on the venue 2026-12-11 |
| `GET /api/v1/tokens?account_index=`; `POST /api/v1/tokens/create`; `POST /api/v1/tokens/revoke` | `RespGetApiTokens {code, api_tokens: [ApiToken]}`; `RespPostApiToken {code, …ApiToken}`; `RespRevokeApiToken {code, token_id, revoked}`; `ApiToken {token_id, api_token, name, account_index, expiry, sub_account_access, revoked, scopes}` |
| `GET /` | `{status, network_id, timestamp}`: Lighter mainnet's status document (network 1, the clock in unix seconds) |

`Order` is `{order_index, client_order_index, order_id, client_order_id,
market_index, owner_account_index, initial_base_amount, price, nonce,
remaining_base_amount, is_ask, base_size, base_price, filled_base_amount,
filled_quote_amount, side (buy|sell), type (limit|market), time_in_force,
reduce_only, trigger_price, order_expiry, status, trigger_status (na),
trigger_time, parent_order_index, parent_order_id, to_trigger_order_id_0,
to_trigger_order_id_1, to_cancel_order_id_0, block_height, timestamp,
created_at, updated_at, transaction_time, integrator_fee_collector_index,
integrator_maker_fee, integrator_taker_fee, order_flags, order_version,
market_symbol, market_kind (perps)}`. `order_index` starts above every
client order index (`2^48`); `status` is `open`, `filled`, `canceled`,
`canceled-reduce-only`, `canceled-margin-not-allowed`, `canceled-post-only`
or `canceled-not-enough-liquidity`.

`tx_info` is lighter-go's JSON: `CreateOrder {AccountIndex, ApiKeyIndex,
MarketIndex, ClientOrderIndex, BaseAmount, Price, IsAsk, Type, TimeInForce,
ReduceOnly, TriggerPrice, OrderExpiry, ExpiredAt, Nonce, Sig}` (`BaseAmount`
and `Price` integers at the market's decimals); `CancelAllOrders
{AccountIndex, ApiKeyIndex, TimeInForce, Time, ExpiredAt, Nonce, Sig,
L2TxAttributes}`; `Withdraw {FromAccountIndex, ApiKeyIndex, AssetIndex (3),
RouteType (0), Amount (USDC units of 10⁻⁶; at least 1 USDC, `21116`; at most
the available balance and the collateral, `21117`), ExpiredAt, Nonce, Sig}`.
`Sig` and unknown fields are ignored.

### The Ethereum gateway

On the mirror's fork of Ethereum (T), against the `ZkLighter` proxy
`0x3B4D794a66304F130a4Db8F2551B0070dfCf5ca7`:

- `deposit(_to, 3, 0, amount)` (after approving USDC) runs the real
  contract, which gives a new address its account index and emits
  `Deposit(toAccountIndex, toAddress, assetIndex, routeType, baseAmount)`.
  The gateway credits that account `baseAmount × tickSize` (USDC: tick 1,
  6 decimals) once per log. It starts at the head it first sees: a deposit
  made before the venue first ran is not credited.
- A secure withdrawal is debited on the exchange at once and, once the
  venue's withdrawal delay in force when it was requested has passed, added to
  `pendingAssetBalances[3][account]` (storage slot 498 of the proxy; the
  layout checked on mainnet against `assetConfigs` at 496 and
  `coreMessaging` at 500), read back through `getPendingBalance`. The owner
  then calls `withdrawPendingBalance(owner, 3, amount)`, which pays from the
  proxy's real USDC.
- The fork applies mainnet's storage changes for a watch-list and replays
  no transactions, so the logs it holds are the mirror's own. The proxy must
  not be on T's watch-list unless the keys a deposit writes stay
  devnet-owned (the copy-on-write rule): mainnet assigns the same new
  account indexes to its own users.

### Running it

A venue unit with `protocol = "lighter"` (`config/units/lighter/unit.toml`,
its own pod): the shape every venue unit's `[venue]` has — `gateway` (the
chain its cash moves through, a `[chains]` row: `ethereum`),
`gateway_poll_interval_ms`, `verify_signatures`, the `source` (`rest`, `ws`: the
venue's `/stream`, `poll_interval_ms`, `timeout_secs`, `reserve_per_minute`,
`markets`: the books always kept streamed, `spot_markets`) — and its
`adapter` table: `chain_id`, `book_depth`, `zklighter`,
`withdrawal_delay_secs`, `llp_account_index`, `llp_collateral_usd`, and
`limits` (the venue's published per-IP limits: the meter's and the
enforcer's one source; required). The
venue's files live in its own `state_dir` (its claim, `lighter-state`): `lighter.json` (accounts,
nonces, transactions, orders, withdrawals, the credited deposit logs),
`lighter-sim.json` (the engine, with the gateway's cursor saved in the
same write) and `lighter-feed.json` (the owned prices and the journal),
the last two in the shape every venue shares
(`diorama_devnet::venue_store`). The `lighter` Service exposes it (the API on 8090, the control
API on 8091; ClusterIP), `lighter-nodeport` publishes the API on node port 31092
(the `venue` kind's template, as Hyperliquid's 31090), and the harness forwards
the API and control to the host on 31092 and 31093.

## What resisted

- The ADL ranking is a ladder parameter, and both venues use Hyperliquid's
  formula: Lighter publishes none.
- `dex:COIN` is still Hyperliquid's spelling of a collateral scope; Lighter
  has one scope, the default.
- Move 7: the rest of Hyperliquid's values are still code (1,000 open
  orders, the activation fee, Core→EVM gas, the significant-figure rule
  where a market lists no price decimals). Lighter lists its price decimals,
  so the last never reaches its orders.
