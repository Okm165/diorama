# Trading on the mirror's venue: the integrator's path

This is the document the venue's own refusal messages cite. The mirror is a
simulator that mirrors the real venue's `/info` and `/exchange` surface.

## What a consumer may rely on

Exactly what it would rely on in production: standard Ethereum JSON-RPC on
each fork (chain ids 900000001 and 900000999, so nothing signed here is
valid on a real chain), the real contracts at their real addresses,
Hyperliquid's `/info`, `/exchange` and `/ws`, Lighter's REST API, and
Circle's Iris v2 API, each in the real service's shapes. Where the mirror
differs from the real service, the difference is a bug here or a row of the
table below, never part of the contract. The controls (anvil cheatcodes, the
engines' `/admin`, the simulator's and the bridge's `/control`, and the
`make` verbs over them) are for tests: on their own ports, never reached by
a consumer's product code. This repository names no consumer, reads no
consumer's state, and justifies a choice by what the real chain, venue or
bridge does, never by a consumer's rules.

### Divergences from the real services

| Surface | Real | Here |
|---|---|---|
| Hyperliquid signatures | verified: the L1 action's phantom agent, a user-signed action's own struct; the signer is the account or its API wallet (refused: `User or API Wallet 0x… does not exist.`, <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/signing>) | the same, recovered and refused in the venue's words, while `verify_signatures` is on (the default); off, a keyless harness may name `user` in the envelope and nothing is verified |
| Hyperliquid `vaultAddress` | a sub-account or vault the signer's master controls | no sub-account or vault masters are modelled: with signatures verified, a `vaultAddress` other than the signer's own account is refused by name (the venue's own text is not published) |
| CoreWriter orders and vault transfers | delayed a few seconds; sends at once | applied in log order, at once |
| Hyperliquid fills | one per crossed level, at that level's price | one fill at the average price |
| Hyperliquid orders refused at placement | recorded: `orderStatus` (by oid or cloid) and `historicalOrders` answer the order under its `…Rejected` label, nothing filled (measured 2026-12-10: an IOC that did not match is one `iocCancelRejected` row, `sz` its `origSz`) | the same, from `/exchange` and CoreWriter, under `iocCancelRejected`, `tickRejected`, `minTradeNtlRejected`, `perpMarginRejected`, `reduceOnlyRejected`, `badAloPxRejected`, `badTriggerPxRejected`, `insufficientSpotBalanceRejected`, `oracleRejected` or `rejected`; never `marketOrderNoLiquidityRejected` (every order carries a limit) nor the open-interest-cap kinds; an IOC partly filled ends `canceled`, not measured on the venue |
| Hyperliquid `historicalOrders` for an order that filled at once | two rows under one oid: `filled` (`sz` 0.0) and `open` (`sz` its `origSz`), measured 2026-12-10 in a public `historicalOrders` (an HLP sub-vault, oid 631092412782, an IOC) | one row, the final status; a reader keying the history by oid meets no duplicate here. Known and not modelled (ruled 2026-12-10: no consumer reads `historicalOrders`) |
| Hyperliquid balances | the venue's units | decimal beyond them (a full-balance send may be dropped) |
| asset contexts | no `controlOwned`, `fundingOwned` | served while a scenario holds a price or funding |
| a perp dex's `sendAsset` to a system address | unconfirmed | refused |
| chain clocks | slot time; one block a slot | T's blocks are stamped with the wall clock as they are made (`/admin/time` offsets it), one per parent block; T's state trails the parent by its follow lag (about two blocks). V's are anvil's one-second blocks |
| `eth_getLogs` ranges | refused above the endpoint's range: rpc.hyperliquid.xyz/evm `to - from` over 1,000 (-32602 "query exceeds max block range 1000"; its docs say 50), and it rate-limits a range near 1,000 (-32005); Ethereum's depends on the provider | the same refusal, in reth's words, above the chain's `max_block_range` in `[chains]` (Ethereum 2,000, HyperEVM 1,000), over HTTP and WebSocket; no rate limit; a WebSocket batch with a refused call is answered in two frames |
| how far back a log, receipt or transaction is served (Ethereum) | the provider's: a full node's receipts reach some days back and a deeper query is refused ("pruned history unavailable") | T keeps a block's transactions, receipts and logs for 18,000 blocks (60 h); past that `eth_getLogs` answers nothing for the block and a receipt or transaction by hash answers null, with no error (anvil's `--transaction-block-keeper`; the pool keeper's swaps filled its memory). V keeps 100,000 of its one-second blocks (about 28 h) |
| `safe`, `finalized` | the chain's (HyperEVM: its head) | Ethereum: anvil's, 32 and 64 blocks back (the chain's are 33 and 65); HyperEVM: the head |
| block gas limit, base fee | the chain's | T: the parent's, block by block. V: HyperEVM's big-block limit read at the fork's pin, and the source head's base fee; the small-block lane is not modelled (a tx over the small-block limit lands in the next one-second block instead of waiting for a big block, and needs no opt-in) |
| a contract the mirror writes (Ethereum) | the chain's state, every user's | a key a mirror transaction writes is the mirror's own from then on; a declared total (Aave v3's USDC and WETH reserves: scaled supply and debt, virtual balance, cash; USDC's supply) follows the chain plus the mirror's own net change, and a per-account key of USDC, WETH, WBTC or the reserves' tokens is the mirror's for the account its transaction names (WETH's own supply, its ETH balance, and Permit2's signature nonces are not declarable and stay the mirror's after its write), so other users' supply and debt are the chain's; until the index re-anchoring lands, a reserve's indices, rates and last update stop following at the mirror's first write to it and grow between its writes at the rate its last write computed; its caps and parameters keep following. The mirror's own borrowing does not move a reserve's rate (it is the chain's); the engine warns when the mirror's share would move it more than 1 bp a year (from the reserve's own strategy: for USDC 0.24 % of the reserve below its kink, 0.01 % above). `/status` serves per contract the keys owned by declaration, the totals following, the keys of a contract owned whole (a pool the arbitrageur holds to its reference) or created by the mirror (no code at the chain), and the keys owned undeclared, the gaps |
| HyperEVM read precompiles | `0x801` to `0x80c` answer natively for any address | `0x801` (spot balance), `0x803` (withdrawable) and `0x810` (core user exists) are stub contracts answering for the accounts the simulator holds (zero or false for any other); `0x806` (mark price), `0x807` (oracle price), `0x809` (L1 block number) and `0x80a` to `0x80c` have no code and return nothing |
| chain-1 and chain-999 pools | real flow | the fork's state plus one arbitrageur per chain, keeping every pool `config/scenario.toml` names inside its own fee band of its venue's reference price (a pool quoted in another listed asset, WBTC/WETH, at the ratio of the two prices); a pool the table does not name is the fork's and does not follow |
| Timing between a chain and a venue | one moment: a chain's oracle and a venue's mark move together within seconds | two: the Ethereum fork applies its source 27-31 s behind it (about two blocks and the apply), the venue sims follow their real venues within seconds, so a chain-versus-venue gap lasts about 30 s longer here (its parts: "The Ethereum fork's lag", below the table). Measured 2026-12-10: mainnet's Aave ETH oracle (Chainlink's SVR feed) moved from 1,483.71 at block 26,600,118 (13:32:35Z), the fork at 13:33:02Z; the Hyperliquid sim had printed 1,469.00 since about 13:31Z, so the consumer saw the 1 % gap until 13:33:02 where mainnet showed it until 13:32:35. Known and not modelled (ruled 2026-12-10): a hold of the venue sims to the chains' applied time exists (`[venue] clock`, `diorama_market::moment`) and is off, no unit names a clock; holding the HyperEVM fork's follow too was judged a risk to the fork's correctness |
| chain-999 HIP-3 price feeds | none | `MirrorPriceFeed` prints (`print_sync`) |
| Iris message fields | `message`, `attestation`, `status`, `eventNonce`, `decodedMessage`, `cctpVersion`, `delayReason`, … | `message`, `attestation`, `status`, and the mirror's `burnLogIndex` |
| CCTP finality executed | 1000 for a fast burn Circle can serve (its fee and its allowance), else 2000 | the same rule (`threshold_executed`): 1000 for a burn asking <= 1000 from a Fast source whose `maxFee` covers the Fast fee and whose amount fits the global allowance, else 2000; waits in the fork's own blocks per Circle's table (Ethereum: Fast 2 confirmations, Standard 65; HyperEVM: Standard 1, no Fast). A Fast burn above the allowance is attested at finality: inferred, Circle's docs say only that Fast is then "unavailable". The allowance starts from the unit's figure and is settable (`POST /control/fast-allowance`, a mirror lever) |
| CCTP attester | Circle's | a devnet key in the real transmitter's attester set; verification real |
| Lighter signatures | Schnorr keys on mainnet (`ChangePubKey`, 8), ECDSA keys on testnet (`ChangeECDSAPubKey`, 54); each verified | both verified as Lighter verifies them (`21120`, `21504`, `20013`), held to lighter-go v1.0.14's outputs; `verify_signatures = false` turns verification off for a keyless harness |
| Lighter order checks | the market's minimums, the 5 % fat-finger band, a mark filter (`21734`), pre-liquidation (`21111`) | the minimums, the band and pre-liquidation; no mark filter (its threshold is not published) |
| Lighter `trades` | every fill of the exchange, its two owners named | each account's fills, the venue's shape and record types (`trade`, `liquidation`, `deleverage`, `market-settlement`); the other side of a fill against the book is account 0, the simulator's one maker; a liquidation names the liquidated account and the LLP; the entry quote and margin fraction before a fill are not served |
| Lighter, the rest | | `docs/market-core.md`, "What is not" |

#### The Ethereum fork's lag

What the Ethereum fork's ~30 s behind its source is made of, measured on 175
blocks the engine applied 2026-12-10 14:10-14:45Z (each source block's own
timestamp from the source, the engine's `parent diffs applied` line and its
`ms`):

| Part | Median | p90 | Max |
|---|---|---|---|
| Margin: the follow margin of two blocks (`follow_margin_blocks = 2`, `config/units/ethereum/unit.toml`), in source time from block n to block n + 2 | 24.0 s | 24.0 s | 24.0 s |
| Arrival: block n + 2 reaching the follow source, and the engine's 1 s poll | 2.6 s | 4.1 s | 6.8 s |
| Apply: the engine's own work on block n | 1.7 s | 3.7 s | 6.6 s |
| Total: from block n's timestamp to block n applied on the fork | 28.4 s | 31.4 s | 34.1 s |

The margin is the lag's bulk, and it is kept (ruled 2026-12-10): it lets the
top-up loop find the newest block's blob sidecars in the beacon, which a
margin of 0 did not (more than 15 s of retries on about every blob block), and
none of the 175 blocks logged a retry or a warning. Whether one block is
enough (about 12 s less) is unmeasured: the newest block's sidecars would be
needed about 14.6 s after its slot. A missed slot adds 12 s to the margin.

## Endpoints

- **`/info`** — every documented read: `meta`, `perpDexs`, `allMids`,
  `l2Book`, `clearinghouseState`, `openOrders`, `historicalOrders`,
  `orderStatus`, `userFills`(ByTime), `userFunding`, …
- **`/exchange`** — every documented action: `order` (Ioc/Alo/Gtc), `cancel`,
  `cancelByCloid`, `modify`, `batchModify`, `updateLeverage`,
  `updateIsolatedMargin`, `scheduleCancel`, transfers, `approveAgent`,
  `approveBuilderFee`.

Both are served on the venue service (NodePort in the deployment; the
Funnel host serves them externally too).

## Markets

The venue trades **every market the real venue lists**: the default perp
dex, every builder dex the `perpDexs` registry names, and the spot pairs.
A coin of an advertised dex resolves like any other; its book fetches on
demand. A listed coin with no depth answers the venue's own empty-levels
book shape — the unknown-coin 500 is reserved for coins nothing lists.

## Books

The served book is the venue's honest composition: live depth ⊖ the levels
your fills consumed ⊕ **every participant's resting orders** — including
yours (place a Gtc and read `l2Book` to see it). The venue caps the book at
20 levels per side, exactly as the real venue's API does; a taker larger
than visible depth fills the visible book and the remainder follows its TIF.

## Refusals you will meet (by design)

- "open-interest caps are not known yet" — the dex's cap list has not
  landed; retry after the venue's first poll cycle.
- "the market plane is warming up" — the plane has not loaded its first
  meta yet (boot); retry.
- Unified-account refusals ("Action disabled when unified account is
  active") — parity with the real venue's rules.

## Fee rule the docs must state

Taker 0.045% / maker 0.015% perp (spot 0.070% / 0.040%), charged per fill.
Spot makers are charged the fee **in the received token**. The same
constants apply to builder dexes unless the dex sets deployer fees.
