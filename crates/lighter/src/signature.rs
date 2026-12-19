//! What a Lighter API key signs and how the venue checks it, as lighter-go
//! (v1.0.14) signs and Lighter's ECDSA API keys guide
//! (<https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys>)
//! describes:
//!
//! - a transaction's hash is Poseidon2 ([`crate::poseidon`]) over its fields
//!   as field elements, chain id and type first, aggregated with its
//!   `L2TxAttributes` when it carries any;
//! - an ECDSA key (`key_type` 1, 33 bytes compressed) signs that 40-byte
//!   hash as an EIP-191 personal message, `keccak256("\x19Ethereum Signed
//!   Message:\n40" ‖ hash)`, and sends `r ‖ s`, 64 bytes, low-s (80 bytes
//!   whose last 16 are zero are accepted; 65 are refused);
//! - a Schnorr key (`key_type` 0, 40 bytes: an ECgFp5 point's encoding; the
//!   scheme Lighter mainnet requires) signs the hash itself, 80 bytes `s ‖ e`
//!   ([`crate::ecgfp5`]);
//! - a key registration (`ChangePubKey` for a Schnorr key, type 8;
//!   `ChangeECDSAPubKey`, type 54) is signed by the key it installs and also
//!   carries the owner's L1 signature of Lighter's registration message,
//!   recovered to the account's L1 address; a revocation (the scheme's zero
//!   key) is signed by the key it revokes, with no L1 signature;
//! - a private read carries `authorization: {deadline}:{account}:{key}:{sig}`,
//!   `sig` in hex without `0x`: an ECDSA key's personal signature of the text
//!   before it, a Schnorr key's signature of that text's Poseidon2 hash (its
//!   bytes as little-endian eight-byte elements, the last zero-padded);
//! - a transaction is known by its signed hash, 40 bytes in lowercase hex.
//!
//! The refusals are Lighter's: `21120 invalid signature`, `21504 fail to l1
//! signature`, `20013 invalid auth: …` ([`crate::error`]).
use crate::error::{Error, Result, FAIL_TO_L1_SIGNATURE, INVALID_AUTH, INVALID_SIGNATURE};
use crate::poseidon::{elements, hash_to_quintic};
use crate::tx::ChangePubKey;
use crate::tx::{CancelAllOrders, ChangeEcdsaPubKey, CreateOrder, Withdraw};
use alloy_primitives::{keccak256, Address};
use base64::Engine as _;
use k256::ecdsa::signature::hazmat::PrehashVerifier as _;
use std::collections::BTreeMap;

/// `TxTypeL2Withdraw`, `TxTypeL2CreateOrder`, `TxTypeL2CancelAllOrders`,
/// `TxTypeL2ChangeECDSAPubKey`: the type element each hash starts with.
const WITHDRAW: u64 = 13;
const CREATE_ORDER: u64 = 14;
const CANCEL_ALL_ORDERS: u64 = 16;
const CHANGE_ECDSA_PUB_KEY: u64 = 54;
/// `TxTypeL2ChangePubKey`: a Schnorr key's registration.
const CHANGE_PUB_KEY: u64 = 8;

/// An ECDSA signature's length (`r ‖ s`), and the Schnorr-length form a
/// client may pad it to.
const ECDSA_SIGNATURE: usize = 64;
const PADDED_SIGNATURE: usize = 80;

/// An API key registered at an account, by its scheme (Lighter's
/// `key_type`). Closed: Lighter has these two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKey {
    /// secp256k1, 33 bytes compressed (`key_type` 1).
    Ecdsa([u8; 33]),
    /// ECgFp5 Schnorr, 40 bytes (`key_type` 0).
    Schnorr([u8; 40]),
}

/// Why a signature does not verify (each is Lighter's `21120`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Not a signature of the key's scheme: the wrong length, not a point,
    /// a high `s`.
    Malformed,
    /// A well-formed signature by another key, or of another message.
    Mismatch,

}

impl Fault {
    fn detail(self) -> &'static str {
        match self {
            Fault::Malformed => "malformed signature",
            Fault::Mismatch => "signature does not match the key",
        }
    }

    /// Lighter's refusal of a transaction's signature.
    #[must_use]
    pub fn refusal(self) -> Error {
        Error::rejected_with(INVALID_SIGNATURE, self.detail())
    }
}

impl ApiKey {
    /// The key as the venue shows it (`apikeys`' `public_key`, and a type-54
    /// transaction's `event_info.x`): an ECDSA key as its address
    /// ([`ecdsa_address`], EIP-55), never its point; the revoked ECDSA key
    /// and a Schnorr key as their bytes in hex.
    #[must_use]
    pub fn shown(self) -> String {
        match self {
            ApiKey::Ecdsa(key) => {
                ecdsa_address(&key).map_or_else(|| alloy_primitives::hex::encode(key), |a| a.to_checksum(None))
            }
            ApiKey::Schnorr(key) => alloy_primitives::hex::encode(key),
        }
    }

    /// The key a registration installed (`None`: neither scheme's length).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if let Ok(ecdsa) = <[u8; 33]>::try_from(bytes) {
            return Some(ApiKey::Ecdsa(ecdsa));
        }
        <[u8; 40]>::try_from(bytes).ok().map(ApiKey::Schnorr)
    }

    /// The key's bytes, as registered and served.
    #[must_use]
    pub fn bytes(self) -> Vec<u8> {
        match self {
            ApiKey::Ecdsa(key) => key.to_vec(),
            ApiKey::Schnorr(key) => key.to_vec(),
        }
    }

    /// Lighter's `key_type`.
    #[must_use]
    pub fn key_type(self) -> u8 {
        match self {
            ApiKey::Ecdsa(_) => 1,
            ApiKey::Schnorr(_) => 0,
        }
    }

    /// Whether this is the revoked key of its scheme (ECDSA: `0x02` and 32
    /// zero bytes; Schnorr: all zero), which signs nothing.
    #[must_use]
    pub fn is_revoked(self) -> bool {
        match self {
            ApiKey::Ecdsa(key) => is_revoked_ecdsa(&key),
            ApiKey::Schnorr(key) => key.iter().all(|b| *b == 0),
        }
    }

    /// Whether `signature` is this key's signature of a transaction's
    /// 40-byte signed hash, as Lighter verifies it.
    pub fn verify(self, hash: &[u8; 40], signature: &[u8]) -> std::result::Result<(), Fault> {
        match self {
            ApiKey::Ecdsa(key) => verify_ecdsa(&key, hash, signature),
            ApiKey::Schnorr(key) => verify_schnorr(&key, hash, signature),
        }
    }

    /// Whether `signature` is this key's signature of an auth token's text:
    /// an ECDSA key signs the text, a Schnorr key the text's Poseidon2 hash.
    pub fn verify_text(self, text: &str, signature: &[u8]) -> std::result::Result<(), Fault> {
        match self {
            ApiKey::Ecdsa(key) => verify_ecdsa(&key, text.as_bytes(), signature),
            ApiKey::Schnorr(key) => verify_schnorr(&key, &text_hash(text), signature),
        }
    }
}

/// The address Lighter shows for an ECDSA key: keccak256 of
/// "LIGHTER_L2_ECDSA_V1" and the uncompressed point's x and y, its last
/// twenty bytes. `None` for bytes that are no point (the revoked key).
#[must_use]
pub fn ecdsa_address(key: &[u8; 33]) -> Option<Address> {
    let point = k256::ecdsa::VerifyingKey::from_sec1_bytes(key).ok()?.to_encoded_point(false);
    let hashed = keccak256([b"LIGHTER_L2_ECDSA_V1".as_slice(), &point.as_bytes()[1..]].concat());
    Some(Address::from_slice(&hashed[12..]))
}

/// The revoked ECDSA key (not a curve point).
#[must_use]
pub fn is_revoked_ecdsa(key: &[u8; 33]) -> bool {
    key[0] == 0x02 && key[1..].iter().all(|b| *b == 0)
}

/// Whether `key` is a compressed secp256k1 point or the revoked key (33 zero
/// bytes, and anything else, is not).
#[must_use]
pub fn is_valid_ecdsa(key: &[u8; 33]) -> bool {
    is_revoked_ecdsa(key) || k256::ecdsa::VerifyingKey::from_sec1_bytes(key).is_ok()
}

/// Whether `key` is an ECgFp5 point's encoding or the revoked key (all
/// zero).
#[must_use]
pub fn is_valid_schnorr(key: &[u8; 40]) -> bool {
    key.iter().all(|b| *b == 0) || crate::ecgfp5::is_point(key)
}

/// EIP-191's personal-message digest.
fn personal_digest(message: &[u8]) -> [u8; 32] {
    let mut preimage = format!("\x19Ethereum Signed Message:\n{}", message.len()).into_bytes();
    preimage.extend_from_slice(message);
    keccak256(preimage).0
}

/// A text's Poseidon2 hash, as lighter-go hashes an auth token's text: its
/// bytes as little-endian eight-byte elements, the last zero-padded.
#[must_use]
pub fn text_hash(text: &str) -> [u8; 40] {
    let elements: Vec<u64> = text
        .as_bytes()
        .chunks(8)
        .map(|chunk| {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            u64::from_le_bytes(word)
        })
        .collect();
    hash_to_quintic(&elements)
}

fn verify_schnorr(key: &[u8; 40], hash: &[u8; 40], signature: &[u8]) -> std::result::Result<(), Fault> {
    let signature = <&[u8; 80]>::try_from(signature).map_err(|_| Fault::Malformed)?;
    if crate::ecgfp5::verify(key, hash, signature) {
        Ok(())
    } else {
        Err(Fault::Mismatch)
    }
}

fn verify_ecdsa(key: &[u8; 33], message: &[u8], signature: &[u8]) -> std::result::Result<(), Fault> {
    let rs = match signature.len() {
        ECDSA_SIGNATURE => signature,
        PADDED_SIGNATURE if signature[ECDSA_SIGNATURE..].iter().all(|b| *b == 0) => &signature[..ECDSA_SIGNATURE],
        _ => return Err(Fault::Malformed),
    };
    let verifying = k256::ecdsa::VerifyingKey::from_sec1_bytes(key).map_err(|_| Fault::Malformed)?;
    let signature = k256::ecdsa::Signature::from_slice(rs).map_err(|_| Fault::Malformed)?;
    if signature.normalize_s().is_some() {
        return Err(Fault::Malformed);
    }
    verifying
        .verify_prehash(&personal_digest(message), &signature)
        .map_err(|_| Fault::Mismatch)
}

/// A transaction's `Sig` (Go's base64 of its bytes).
pub fn decode_sig(sig: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(sig)
        .map_err(|_| Fault::Malformed.refusal())
}

/// A transaction's `L2TxAttributes`: attribute type to value.
pub type Attributes = BTreeMap<String, i64>;

/// Each attribute type's nil value (lighter-go's `AttributeTypeToConfig`):
/// the market index of a cancel-all is nil at 255, every other at 0.
fn nil_value(attribute: u8) -> Option<i64> {
    match attribute {
        1..=4 | 6..=9 => Some(0),
        5 => Some(255),
        _ => None,
    }
}

/// The attributes that are not nil, by type, ascending (at most four).
fn set_attributes(attributes: Option<&Attributes>) -> Result<Vec<(u8, i64)>> {
    let mut set = Vec::new();
    for (key, value) in attributes.into_iter().flatten() {
        let unknown = || Error::rejected_with(crate::error::INVALID_TX_INFO, "unknown tx attribute");
        let kind: u8 = key.parse().map_err(|_| unknown())?;
        if nil_value(kind).ok_or_else(unknown)? != *value {
            set.push((kind, *value));
        }
    }
    set.sort_unstable();
    if set.len() > 4 {
        return Err(Error::rejected_with(crate::error::INVALID_TX_INFO, "too many tx attributes"));
    }
    Ok(set)
}

/// A transaction's signed hash: its elements' hash, aggregated with its
/// attributes' when any is set (`AggregateTxHash`).
pub fn tx_hash(fields: &[u64], attributes: Option<&Attributes>) -> Result<[u8; 40]> {
    let hash = hash_to_quintic(fields);
    let set = set_attributes(attributes)?;
    if set.is_empty() {
        return Ok(hash);
    }
    let mut pairs = Vec::with_capacity(8);
    for slot in 0..4 {
        let (kind, value) = set.get(slot).copied().unwrap_or((0, 0));
        pairs.extend([u64::from(kind), value as u64]);
    }
    let mut combined = elements(&hash).to_vec();
    combined.extend(elements(&hash_to_quintic(&pairs)));
    Ok(hash_to_quintic(&combined))
}

/// A field element of a signed integer, as Go converts it.
fn fe(value: i64) -> u64 {
    value as u64
}

impl CreateOrder {
    /// The hash this order's key signs.
    pub fn signed_hash(&self, chain_id: u32) -> Result<[u8; 40]> {
        let fields = [
            u64::from(chain_id), CREATE_ORDER, fe(self.nonce), fe(self.expired_at), fe(self.account_index),
            u64::from(self.api_key_index), fe(self.market_index), fe(self.client_order_index), fe(self.base_amount),
            u64::from(self.price), u64::from(self.is_ask), u64::from(self.kind), u64::from(self.time_in_force),
            u64::from(self.reduce_only), u64::from(self.trigger_price), fe(self.order_expiry),
        ];
        tx_hash(&fields, self.attributes.as_ref())
    }
}

impl CancelAllOrders {
    /// The hash this cancel-all's key signs.
    pub fn signed_hash(&self, chain_id: u32) -> Result<[u8; 40]> {
        let fields = [
            u64::from(chain_id), CANCEL_ALL_ORDERS, fe(self.nonce), fe(self.expired_at), fe(self.account_index),
            u64::from(self.api_key_index), u64::from(self.time_in_force), fe(self.time),
        ];
        tx_hash(&fields, self.attributes.as_ref())
    }
}

impl Withdraw {
    /// The hash this withdrawal's key signs (the amount as two 32-bit
    /// halves).
    pub fn signed_hash(&self, chain_id: u32) -> Result<[u8; 40]> {
        let fields = [
            u64::from(chain_id), WITHDRAW, fe(self.nonce), fe(self.expired_at), fe(self.from_account_index),
            u64::from(self.api_key_index), fe(i64::from(self.asset_index)), u64::from(self.route_type),
            self.amount & 0xFFFF_FFFF, self.amount >> 32,
        ];
        tx_hash(&fields, self.attributes.as_ref())
    }
}

impl ChangeEcdsaPubKey {
    /// The hash the registration's key signs: the key as eight
    /// little-endian-ordered 32-bit limbs of `x`, then `y`'s parity.
    pub fn signed_hash(&self, chain_id: u32, key: &[u8; 33]) -> Result<[u8; 40]> {
        let mut fields = vec![
            u64::from(chain_id), CHANGE_ECDSA_PUB_KEY, fe(self.nonce), fe(self.expired_at), fe(self.account_index),
            u64::from(self.api_key_index),
        ];
        for limb in 0..8 {
            let at = 29 - 4 * limb;
            fields.push(u64::from(u32::from_be_bytes([key[at], key[at + 1], key[at + 2], key[at + 3]])));
        }
        fields.push(u64::from(key[0] == 0x03));
        tx_hash(&fields, self.attributes.as_ref())
    }

    /// The message the account's owner signs (`TemplateChangeECDSAPubKey`).
    #[must_use]
    pub fn l1_message(&self, chain_id: u32, key: &[u8; 33]) -> String {
        let hex10 = |value: u64| format!("0x{value:016x}");
        format!(
            "Register Lighter Account\n\npubkey: 0x{}\nnonce: {}\naccount index: {}\napi key index: {}\nexpired at: {}\nchainId: {}",
            alloy_primitives::hex::encode(key),
            hex10(fe(self.nonce)),
            hex10(fe(self.account_index)),
            hex10(u64::from(self.api_key_index)),
            hex10(fe(self.expired_at)),
            hex10(u64::from(chain_id)),
        )
    }

    /// Whether the owner signed the registration (`21504` otherwise).
    pub fn check_l1_signature(&self, chain_id: u32, key: &[u8; 33], owner: Address) -> Result<()> {
        check_l1_signature(&self.l1_sig, &self.l1_message(chain_id, key), owner)
    }
}

impl ChangePubKey {
    /// The hash the registration's key signs: the key's five elements.
    pub fn signed_hash(&self, chain_id: u32, key: &[u8; 40]) -> Result<[u8; 40]> {
        let mut fields = vec![
            u64::from(chain_id), CHANGE_PUB_KEY, fe(self.nonce), fe(self.expired_at), fe(self.account_index),
            u64::from(self.api_key_index),
        ];
        fields.extend(elements(key));
        tx_hash(&fields, self.attributes.as_ref())
    }

    /// The message the account's owner signs (`TemplateChangePubKey`).
    #[must_use]
    pub fn l1_message(&self, key: &[u8; 40]) -> String {
        let hex10 = |value: u64| format!("0x{value:016x}");
        format!(
            "Register Lighter Account\n\npubkey: 0x{}\nnonce: {}\naccount index: {}\napi key index: {}\nOnly sign this message for a trusted client!",
            alloy_primitives::hex::encode(key),
            hex10(fe(self.nonce)),
            hex10(fe(self.account_index)),
            hex10(u64::from(self.api_key_index)),
        )
    }
}

/// Whether `l1_sig` (hex, 65 bytes) is `owner`'s personal signature of
/// `message` (`21504` otherwise).
pub fn check_l1_signature(l1_sig: &str, message: &str, owner: Address) -> Result<()> {
    let refused = || Error::rejected(FAIL_TO_L1_SIGNATURE);
    let bytes = alloy_primitives::hex::decode(l1_sig.trim_start_matches("0x")).map_err(|_| refused())?;
    let signature = alloy_primitives::Signature::from_raw(&bytes).map_err(|_| refused())?;
    let signer = signature.recover_address_from_msg(message).map_err(|_| refused())?;
    if signer != owner {
        return Err(refused());
    }
    Ok(())
}

/// An auth token, parsed: who it reads for, until when, and its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// Unix seconds.
    pub deadline: u64,
    pub account: u64,
    pub api_key: u8,
    /// The text the key signed (`{deadline}:{account}:{key}`).
    pub message: String,
    pub signature: Vec<u8>,
}

/// Lighter's `20013 invalid auth: {detail}`.
fn invalid_auth(detail: &str) -> Error {
    Error::rejected_with(INVALID_AUTH, detail)
}

impl Token {
    /// The token's fields, or Lighter's refusal of its shape.
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.trim().split(':').collect();
        let [deadline, account, api_key, signature] = parts.as_slice() else {
            return Err(invalid_auth("malformed token"));
        };
        let number = |part: &str| part.parse::<u64>().map_err(|_| invalid_auth("malformed token"));
        let signature = alloy_primitives::hex::decode(signature)
            .ok()
            .filter(|_| !signature.starts_with("0x"))
            .ok_or_else(|| invalid_auth("failed to decode signature"))?;
        if signature.len() != ECDSA_SIGNATURE && signature.len() != PADDED_SIGNATURE {
            return Err(invalid_auth("invalid signature length"));
        }
        Ok(Self {
            deadline: number(deadline)?,
            account: number(account)?,
            api_key: u8::try_from(number(api_key)?).map_err(|_| invalid_auth("malformed token"))?,
            message: format!("{deadline}:{account}:{api_key}"),
            signature,
        })
    }

    /// Whether `key` signed the token and it has not expired at `now_ms`.
    pub fn verify(&self, key: Option<ApiKey>, now_ms: u64) -> Result<()> {
        let key = key.filter(|k| !k.is_revoked()).ok_or_else(|| invalid_auth("couldnt find account"))?;
        if self.deadline.saturating_mul(1000) < now_ms {
            return Err(invalid_auth("token expired"));
        }
        key.verify_text(&self.message, &self.signature)
            .map_err(|fault| invalid_auth(fault.detail()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// lighter-go's vectors (`fixtures/lighter-go.json`).
    pub(crate) fn vectors() -> serde_json::Value {
        serde_json::from_str(include_str!("../fixtures/lighter-go.json")).unwrap()
    }

    /// The vectors' API key.
    pub(crate) fn vector_key() -> [u8; 33] {
        let hex = vectors()["api_public"].as_str().unwrap().to_string();
        alloy_primitives::hex::decode(hex).unwrap().try_into().unwrap()
    }

    fn vector(name: &str) -> (String, String) {
        let vectors = vectors();
        let tx = vectors["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()
            .clone();
        (tx["tx_info"].as_str().unwrap().into(), tx["signed_hash"].as_str().unwrap().into())
    }

    fn sig_of(info: &str) -> Vec<u8> {
        let value: serde_json::Value = serde_json::from_str(info).unwrap();
        decode_sig(value["Sig"].as_str().unwrap()).unwrap()
    }

    /// Every transaction's hash is lighter-go's, an attribute included, and
    /// lighter-go's ECDSA key manager's signature of it verifies against the
    /// registered key; the owner's L1 signature recovers to the owner.
    #[test]
    fn lighter_gos_transactions_hash_and_verify() {
        let key = ApiKey::Ecdsa(vector_key());
        let hex = |hash: [u8; 40]| alloy_primitives::hex::encode(hash);
        let (info, hash) = vector("create_order");
        let order: CreateOrder = serde_json::from_str(&info).unwrap();
        assert_eq!(hex(order.signed_hash(304).unwrap()), hash);
        assert_eq!(key.verify(&order.signed_hash(304).unwrap(), &sig_of(&info)), Ok(()));
        let (info, hash) = vector("cancel_all_orders_market_0");
        let cancel: CancelAllOrders = serde_json::from_str(&info).unwrap();
        assert_eq!(hex(cancel.signed_hash(304).unwrap()), hash, "aggregated with its market attribute");
        assert_eq!(key.verify(&cancel.signed_hash(304).unwrap(), &sig_of(&info)), Ok(()));
        let (info, hash) = vector("withdraw");
        let withdraw: Withdraw = serde_json::from_str(&info).unwrap();
        assert_eq!(hex(withdraw.signed_hash(304).unwrap()), hash);
        assert_eq!(key.verify(&withdraw.signed_hash(304).unwrap(), &sig_of(&info)), Ok(()));
        let owner: Address = vectors()["owner"].as_str().unwrap().parse().unwrap();
        for name in ["change_ecdsa_pub_key", "revoke"] {
            let (info, hash) = vector(name);
            let change: ChangeEcdsaPubKey = serde_json::from_str(&info).unwrap();
            let installed: [u8; 33] = change.pub_key.clone().try_into().unwrap();
            assert_eq!(hex(change.signed_hash(304, &installed).unwrap()), hash, "{name}");
        }
        let (info, _) = vector("change_ecdsa_pub_key");
        let change: ChangeEcdsaPubKey = serde_json::from_str(&info).unwrap();
        assert_eq!(change.check_l1_signature(304, &vector_key(), owner).ok(), Some(()));
        assert!(change.check_l1_signature(304, &vector_key(), Address::repeat_byte(1)).is_err());
    }

    /// A signature is the registered key's or it is refused: another chain
    /// id's hash, a flipped byte, the 65-byte form and a high `s` do not
    /// verify; the 80-byte padded form does; a Schnorr signature is 80
    /// bytes.
    #[test]
    fn only_the_keys_signature_of_this_hash_verifies() {
        let key = ApiKey::Ecdsa(vector_key());
        let (info, _) = vector("create_order");
        let order: CreateOrder = serde_json::from_str(&info).unwrap();
        let hash = order.signed_hash(304).unwrap();
        let sig = sig_of(&info);
        assert_eq!(key.verify(&order.signed_hash(300).unwrap(), &sig), Err(Fault::Mismatch), "testnet's chain id");
        let mut flipped = sig.clone();
        flipped[10] ^= 1;
        assert!(key.verify(&hash, &flipped).is_err());
        let mut with_v = sig.clone();
        with_v.push(27);
        assert_eq!(key.verify(&hash, &with_v), Err(Fault::Malformed));
        let mut padded = sig.clone();
        padded.extend([0u8; 16]);
        assert_eq!(key.verify(&hash, &padded), Ok(()));
        let parsed = k256::ecdsa::Signature::from_slice(&sig).unwrap();
        let high = k256::ecdsa::Signature::from_scalars(parsed.r().to_bytes(), (-*parsed.s()).to_bytes()).unwrap();
        assert_eq!(key.verify(&hash, &high.to_bytes()), Err(Fault::Malformed), "high s");
        assert_eq!(ApiKey::Schnorr([7; 40]).verify(&hash, &[0; 64]), Err(Fault::Malformed), "a Schnorr signature is 80 bytes");
    }

    /// lighter-go's auth token parses and verifies until its deadline; a
    /// token with `0x`, a different key or past its deadline is refused.
    #[test]
    fn the_auth_token_is_lighter_gos() {
        let text = vectors()["auth_token"].as_str().unwrap().to_string();
        let token = Token::parse(&text).unwrap();
        assert_eq!((token.deadline, token.account, token.api_key), (4_102_444_800, 700, 3));
        let key = Some(ApiKey::Ecdsa(vector_key()));
        assert!(token.verify(key, 1_000).is_ok());
        assert!(token.verify(key, 4_102_444_800_001).is_err(), "expired");
        let mut other = vector_key();
        other[0] ^= 1;
        assert!(token.verify(Some(ApiKey::Ecdsa(other)), 1_000).is_err());
        assert!(token.verify(None, 1_000).is_err());
        assert!(Token::parse(&text.replace(":3:", ":3:0x")).is_err(), "0x is refused");
    }

    /// lighter-go's Schnorr vectors (`fixtures/lighter-go-schnorr.json`).
    pub(crate) fn schnorr_vectors() -> serde_json::Value {
        serde_json::from_str(include_str!("../fixtures/lighter-go-schnorr.json")).unwrap()
    }

    /// The Schnorr vectors' transaction `name`: its JSON and signed hash.
    pub(crate) fn schnorr_tx(name: &str) -> (String, String) {
        let vectors = schnorr_vectors();
        let tx = vectors["transactions"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap().clone();
        (tx["tx_info"].as_str().unwrap().into(), tx["signed_hash"].as_str().unwrap().into())
    }

    /// Every Schnorr-signed transaction's hash is lighter-go's (a
    /// `ChangePubKey`, an order, a cancel-all with its attribute, a
    /// withdrawal) and its `Sig` verifies against the registered key; the
    /// registration's L1 message is lighter-go's and recovers to the owner;
    /// another hash, or a signature of another hash, does not verify (21120).
    #[test]
    fn lighter_gos_schnorr_transactions_hash_and_verify() {
        let vectors = schnorr_vectors();
        let public: [u8; 40] = alloy_primitives::hex::decode(vectors["api_public"].as_str().unwrap()).unwrap().try_into().unwrap();
        let key = ApiKey::Schnorr(public);
        let hex = |hash: [u8; 40]| alloy_primitives::hex::encode(hash);
        let (info, hash) = schnorr_tx("change_pub_key");
        let change: ChangePubKey = serde_json::from_str(&info).unwrap();
        assert_eq!(change.pub_key, public.to_vec());
        assert_eq!(hex(change.signed_hash(304, &public).unwrap()), hash);
        assert_eq!(key.verify(&change.signed_hash(304, &public).unwrap(), &sig_of(&info)), Ok(()));
        let owner: Address = vectors["owner"].as_str().unwrap().parse().unwrap();
        assert!(check_l1_signature(&change.l1_sig, &change.l1_message(&public), owner).is_ok());
        let (info, hash) = schnorr_tx("create_order");
        let order: CreateOrder = serde_json::from_str(&info).unwrap();
        assert_eq!(hex(order.signed_hash(304).unwrap()), hash);
        assert_eq!(key.verify(&order.signed_hash(304).unwrap(), &sig_of(&info)), Ok(()));
        let (info, hash) = schnorr_tx("cancel_all_orders_market_0");
        let cancel: CancelAllOrders = serde_json::from_str(&info).unwrap();
        assert_eq!(hex(cancel.signed_hash(304).unwrap()), hash);
        assert_eq!(key.verify(&cancel.signed_hash(304).unwrap(), &sig_of(&info)), Ok(()));
        let (info, hash) = schnorr_tx("withdraw");
        let withdraw: Withdraw = serde_json::from_str(&info).unwrap();
        assert_eq!(hex(withdraw.signed_hash(304).unwrap()), hash);
        let withdraw_sig = sig_of(&info);
        assert_eq!(key.verify(&withdraw.signed_hash(304).unwrap(), &withdraw_sig), Ok(()));
        assert_eq!(key.verify(&order.signed_hash(304).unwrap(), &withdraw_sig), Err(Fault::Mismatch), "another hash's signature");
        assert_eq!(key.verify(&order.signed_hash(300).unwrap(), &sig_of(&schnorr_tx("create_order").0)), Err(Fault::Mismatch));
    }

    /// lighter-go's Schnorr auth token: the text's Poseidon2 hash is
    /// lighter-go's, and the token verifies until its deadline.
    #[test]
    fn lighter_gos_schnorr_auth_token_verifies() {
        let vectors = schnorr_vectors();
        let public: [u8; 40] = alloy_primitives::hex::decode(vectors["api_public"].as_str().unwrap()).unwrap().try_into().unwrap();
        assert_eq!(alloy_primitives::hex::encode(text_hash("4102444800:700:3")), vectors["auth_token"]["hash"].as_str().unwrap());
        let token = Token::parse(vectors["auth_token"]["token"].as_str().unwrap()).unwrap();
        assert!(token.verify(Some(ApiKey::Schnorr(public)), 1_000).is_ok());
        assert!(token.verify(Some(ApiKey::Schnorr(crate::ecgfp5::tests::public_of_seven())), 1_000).is_err());
    }
}
