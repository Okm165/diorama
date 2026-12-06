// Golden vectors of Lighter's transaction signing, computed by lighter-go
// itself, for the mirror's verifier (crates/lighter/src/signature.rs).
package main

import (
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"time"

	"github.com/elliottech/lighter-go/signer"
	"github.com/elliottech/lighter-go/types"
	"github.com/elliottech/lighter-go/types/txtypes"
	g "github.com/elliottech/poseidon_crypto/field/goldilocks"
	p2 "github.com/elliottech/poseidon_crypto/hash/poseidon2_goldilocks_plonky2"
	"github.com/ethereum/go-ethereum/accounts"
	"github.com/ethereum/go-ethereum/crypto"
)

const P = uint64(0xffffffff00000001)

// Test secrets only: an L1 owner key and an API key, never funded anywhere.
const ownerSecret = "1111111111111111111111111111111111111111111111111111111111111111"
const apiSecret = "2222222222222222222222222222222222222222222222222222222222222222"

func must(err error) {
	if err != nil {
		panic(err)
	}
}

type Tx struct {
	Name       string `json:"name"`
	Type       uint8  `json:"tx_type"`
	Info       string `json:"tx_info"`
	SignedHash string `json:"signed_hash"`
}

func tx(name string, info txtypes.TxInfo, hash string) Tx {
	s, err := info.GetTxInfo()
	must(err)
	return Tx{Name: name, Type: info.GetTxType(), Info: s, SignedHash: hash}
}

func main() {
	out := map[string]any{}
	const chain = uint32(304)
	out["chain_id"] = chain

	type Hash struct {
		In  []string `json:"in"`
		Out string   `json:"out"`
	}
	var hashes []Hash
	for _, in := range [][]uint64{{}, {0}, {1, 2, 3, 4}, {0, 1, 2, 3, 4, 5, 6, 7, 8}, {P - 1, 1 << 63, 1<<32 - 1, 304, 14, 4102444800000, 700, 3, 0, 1<<48 - 1, 100, 275000, 1, 0, 9, 10, 11}} {
		el := make([]g.GoldilocksField, len(in))
		s := make([]string, len(in))
		for i, v := range in {
			el[i] = g.GoldilocksField(v)
			s[i] = fmt.Sprintf("%d", v)
		}
		hashes = append(hashes, Hash{In: s, Out: hex.EncodeToString(p2.HashToQuinticExtension(el).ToLittleEndianBytes())})
	}
	out["poseidon2"] = hashes

	km, err := signer.NewECDSAKeyManager(apiSecret)
	must(err)
	owner, err := crypto.HexToECDSA(ownerSecret)
	must(err)
	out["owner"] = crypto.PubkeyToAddress(owner.PublicKey).Hex()
	out["api_public"] = hex.EncodeToString(km.PubKeyBytes())

	account, apiKey := int64(700), uint8(3)
	at := func(nonce int64) *types.TransactOpts {
		return &types.TransactOpts{FromAccountIndex: &account, ApiKeyIndex: &apiKey, ExpiredAt: 4102444800000, Nonce: &nonce}
	}
	var txs []Tx

	change, err := types.ConstructChangeECDSAPubKeyTx(km, chain, &types.ChangeECDSAPubKeyReq{}, at(0))
	must(err)
	sig, err := crypto.Sign(accounts.TextHash([]byte(change.GetL1SignatureBody(chain))), owner)
	must(err)
	sig[64] += 27
	change.L1Sig = "0x" + hex.EncodeToString(sig)
	txs = append(txs, tx("change_ecdsa_pub_key", change, change.SignedHash))

	order, err := types.ConstructCreateOrderTx(km, chain, &types.CreateOrderTxReq{
		MarketIndex: 0, ClientOrderIndex: 42, BaseAmount: 10000, Price: 10100,
		IsAsk: 0, Type: txtypes.MarketOrder, TimeInForce: txtypes.ImmediateOrCancel, ReduceOnly: 0,
	}, at(1))
	must(err)
	txs = append(txs, tx("create_order", order, order.SignedHash))

	market := int64(0)
	cancelOpts := at(2)
	cancelOpts.TxAttributes = &types.L2TxAttributes{CancelAllMarketIndex: &market}
	cancel, err := types.ConstructL2CancelAllOrdersTx(km, chain, &types.CancelAllOrdersTxReq{TimeInForce: txtypes.ImmediateCancelAll}, cancelOpts)
	must(err)
	txs = append(txs, tx("cancel_all_orders_market_0", cancel, cancel.SignedHash))

	withdraw, err := types.ConstructWithdrawTx(km, chain, &types.WithdrawTxReq{AssetIndex: 3, RouteType: 0, Amount: 5_000_000_000_123}, at(3))
	must(err)
	txs = append(txs, tx("withdraw", withdraw, withdraw.SignedHash))

	var zero [33]byte
	zero[0] = 2
	revoke, err := types.ConstructChangeECDSAPubKeyTx(km, chain, &types.ChangeECDSAPubKeyReq{PubKey: &zero}, at(4))
	must(err)
	txs = append(txs, tx("revoke", revoke, revoke.SignedHash))
	out["transactions"] = txs

	token, err := types.ConstructAuthToken(km, time.Unix(4102444800, 0), &types.TransactOpts{FromAccountIndex: &account, ApiKeyIndex: &apiKey})
	must(err)
	out["auth_token"] = token

	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	must(enc.Encode(out))
}
