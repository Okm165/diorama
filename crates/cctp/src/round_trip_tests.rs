//! CCTP in both directions through the bridge's off-chain half: a burn on
//! Ethereum (T, domain 0) watched on its lane, charged the lane's fee,
//! attested by the devnet key and served by Iris with the mint's
//! `receiveMessage` calldata on HyperEVM (V, domain 19); then the recipient's
//! burn of what it received, back the other way. The on-chain halves (the
//! burn, the receive and its checks) are the forks' real CCTP V2 contracts,
//! which a unit test cannot run; this law holds everything the bridge itself
//! does between them.
use super::tests::watcher;
use super::Watcher;
use crate::chains::fixtures::{USDC_ETHEREUM, USDC_HYPER_EVM};
use crate::chains::{Chain, Domain};
use crate::iris::{FeeEntry, IrisState, MessageQuery};
use crate::transfer::tests_support::sample_raw_message;
use crate::transfer::{receive_message_calldata, IMessageTransmitterV2, Message};
use alloy_primitives::{hex, Address, Bytes, B256, U256};
use alloy_rpc_types_eth::Log;
use alloy_sol_types::{SolCall, SolEvent};
use axum::extract::{Path, Query, State};
use std::sync::Arc;
use std::time::Duration;

/// A `MessageSent` log of `message`, burned in `tx` (log index 0, block 7).
fn burn_log(tx: B256, message: &Message) -> Log {
    let event = IMessageTransmitterV2::MessageSent {
        message: message.encode(),
    };
    Log {
        inner: alloy_primitives::Log {
            address: crate::chains::fixtures::MESSAGE_TRANSMITTER_V2,
            data: event.encode_log_data(),
        },
        block_hash: None,
        block_number: Some(7),
        block_timestamp: None,
        transaction_hash: Some(tx),
        transaction_index: Some(0),
        log_index: Some(0),
        removed: false,
    }
}

/// What Iris serves for the burn in `tx` on `source`, checked as a relayer
/// checks it: one complete message, its attestation the attester's
/// signature over the message's hash, and the `receiveMessage` calldata the
/// relayer sends carrying exactly the served artifact. The decoded message
/// is returned.
async fn served(watcher: &Watcher, source: Domain, tx: B256) -> Message {
    let state = Arc::new(IrisState {
        store: watcher.store.clone(),
        attester: watcher.attester.clone(),
        chains: Vec::new(),
        lanes: Vec::new(),
        expiration_blocks: 0,
        fast_burn_allowance: 0.0,
    });
    let query = MessageQuery {
        transaction_hash: Some(tx.to_string()),
    };
    let served = crate::iris::messages(State(state), Path(source), Query(query))
        .await
        .expect("Iris serves the burn");
    assert_eq!(served.0.messages.len(), 1);
    let entry = &served.0.messages[0];
    assert_eq!(entry.status, "complete", "attested");
    let message = Bytes::from(hex::decode(&entry.message).unwrap());
    let attestation = Bytes::from(hex::decode(&entry.attestation).unwrap());
    let signature = alloy_primitives::Signature::from_raw(&attestation).unwrap();
    let signer = signature
        .recover_address_from_prehash(&alloy_primitives::keccak256(&message))
        .unwrap();
    assert_eq!(signer, watcher.attester.address(), "the devnet attester signed it");
    let call = receive_message_calldata(&message, &attestation);
    let relayed = IMessageTransmitterV2::receiveMessageCall::abi_decode(&call).unwrap();
    assert_eq!((relayed.message, relayed.attestation), (message.clone(), attestation));
    Message::decode(&message).unwrap()
}

/// A round trip Ethereum → HyperEVM → Ethereum: 100 USDC burned on Ethereum
/// for a recipient on HyperEVM, its fee capped at 0.1 USDC, pays the lane's
/// 1 bp (0.01 USDC) and mints the rest; the recipient burns what it received
/// back to the sender. Each direction is watched on its own lane into the
/// one store, attested and served under its source domain, burns its own
/// chain's USDC, and the second closes the first: its recipient is the
/// first's sender and its amount the first's less the fee.
#[tokio::test]
async fn a_round_trip_ethereum_to_hyperevm_and_back_is_watched_attested_and_served() {
    let dir = crate::test_dir("round-trip");
    let _ = std::fs::remove_dir_all(&dir);
    let (sender, recipient) = (Address::repeat_byte(0x11), Address::repeat_byte(0x22));
    let mut out = watcher(&dir, Domain(19), Duration::ZERO);
    out.fees = vec![FeeEntry {
        finality_threshold: 2000,
        minimum_fee: 1,
    }];
    let mut back = watcher(&dir, Domain(0), Duration::ZERO);
    let policy = diorama_anvil::PoolPolicy::default;
    back.chain = Chain::hyper_evm("http://127.0.0.1:1", Duration::from_secs(1), policy()).unwrap();
    back.destination = Chain::ethereum("http://127.0.0.1:1", Duration::from_secs(1), policy()).unwrap();
    back.store = out.store.clone();

    let mut burn = Message::decode(&sample_raw_message()).unwrap();
    burn.body.max_fee = U256::from(100_000u64);
    let out_tx = B256::repeat_byte(0x01);
    assert_eq!(back.absorb(&burn_log(out_tx, &burn), U256::ZERO).unwrap(), 0, "not the V lane's");
    assert_eq!(out.absorb(&burn_log(out_tx, &burn), U256::ZERO).unwrap(), 1);
    assert_eq!(out.sign_due(None).unwrap(), 1);
    let there = served(&out, Domain(0), out_tx).await;
    assert_eq!((there.header.source_domain, there.header.destination_domain), (Domain(0), Domain(19)));
    assert_eq!(there.body.burn_token, USDC_ETHEREUM.into_word());
    assert_eq!(there.body.mint_recipient, recipient.into_word());
    assert_eq!(there.body.fee_executed, U256::from(10_000u64), "1 bp of 100 USDC");
    let minted = there.body.amount - there.body.fee_executed;

    let mut reverse = Message::decode(&sample_raw_message()).unwrap();
    reverse.header.source_domain = Domain(19);
    reverse.header.destination_domain = Domain(0);
    reverse.body.burn_token = USDC_HYPER_EVM.into_word();
    reverse.body.message_sender = recipient.into_word();
    reverse.body.mint_recipient = sender.into_word();
    reverse.body.amount = minted;
    let back_tx = B256::repeat_byte(0x02);
    assert_eq!(out.absorb(&burn_log(back_tx, &reverse), U256::ZERO).unwrap(), 0, "not the T lane's");
    assert_eq!(back.absorb(&burn_log(back_tx, &reverse), U256::ZERO).unwrap(), 1);
    assert_eq!(back.sign_due(None).unwrap(), 1);
    let home = served(&back, Domain(19), back_tx).await;
    assert_eq!((home.header.source_domain, home.header.destination_domain), (Domain(19), Domain(0)));
    assert_eq!(home.body.burn_token, USDC_HYPER_EVM.into_word());
    assert_eq!(home.body.mint_recipient, there.body.message_sender, "back to the first burn's sender");
    assert_eq!(home.body.amount, U256::from(99_990_000u64), "what the first mint paid");
    assert_ne!(home.header.nonce, there.header.nonce, "each burn its own nonce");
    assert_eq!(out.store.counts().unwrap().pending, 0, "both attested");
    let _ = std::fs::remove_dir_all(&dir);
}
