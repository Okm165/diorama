//! Laws of Circle's Fast Transfer as the attester serves it: which threshold a
//! burn is executed at, its fee, when it is signed (in its source's blocks),
//! and the global allowance it holds until its finality.
use super::tests::{log_at, watcher};
use super::*;
use crate::store::FastTerms;

/// Circle's measured 0 -> 19 fee table: Fast 1 bp, Standard free.
fn fees() -> Vec<crate::iris::FeeEntry> {
    crate::transfer::measured_fees(0, 19).unwrap().to_vec()
}

/// A burn on Ethereum (block 7) to HyperEVM of 100 USDC asking `threshold`
/// with `max_fee`.
fn burn(tx: u8, threshold: u32, max_fee: u64) -> Log {
    let mut log = log_at(B256::repeat_byte(tx), 0, 0, 19);
    let sent = decode_message_sent(&log).unwrap();
    let mut message = Message::decode(&sent.raw_message).unwrap();
    message.header.min_finality_threshold = threshold;
    message.body.max_fee = U256::from(max_fee);
    log.inner.data = IMessageTransmitterV2::MessageSent { message: message.encode() }.encode_log_data();
    log
}

/// An Ethereum watcher with Circle's counts (Fast 2, finality 65) and the
/// allowance it starts from.
fn ethereum(dir: &std::path::Path, allowance: u64) -> Watcher {
    let mut w = watcher(dir, Domain(19), Duration::from_secs(3600));
    w.chain.fast_confirmations = Some(2);
    w.chain.finality_confirmations = Some(65);
    w.fees = fees();
    w.fast_allowance = allowance;
    w
}

fn only(w: &Watcher) -> MessageRecord {
    w.store.with(|s| Ok(s.messages[0].clone())).unwrap()
}

/// Law: the threshold Circle executes. Fast (1000) only when the burn asks
/// <= 1000, the source offers Fast, `maxFee` covers the Fast fee and the
/// amount fits the allowance; anything above 1000 is 2000, below it 1000.
#[test]
fn a_burn_is_fast_only_when_circle_would_attest_it_fast() {
    let fee = Some(U256::from(10_000u64));
    let amount = U256::from(100_000_000u64);
    let fast = |min, conf, max_fee: u64, remaining| threshold_executed(min, conf, (fee, U256::from(max_fee)), (amount, remaining));
    assert_eq!(fast(1000, Some(2), 10_000, u64::MAX), 1000, "asks Fast, all met");
    assert_eq!(fast(500, Some(2), 10_000, u64::MAX), 1000, "below 1000 is 1000");
    assert_eq!(fast(1500, Some(2), 10_000, u64::MAX), 2000, "above 1000 is 2000");
    assert_eq!(fast(2000, Some(2), 10_000, u64::MAX), 2000, "Standard");
    assert_eq!(fast(1000, None, 10_000, u64::MAX), 2000, "no Fast source (HyperEVM)");
    assert_eq!(fast(1000, Some(2), 9_999, u64::MAX), 2000, "maxFee short of the Fast fee: degraded");
    assert_eq!(fast(1000, Some(2), 10_000, 99_999_999), 2000, "above the allowance");
    assert_eq!(fast(1000, Some(2), 10_000, 100_000_000), 1000, "exactly the allowance");
    assert_eq!(threshold_executed(1000, Some(2), (None, U256::MAX), (amount, u64::MAX)), 2000, "no Fast row");
}

/// Law: a Fast burn is served at 1000 with the Fast fee, signed once its
/// source has 2 confirmations (the burn's block and one more), and holds its
/// amount of the allowance until its source reaches finality (65).
#[test]
fn a_fast_burn_is_signed_at_two_confirmations_and_holds_the_allowance_to_finality() {
    let dir = crate::test_dir("fast-burn");
    let _ = std::fs::remove_dir_all(&dir);
    let w = ethereum(&dir, 1_000_000_000);
    assert_eq!(w.absorb(&burn(0x01, 1000, 10_000), U256::ZERO).unwrap(), 1);
    let record = only(&w);
    let served = record.decoded().unwrap();
    assert_eq!(served.header.finality_threshold_executed, 1000);
    assert_eq!(served.body.fee_executed, U256::from(10_000u64), "1 bp of 100 USDC");
    assert_eq!(record.attest_at_block, Some(8), "block 7 and one more");
    assert_eq!(record.fast, Some(FastTerms { debit: 100_000_000, credit_at_block: 71, credited: false }));
    assert_eq!(w.store.with(|s| Ok(s.fast_allowance(w.fast_allowance))).unwrap(), 900_000_000, "held");

    assert_eq!(w.sign_due(Some(7)).unwrap(), 0, "one confirmation");
    assert_eq!(w.sign_due(None).unwrap(), 0, "no head: it waits");
    assert_eq!(w.sign_due(Some(8)).unwrap(), 1, "two confirmations");
    assert_eq!(only(&w).state, RelayState::Signed);

    assert_eq!(w.absorb(&burn(0x01, 1000, 10_000), U256::ZERO).unwrap(), 0, "a re-scan decides nothing again");
    w.sign_due(Some(70)).unwrap();
    assert!(!only(&w).fast.unwrap().credited, "not final at 64 confirmations");
    w.sign_due(Some(71)).unwrap();
    assert_eq!(w.store.with(|s| Ok(s.fast_allowance(w.fast_allowance))).unwrap(), 1_000_000_000, "final: credited back");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Law: a Fast burn above the remaining allowance is attested at finality
/// (2000, the Standard fee, 65 confirmations) and holds nothing; so is a
/// Standard burn, whatever its cap.
#[test]
fn a_fast_burn_above_the_allowance_is_attested_at_finality() {
    let dir = crate::test_dir("fast-short");
    let _ = std::fs::remove_dir_all(&dir);
    let w = ethereum(&dir, 50_000_000);
    assert_eq!(w.absorb(&burn(0x02, 1000, 10_000), U256::ZERO).unwrap(), 1);
    let record = only(&w);
    assert_eq!(record.decoded().unwrap().header.finality_threshold_executed, 2000);
    assert_eq!(record.decoded().unwrap().body.fee_executed, U256::ZERO, "Standard is free on 0 -> 19");
    assert_eq!((record.attest_at_block, record.fast), (Some(71), None));
    assert_eq!(w.sign_due(Some(70)).unwrap(), 0, "64 confirmations");
    assert_eq!(w.sign_due(Some(71)).unwrap(), 1, "65: final");
    assert_eq!(w.store.with(|s| Ok(s.fast_allowance(w.fast_allowance))).unwrap(), 50_000_000, "nothing held");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Law: a block-counted wait is judged by its own source's watcher only: the
/// HyperEVM watcher's head never signs an Ethereum burn.
#[test]
fn another_chains_head_never_signs_a_burn() {
    let dir = crate::test_dir("fast-other-head");
    let _ = std::fs::remove_dir_all(&dir);
    let w = ethereum(&dir, u64::MAX);
    w.absorb(&burn(0x03, 1000, 10_000), U256::ZERO).unwrap();
    let mut other = ethereum(&dir, u64::MAX);
    other.store = w.store.clone();
    other.chain = crate::chains::Chain::hyper_evm("http://127.0.0.1:1", Duration::from_secs(1), diorama_anvil::PoolPolicy::default()).unwrap();
    assert_eq!(other.sign_due(Some(1_000_000)).unwrap(), 0, "HyperEVM's height is not Ethereum's");
    assert_eq!(w.sign_due(Some(8)).unwrap(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}
