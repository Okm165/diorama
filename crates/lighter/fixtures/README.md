`lighter-go.json`: golden vectors of Lighter's transaction signing, computed by
lighter-go itself (elliottech/lighter-go at
2d0bde55ac924128ed2e530c80ab8a48c1ac895b, v1.0.14, with poseidon_crypto
v0.0.15 and go-ethereum v1.15.6) on 6 Dec 2026 by `lighter-go/main.go`: the
Poseidon2 hashes (`HashToQuinticExtension`); a `ChangeECDSAPubKey` (its L1
message signed by the owner as `personal_sign`), a market `CreateOrder`, a
`CancelAllOrders` naming market 0 (an attribute), a `Withdraw` and a
revocation, each signed by lighter-go's ECDSA key manager at chain id 304
(Lighter's mainnet); and an auth token (`ConstructAuthToken`). The secrets
are throwaway test values written in the program. Made again, from an empty
directory holding `lighter-go/main.go` as `main.go`, with

    podman run --rm -v $PWD:/w:Z -w /w docker.io/library/golang:1.26 sh -c 'go mod init vectors &&
      go get github.com/elliottech/lighter-go@2d0bde55ac924128ed2e530c80ab8a48c1ac895b && go mod tidy && go run .'

which prints this file.

`lighter-go-schnorr.json`: the same for Lighter mainnet's Schnorr keys
(ECgFp5 over Poseidon2), computed by lighter-go v1.0.14 with poseidon_crypto
v0.0.15 on 6 Dec 2026 by `lighter-go-schnorr/main.go`: multiples of the
curve's generator encoded; signatures of three hashes by a fixed test key
(`SchnorrSignHashedMessage`, each verified before it is printed); a
`ChangePubKey` (its L1 message signed by the owner), a market `CreateOrder`,
a `CancelAllOrders` naming market 0 and a `Withdraw`, each signed by
lighter-go's Schnorr key manager at chain id 304; and an auth token
(`ConstructAuthToken`) with its text's Poseidon2 hash. A Schnorr signature
draws a random nonce, so the signatures differ on every run (each verifies);
everything else is the same. Made again from an empty directory holding
`lighter-go-schnorr/main.go` as `main.go`, with Go and

    go mod init vectors && go get github.com/elliottech/lighter-go@2d0bde55ac924128ed2e530c80ab8a48c1ac895b \
      && go mod tidy && go run .


`trades.json`: two rows of Lighter mainnet's public `GET /api/v1/trades`
(`https://mainnet.zklighter.elliot.ai/api/v1/trades?account_index=281474976710654&sort_by=timestamp&limit=2`,
with `&type=all` and `&type=liquidation`), recorded 2026-12-09T14:41:38Z:
one `trade` and one `liquidation`, both of the public LLP account, as the
venue answered them (`crate::trades` holds its rows to their shape). A zero
field is omitted, as the venue documents.

`order-book-details.json`: the rows of the seven perpetuals the venue unit
follows (ETH, BTC, SOL, HYPE, ZEC, XRP, DOGE) from Lighter mainnet's public
`GET /api/v1/orderBookDetails`, recorded 2026-12-09 (read about 15:50Z, the
document otherwise as served): their ids, decimals, minimums and margin
fractions are what the simulator serves and margins with
(`crate::listing`'s tests hold the followed list to it).

`mirror-order-book-details.json`: the rows of the 25 active HIP-3 mirror
perpetuals the venue unit follows (DALOC perpetual instruments 38..59, 73,
76 and 81; `crate::listing`'s tests hold the followed list to it). Their
rows are the venue's own `orderBookDetails` documents; EWY's row was read
2026-12-16 (`market_id` 166, `size_decimals` 4, `price_decimals` 2,
maintenance 3 %, minimum 0.0300 EWY).
