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
| Hyperliquid balances | the venue's units | decimal beyond them (a full-balance send may be dropped) |
| asset contexts | no `controlOwned`, `fundingOwned` | served while a scenario holds a price or funding |
| a perp dex's `sendAsset` to a system address | unconfirmed | refused |
| chain clocks | slot time | T trails the parent by about two blocks; `/admin/time` offsets |
| `safe`, `finalized` | the chain's | anvil's: 32 and 64 blocks back (on V, about 32 s where HyperEVM is one block) |
| chain-1 and chain-999 pools | real flow | the fork's state plus one arbitrageur per chain, keeping every pool `config/scenario.toml` names inside its own fee band of its venue's reference price (a pool quoted in another listed asset, WBTC/WETH, at the ratio of the two prices); a pool the table does not name is the fork's and does not follow |
| chain-999 HIP-3 price feeds | none | `MirrorPriceFeed` prints (`print_sync`) |
| Iris message fields | `message`, `attestation`, `status`, `eventNonce`, `decodedMessage`, `cctpVersion`, `delayReason`, … | `message`, `attestation`, `status`, and the mirror's `burnLogIndex` |
| CCTP finality executed | 1000 for a fast burn Circle can serve (its fee and its allowance), else 2000 | 2000 for every burn, after `finality_delay_secs`: a fast burn pays the standard fee |
| CCTP attester | Circle's | a devnet key in the real transmitter's attester set; verification real |
| Lighter signatures | Schnorr keys on mainnet (`ChangePubKey`, 8), ECDSA keys on testnet (`ChangeECDSAPubKey`, 54); each verified | both verified as Lighter verifies them (`21120`, `21504`, `20013`), held to lighter-go v1.0.14's outputs; `verify_signatures = false` turns verification off for a keyless harness |
| Lighter order checks | the market's minimums, the 5 % fat-finger band, a mark filter (`21734`), pre-liquidation (`21111`) | the minimums, the band and pre-liquidation; no mark filter (its threshold is not published) |
| Lighter, the rest | | `docs/market-core.md`, "What is not" |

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
