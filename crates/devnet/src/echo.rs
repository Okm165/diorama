//! The echo front: how a mirror emits, at a contract's own address, exactly
//! the logs the contract emitted on the source chain.
//!
//! A mirror copies a contract's *state* from the source without its
//! transactions (the follow's storage writes, the feed bridge's rounds), so
//! the contract's events are never emitted on the mirror, while production
//! consumers subscribe to them (measured 2026-12-13: Chainlink's
//! `NewTransmission`/`NewRound`/`AnswerUpdated` on Ethereum, RedStone's
//! `ValueUpdate` on HyperEVM). The front is a runtime installed at the
//! contract's address in place of its code, which moves to a side address:
//!
//! - called by the mirror's echo sender, it emits one log whose topics and
//!   data are its calldata (one byte, the topic count `n` (0 to 4); `n`
//!   32-byte topics; the data), at the contract's address: the source's log,
//!   byte for byte;
//! - called by anyone else, it `DELEGATECALL`s the contract's own code at the
//!   side address with the same calldata and returns or reverts with its
//!   return data: every read and write runs the contract's code against the
//!   contract's storage, as before the install.
//!
//! What it does not keep: the address's code hash (`EXTCODEHASH`) and size
//! are the front's, and a call costs one `DELEGATECALL` more gas.
use alloy_primitives::{keccak256, Address, Bytes, B256};

/// The mirror's echo sender: the one account whose calls a front turns into
/// logs. No key exists for it; the mirror node sends as it, impersonated.
pub const SENDER: Address = alloy_primitives::address!("0x00000000000000000000000000000000000EC40C");

/// The side address a contract's own code moves to under the front: a
/// function of the contract's address, so a re-install finds it again.
#[must_use]
pub fn side_address(contract: Address) -> Address {
    let mut seed = b"diorama.echo.code".to_vec();
    seed.extend_from_slice(contract.as_slice());
    Address::from_slice(&keccak256(seed)[12..])
}

/// One log as the source emitted it: its topics (at most four) and data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Echo {
    pub topics: Vec<B256>,
    pub data: Bytes,
}

impl Echo {
    /// The front's calldata for this log: the topic count, the topics, the
    /// data. `None` for more than four topics (no EVM log carries them).
    #[must_use]
    pub fn calldata(&self) -> Option<Bytes> {
        let count = u8::try_from(self.topics.len()).ok().filter(|n| *n <= 4)?;
        let mut out = Vec::with_capacity(1 + 32 * self.topics.len() + self.data.len());
        out.push(count);
        for topic in &self.topics {
            out.extend_from_slice(topic.as_slice());
        }
        out.extend_from_slice(&self.data);
        Some(Bytes::from(out))
    }

    /// The log a front emits for `calldata`: the inverse of
    /// [`Self::calldata`], exactly what the runtime's echo path computes
    /// (`n = calldata[0]`, topic `i` at `1 + 32i`, data from `1 + 32n`).
    /// Pure; `None` where the runtime would not emit (a count above four,
    /// calldata shorter than its topics).
    #[must_use]
    pub fn of_calldata(calldata: &[u8]) -> Option<Self> {
        let n = usize::from(*calldata.first()?);
        if n > 4 || calldata.len() < 1 + 32 * n {
            return None;
        }
        let topics = (0..n).map(|i| B256::from_slice(&calldata[1 + 32 * i..1 + 32 * (i + 1)])).collect();
        Some(Self { topics, data: Bytes::copy_from_slice(&calldata[1 + 32 * n..]) })
    }
}

impl From<&alloy_primitives::LogData> for Echo {
    fn from(log: &alloy_primitives::LogData) -> Self {
        Self { topics: log.topics().to_vec(), data: log.data.clone() }
    }
}

/// Install the front at `contract` for `sender`: the contract's current code
/// moves to its [`side_address`] and the front takes its place. Idempotent: a contract already fronted for `sender` is left as it is.
/// Returns the two code words the mirror now owns (the front at the
/// contract, the contract's code at its side address), for the caller to
/// mark devnet-owned so no source sync writes the code back, and whether
/// it installed now. The contract's storage is never touched. IO: the
/// mirror node.
///
/// # Errors
/// A node that refuses a read or a write.
pub async fn install(
    rpc: &diorama_anvil::Rpc,
    contract: Address,
    sender: Address,
) -> diorama_anvil::Result<([diorama_anvil::Write; 2], bool)> {
    let side = side_address(contract);
    let fronted = front(sender, side);
    let head = rpc.block_number().await?;
    let current = rpc.code_at(contract, head).await?;
    if current == fronted {
        let code = rpc.code_at(side, head).await?;
        let owned = [
            diorama_anvil::Write::Code { address: side, value: code },
            diorama_anvil::Write::Code { address: contract, value: fronted },
        ];
        return Ok((owned, false));
    }
    let writes = [
        diorama_anvil::Write::Code { address: side, value: current },
        diorama_anvil::Write::Code { address: contract, value: fronted },
    ];
    diorama_anvil::apply_writes(rpc, &writes, writes.len()).await?;
    Ok((writes, true))
}

/// Make `sender` able to send on the mirror node: impersonated (a node
/// restart forgets it), and funded when it holds nothing (an echo pays gas
/// like any transaction; 1,000 of the native coin pays millions of echoes).
async fn prepare_sender(rpc: &diorama_anvil::Rpc, sender: Address) -> diorama_anvil::Result<()> {
    rpc.anvil_impersonate_account(sender).await?;
    let head = rpc.block_number().await?;
    if rpc.balance_at(sender, head).await?.is_zero() {
        rpc.anvil_set_balance(sender, alloy_primitives::U256::from(10u128.pow(21))).await?;
    }
    Ok(())
}

/// Emit `logs` at `contract`, in order, each one transaction from `sender`
/// through the front ([`emit_each`] with one contract).
///
/// # Errors
/// A log of more than four topics, or a node that refuses the send.
pub async fn emit(
    rpc: &diorama_anvil::Rpc,
    contract: Address,
    sender: Address,
    logs: &[Echo],
) -> diorama_anvil::Result<Vec<B256>> {
    let each: Vec<(Address, &Echo)> = logs.iter().map(|log| (contract, log)).collect();
    emit_each(rpc, sender, &each).await
}

/// Emit each `(contract, log)` at its contract, in the order given (the
/// source's, across contracts), each one transaction from `sender` through
/// the contract's front (the node assigns the pending nonces in order, so it
/// mines them in order). One log per transaction: a consumer filtering by
/// address and topic (DALOC's `hears`) reads the source's logs; the
/// transaction grouping and log indexes are the mirror's own. The sender is
/// prepared once. Not waited for: the node's next block carries them.
/// Returns the transaction hashes. IO: the mirror node.
///
/// # Errors
/// A log of more than four topics, or a node that refuses the send.
pub async fn emit_each(
    rpc: &diorama_anvil::Rpc,
    sender: Address,
    logs: &[(Address, &Echo)],
) -> diorama_anvil::Result<Vec<B256>> {
    let mut hashes = Vec::with_capacity(logs.len());
    if logs.is_empty() {
        return Ok(hashes);
    }
    prepare_sender(rpc, sender).await?;
    for (contract, log) in logs {
        let data = log.calldata().ok_or_else(|| diorama_anvil::Error::Corrupt {
            what: "an echoed log",
            detail: format!("{} topics; a log carries at most four", log.topics.len()),
        })?;
        let tx = alloy_rpc_types_eth::TransactionRequest::default()
            .from(sender)
            .to(*contract)
            .input(data.into());
        hashes.push(rpc.send_transaction(tx).await?);
    }
    Ok(hashes)
}

/// The opcodes the front uses.
mod op {
    pub const STOP: u8 = 0x00;
    pub const ADD: u8 = 0x01;
    pub const SUB: u8 = 0x03;
    pub const EQ: u8 = 0x14;
    pub const SHR: u8 = 0x1c;
    pub const CALLER: u8 = 0x33;
    pub const CALLDATALOAD: u8 = 0x35;
    pub const CALLDATASIZE: u8 = 0x36;
    pub const CALLDATACOPY: u8 = 0x37;
    pub const RETURNDATASIZE: u8 = 0x3d;
    pub const RETURNDATACOPY: u8 = 0x3e;
    pub const POP: u8 = 0x50;
    pub const JUMPI: u8 = 0x57;
    pub const GAS: u8 = 0x5a;
    pub const JUMPDEST: u8 = 0x5b;
    pub const PUSH0: u8 = 0x5f;
    pub const PUSH1: u8 = 0x60;
    pub const PUSH2: u8 = 0x61;
    pub const PUSH20: u8 = 0x73;
    pub const DUP1: u8 = 0x80;
    pub const LOG0: u8 = 0xa0;
    pub const RETURN: u8 = 0xf3;
    pub const DELEGATECALL: u8 = 0xf4;
    pub const REVERT: u8 = 0xfd;
    pub const INVALID: u8 = 0xfe;
}

/// A tiny assembler: bytes, and two-byte jump targets patched by label.
struct Asm {
    code: Vec<u8>,
    labels: Vec<Option<u16>>,
    patches: Vec<(usize, usize)>,
}

impl Asm {
    fn new() -> Self {
        Self { code: Vec::new(), labels: Vec::new(), patches: Vec::new() }
    }
    fn label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }
    fn here(&mut self, label: usize) {
        self.labels[label] = Some(u16::try_from(self.code.len()).expect("a small runtime"));
        self.code.push(op::JUMPDEST);
    }
    fn ops(&mut self, ops: &[u8]) {
        self.code.extend_from_slice(ops);
    }
    fn push2(&mut self, value: u16) {
        self.code.push(op::PUSH2);
        self.code.extend_from_slice(&value.to_be_bytes());
    }
    fn jumpi(&mut self, label: usize) {
        self.code.push(op::PUSH2);
        self.patches.push((self.code.len(), label));
        self.code.extend_from_slice(&[0, 0]);
        self.code.push(op::JUMPI);
    }
    fn address(&mut self, address: Address) {
        self.code.push(op::PUSH20);
        self.code.extend_from_slice(address.as_slice());
    }
    fn finish(mut self) -> Vec<u8> {
        for (at, label) in self.patches {
            let target = self.labels[label].expect("every jump has its label");
            self.code[at..at + 2].copy_from_slice(&target.to_be_bytes());
        }
        self.code
    }
}

/// The front's runtime: `sender` echoes, everyone else reaches the code at
/// `code_at` (the module docs).
#[must_use]
pub fn front(sender: Address, code_at: Address) -> Bytes {
    use op::*;
    let mut asm = Asm::new();
    let echo = asm.label();
    let returned = asm.label();
    let by_count: Vec<usize> = (0..=4).map(|_| asm.label()).collect();
    // Who calls: the echo sender takes the echo path.
    asm.ops(&[CALLER]);
    asm.address(sender);
    asm.ops(&[EQ]);
    asm.jumpi(echo);
    // Anyone else: DELEGATECALL(gas, code_at, 0, calldatasize, 0, 0), then
    // return or revert with whatever it returned.
    asm.ops(&[CALLDATASIZE, PUSH0, PUSH0, CALLDATACOPY]);
    asm.ops(&[PUSH0, PUSH0, CALLDATASIZE, PUSH0]);
    asm.address(code_at);
    asm.ops(&[GAS, DELEGATECALL]);
    asm.ops(&[RETURNDATASIZE, PUSH0, PUSH0, RETURNDATACOPY]);
    asm.jumpi(returned);
    asm.ops(&[RETURNDATASIZE, PUSH0, REVERT]);
    asm.here(returned);
    asm.ops(&[RETURNDATASIZE, PUSH0, RETURN]);
    // The echo: n = calldata[0]; copy the data (from 1 + 32n) to memory 0.
    asm.here(echo);
    asm.ops(&[PUSH0, CALLDATALOAD, PUSH1, 0xf8, SHR]); // n
    asm.ops(&[DUP1, PUSH1, 5, 0x1b /* SHL */, PUSH1, 1, ADD]); // off = 1 + 32n, n
    asm.ops(&[DUP1, CALLDATASIZE, SUB]); // size = cds - off, off, n
    asm.ops(&[0x91 /* SWAP2 */]); // n, off, size
    asm.ops(&[0x82 /* DUP3: size */, 0x82 /* DUP3: off */, PUSH0, CALLDATACOPY]); // n, off, size
    // Dispatch on n; each branch pushes its topics, then size and offset.
    for (count, label) in by_count.iter().enumerate() {
        asm.ops(&[DUP1, PUSH1, u8::try_from(count).expect("at most four"), EQ]);
        asm.jumpi(*label);
    }
    asm.ops(&[INVALID]);
    for (count, label) in by_count.into_iter().enumerate() {
        asm.here(label);
        asm.ops(&[POP, POP, POP]);
        for topic in (0..count).rev() {
            asm.push2(u16::try_from(1 + 32 * topic).expect("a small offset"));
            asm.ops(&[CALLDATALOAD]);
        }
        asm.push2(u16::try_from(1 + 32 * count).expect("a small offset"));
        asm.ops(&[CALLDATASIZE, SUB, PUSH0, LOG0 + u8::try_from(count).expect("at most four"), STOP]);
    }
    Bytes::from(asm.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, hex};

    /// The production logs recorded 2026-12-13 (`fixtures/recorded-logs.json`):
    /// per emitting contract, its logs in source order. Chainlink's ETH/USD
    /// and SVR ETH/USD aggregators, one price update each (`NewTransmission`,
    /// `NewRound`, `AnswerUpdated`: 1,312- and 1,344-byte transmissions, two
    /// and three topics), and the RedStone adapter's `ValueUpdate` (one topic,
    /// 96 bytes).
    fn recorded() -> Vec<(Address, Vec<Echo>)> {
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/recorded-logs.json")).expect("the fixture is JSON");
        let mut out: Vec<(Address, Vec<Echo>)> = Vec::new();
        for log in file["chainlink"].as_array().unwrap().iter().chain(file["redstone"].as_array().unwrap()) {
            let address: Address = log["address"].as_str().unwrap().parse().unwrap();
            let topics = log["topics"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().parse().unwrap()).collect();
            let data = Bytes::from(hex::decode(log["data"].as_str().unwrap()).unwrap());
            let echo = Echo { topics, data };
            match out.iter_mut().find(|(at, _)| *at == address) {
                Some((_, logs)) => logs.push(echo),
                None => out.push((address, vec![echo])),
            }
        }
        out
    }

    /// Law: the front's calldata for every recorded production log carries
    /// it back whole, topics and data byte for byte; so does a log of every
    /// topic count; more than four topics are refused.
    #[test]
    fn the_echo_calldata_carries_a_recorded_log_byte_for_byte() {
        let groups = recorded();
        assert_eq!(groups.iter().map(|(_, logs)| logs.len()).collect::<Vec<_>>(), [3, 3, 1]);
        for (_, logs) in &groups {
            for log in logs {
                assert_eq!(Echo::of_calldata(&log.calldata().unwrap()).as_ref(), Some(log));
            }
        }
        for n in 0..=4 {
            let log = Echo { topics: vec![B256::repeat_byte(0x11); n], data: Bytes::from(vec![0xab; 7]) };
            assert_eq!(Echo::of_calldata(&log.calldata().unwrap()), Some(log));
        }
        assert!(Echo { topics: vec![B256::ZERO; 5], data: Bytes::new() }.calldata().is_none());
        assert!(Echo::of_calldata(&[2, 0, 0]).is_none(), "shorter than its topics");
    }

    /// The front embeds the sender and the side address once each, and its
    /// jumps land on JUMPDESTs.
    #[test]
    fn the_front_names_its_sender_and_its_code_and_jumps_to_jumpdests() {
        let sender = address!("00000000000000000000000000000000ec40ec40");
        let contract = address!("e4aE88743c3834d0c492eAbC47384c84BcADC6a6");
        let code = front(sender, side_address(contract));
        let count = |needle: &[u8]| code.windows(needle.len()).filter(|w| *w == needle).count();
        assert_eq!(count(sender.as_slice()), 1);
        assert_eq!(count(side_address(contract).as_slice()), 1);
        let mut i = 0;
        while i < code.len() {
            let byte = code[i];
            if byte == op::PUSH2 && code.get(i + 3) == Some(&op::JUMPI) {
                let target = usize::from(u16::from_be_bytes([code[i + 1], code[i + 2]]));
                assert_eq!(code[target], op::JUMPDEST, "a jump at {i} lands on {target}");
            }
            i += match byte {
                0x60..=0x7f => 1 + usize::from(byte - 0x5f),
                _ => 1,
            };
        }
        assert_ne!(side_address(contract), contract);
    }

    /// A local anvil on a port it chose, stopped on drop (the end-to-end law
    /// needs a real EVM; CI has none, so the law is run by hand:
    /// `cargo test -p diorama-devnet echo -- --ignored`).
    struct Anvil {
        url: String,
        node: std::process::Child,
    }

    impl Anvil {
        fn start() -> Self {
            use std::io::BufRead;
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
            let tool = home.join(".foundry/bin/anvil");
            let mut node = std::process::Command::new(if tool.exists() { tool } else { "anvil".into() })
                .args(["--port", "0", "--no-mining"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("anvil starts");
            let mut lines = std::io::BufReader::new(node.stdout.take().unwrap()).lines();
            let port = loop {
                let line = lines.next().expect("anvil listened").unwrap();
                if let Some(at) = line.strip_prefix("Listening on ") {
                    break at.rsplit(':').next().unwrap().trim().to_string();
                }
            };
            std::thread::spawn(move || lines.for_each(drop));
            Self { url: format!("http://127.0.0.1:{port}"), node }
        }
    }

    impl Drop for Anvil {
        fn drop(&mut self) {
            let _ = self.node.kill();
            let _ = self.node.wait();
        }
    }

    /// Law, end to end on a real EVM, for each recorded production
    /// transaction: with the front installed at its contract's address, a
    /// read of the contract still runs its own code against its own storage
    /// (the code here answers its slot 0), and its echoed logs read back
    /// from that address with `eth_getLogs`, in source order, topics and
    /// data byte for byte.
    #[tokio::test]
    #[ignore = "needs a local anvil (foundry); run with --ignored"]
    async fn a_fronted_contract_reads_as_before_and_echoes_recorded_logs_byte_for_byte() {
        use alloy_primitives::U256;
        let anvil = Anvil::start();
        let rpc = diorama_anvil::Rpc::new(&anvil.url, std::time::Duration::from_secs(10)).unwrap();
        for (contract, recorded) in recorded() {
            // PUSH0 SLOAD PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN: its own slot 0.
            let code = diorama_anvil::Write::Code { address: contract, value: Bytes::from(hex!("5f545f5260205ff3")) };
            let word = diorama_anvil::Write::Storage { address: contract, slot: U256::ZERO, value: U256::from(0x2a) };
            diorama_anvil::apply_writes(&rpc, &[code, word], 2).await.unwrap();
            let before = rpc.call_latest(contract, &Bytes::new()).await.unwrap();

            let (owned, now) = install(&rpc, contract, SENDER).await.unwrap();
            assert!(now);
            let (again, now) = install(&rpc, contract, SENDER).await.unwrap();
            assert!(!now, "idempotent");
            assert_eq!(again, owned, "the same two code words, installed or found");
            assert_eq!(rpc.call_latest(contract, &Bytes::new()).await.unwrap(), before, "its own code, its own storage");

            emit(&rpc, contract, SENDER, &recorded).await.unwrap();
            rpc.anvil_mine(1).await.unwrap();
            let head = rpc.block_number().await.unwrap();
            let filter = alloy_rpc_types_eth::Filter::new().address(contract);
            let logs = rpc.logs_range(&filter, head, head).await.unwrap();
            let echoed: Vec<Echo> = logs.iter().map(|log| Echo::from(log.data())).collect();
            assert_eq!(echoed, recorded, "{contract}: the source's logs, in order, byte for byte");
            assert!(logs.iter().all(|log| log.address() == contract));
        }
    }
}
