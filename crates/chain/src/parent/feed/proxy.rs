//! The production proxy in front of a bridged aggregator, served on T as the
//! source serves it.
//!
//! Until 2026-12-13 the mirror runtime sat at the proxy address itself: it
//! replaced the proxy's code and wrote over its words 0 to 5, and the proxy
//! was owned whole, so the source's own writes to it never landed. Now the
//! runtime sits at the aggregator behind the proxy (where the source emits
//! its round events), and the proxy is the source's again. One time, on the
//! existing chain: its code and its own words are restored from the source at
//! the applied block, and its account is handed back to the follow (released
//! in the shadow), so the source's later writes to it land like any
//! contract's. The words the old runtime wrote into its round history
//! (`keccak256(id, 6)`) stay; the proxy reads no such slot.
use crate::parent::error::Result;
use alloy_primitives::{keccak256, Address, U256};
use diorama_anvil::{Rpc, Write};

/// `EACAggregatorProxy`'s own words, 0 to 5: owner, pendingOwner,
/// currentPhase (`{uint16 id; address aggregator}`, packed), the proposed
/// aggregator, the `phaseAggregators` mapping's base, the access controller.
const PROXY_WORDS: u64 = 6;
const SLOT_CURRENT_PHASE: u64 = 2;
const SLOT_PHASE_AGGREGATORS: u64 = 4;

/// The phase id packed into `currentPhase`'s low 16 bits.
fn phase_id(current_phase: U256) -> u16 {
    (current_phase & U256::from(0xffff_u16)).to::<u16>()
}

/// `phaseAggregators[phase]`: `keccak256(abi.encode(phase, 4))`.
fn phase_aggregator_slot(phase: u16) -> U256 {
    let mut key = [0u8; 64];
    key[..32].copy_from_slice(&U256::from(phase).to_be_bytes::<32>());
    key[32..].copy_from_slice(&U256::from(SLOT_PHASE_AGGREGATORS).to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(key).0)
}

/// The writes that make `proxy` on T what it is on the source at block `at`:
/// its code, its words 0 to 5 and its current phase's aggregator entry, each
/// only where T differs (empty: already restored). IO: one code read and
/// seven word reads on each side.
pub(crate) async fn restore_writes(
    source: &Rpc,
    target: &Rpc,
    proxy: Address,
    at: u64,
) -> Result<Vec<Write>> {
    let mut writes = Vec::new();
    let code = source.code_at(proxy, at).await?;
    let head = target.block_number().await?;
    if target.code_at(proxy, head).await? != code {
        writes.push(Write::Code {
            address: proxy,
            value: code,
        });
    }
    let phase = source
        .storage_at(proxy, U256::from(SLOT_CURRENT_PHASE), at)
        .await?;
    let slots = (0..PROXY_WORDS)
        .map(U256::from)
        .chain(std::iter::once(phase_aggregator_slot(phase_id(
            U256::from_be_bytes(phase.0),
        ))));
    for slot in slots {
        let want = U256::from_be_bytes(source.storage_at(proxy, slot, at).await?.0);
        let have = U256::from_be_bytes(target.storage_at_latest(proxy, slot).await?.0);
        if want != have {
            writes.push(Write::Storage {
                address: proxy,
                slot,
                value: want,
            });
        }
    }
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;

    /// WETH/USD's proxy `0x5f4e…8419` on the source, read 2026-12-13 (our
    /// reth node): `currentPhase` is phase 7 over aggregator `0x7d4e…6fb5`,
    /// and `phaseAggregators[7]` sits at the slot `cast index uint16 7 4`
    /// names and holds that aggregator.
    #[test]
    fn the_current_phase_names_the_mapping_entry_the_source_holds() {
        let word: U256 = "0x000000000000000000007d4e742018fb52e48b08be73d041c18b21de6fb50007"
            .parse()
            .unwrap();
        assert_eq!(phase_id(word), 7);
        assert_eq!(
            phase_aggregator_slot(7),
            "0xbeb3bad75134cb432e5707980e3245c52c5998a1125ee30f2f0dbf3925b1e551"
                .parse::<U256>()
                .unwrap()
        );
        let aggregator = Address::from_word(B256::from(word >> 16));
        assert_eq!(
            aggregator,
            alloy_primitives::address!("7d4E742018fb52E48b08BE73d041C18B21de6Fb5")
        );
    }
}
