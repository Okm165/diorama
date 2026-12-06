// Golden vectors of Lighter's Schnorr signing (ECgFp5, Poseidon2), computed
// by lighter-go itself, for the mirror's verifier
// (crates/lighter/src/ecgfp5.rs, crates/lighter/src/signature.rs).
package main

import (
	"encoding/hex"
	"encoding/json"
	"math/big"
	"os"
	"time"

	"github.com/elliottech/lighter-go/signer"
	"github.com/elliottech/lighter-go/types"
	"github.com/elliottech/lighter-go/types/txtypes"
	curve "github.com/elliottech/poseidon_crypto/curve/ecgfp5"
	g "github.com/elliottech/poseidon_crypto/field/goldilocks"
	p2 "github.com/elliottech/poseidon_crypto/hash/poseidon2_goldilocks_plonky2"
	p2g "github.com/elliottech/poseidon_crypto/hash/poseidon2_goldilocks"
	schnorr "github.com/elliottech/poseidon_crypto/signature/schnorr"
	"github.com/ethereum/go-ethereum/accounts"
	"github.com/ethereum/go-ethereum/crypto"
)

// Test secrets only: an L1 owner key and a Schnorr API key, never funded.
const ownerSecret = "1111111111111111111111111111111111111111111111111111111111111111"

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

	type Multiple struct {
		Scalar  string `json:"scalar"`
		Encoded string `json:"encoded"`
	}
	var multiples []Multiple
	last := new(big.Int).Sub(curve.ORDER, big.NewInt(1))
	big1, _ := new(big.Int).SetString("123456789012345678901234567890123456789012345678901234567890", 10)
	for _, s := range []*big.Int{big.NewInt(0), big.NewInt(1), big.NewInt(2), big.NewInt(3), big.NewInt(255), big1, last} {
		k := curve.FromNonCanonicalBigInt(s)
		multiples = append(multiples, Multiple{Scalar: hex.EncodeToString(k.ToLittleEndianBytes()), Encoded: hex.EncodeToString(schnorr.SchnorrPkFromSk(k).ToLittleEndianBytes())})
	}
	out["multiples"] = multiples

	api := curve.FromNonCanonicalBigInt(new(big.Int).SetBytes([]byte("diorama schnorr test key, never funded")))
	km, err := signer.NewKeyManager(api.ToLittleEndianBytes())
	must(err)
	public := schnorr.SchnorrPkFromSk(api)
	out["api_public"] = hex.EncodeToString(public.ToLittleEndianBytes())

	type Signature struct {
		Hash string `json:"hash"`
		Sig  string `json:"sig"`
	}
	var sigs []Signature
	for _, in := range [][]uint64{{1, 2, 3}, {304, 14, 7}, {0}} {
		el := make([]g.GoldilocksField, len(in))
		for i, v := range in {
			el[i] = g.GoldilocksField(v)
		}
		h := p2.HashToQuinticExtension(el)
		s := schnorr.SchnorrSignHashedMessage(h, api)
		if !schnorr.IsSchnorrSignatureValid(public, h, s) {
			panic("invalid")
		}
		sigs = append(sigs, Signature{Hash: hex.EncodeToString(h.ToLittleEndianBytes()), Sig: hex.EncodeToString(s.ToBytes())})
	}
	out["signatures"] = sigs

	owner, err := crypto.HexToECDSA(ownerSecret)
	must(err)
	out["owner"] = crypto.PubkeyToAddress(owner.PublicKey).Hex()
	account, apiKey := int64(700), uint8(3)
	at := func(nonce int64) *types.TransactOpts {
		return &types.TransactOpts{FromAccountIndex: &account, ApiKeyIndex: &apiKey, ExpiredAt: 4102444800000, Nonce: &nonce}
	}
	var txs []Tx
	change, err := types.ConstructChangePubKeyTx(km, chain, &types.ChangePubKeyReq{}, at(0))
	must(err)
	l1, err := crypto.Sign(accounts.TextHash([]byte(change.GetL1SignatureBody())), owner)
	must(err)
	l1[64] += 27
	change.L1Sig = "0x" + hex.EncodeToString(l1)
	txs = append(txs, tx("change_pub_key", change, change.SignedHash))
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
	withdraw, err := types.ConstructWithdrawTx(km, chain, &types.WithdrawTxReq{AssetIndex: 3, RouteType: 0, Amount: 5_000_000}, at(3))
	must(err)
	txs = append(txs, tx("withdraw", withdraw, withdraw.SignedHash))
	out["transactions"] = txs

	token, err := types.ConstructAuthToken(km, time.Unix(4102444800, 0), &types.TransactOpts{FromAccountIndex: &account, ApiKeyIndex: &apiKey})
	must(err)
	text := "4102444800:700:3"
	el, err := g.ArrayFromCanonicalLittleEndianBytes([]byte(text))
	must(err)
	// ConstructAuthToken hashes the text with the gnark Poseidon2
	// package; it is the same permutation as the plonky2 one transactions use.
	out["auth_token"] = map[string]any{
		"token": token,
		"hash":  hex.EncodeToString(p2g.HashToQuinticExtension(el).ToLittleEndianBytes()),
	}

	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	must(enc.Encode(out))
}
