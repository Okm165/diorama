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

