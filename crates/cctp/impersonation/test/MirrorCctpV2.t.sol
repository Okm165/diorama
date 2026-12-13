// SPDX-License-Identifier: MIT
pragma solidity 0.8.24;

import {MirrorCctpV2} from "../src/MirrorCctpV2.sol";

/// The wire-format pins: every offset below is what the off-chain relay's
/// decoder reads (its own header/body constants). A drift here is a message
/// the relay rejects as malformed — the failure the mirror already paid for
/// once. Plain `require`s: no forge-std, no network, no cheatcodes.
contract MirrorCctpV2LayoutTest {
    MirrorCctpV2 private cctp;

    function setUp() public {
        cctp = new MirrorCctpV2();
        uint32[] memory domains = new uint32[](1);
        bytes32[] memory messengers = new bytes32[](1);
        domains[0] = 19;
        messengers[0] = bytes32(uint256(uint160(0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d)));
        cctp.initialize(0, address(0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48), address(0xBEEF), domains, messengers);
    }

    function test_versionSurface() public view {
        require(cctp.version() == 1, "version");
        require(cctp.messageBodyVersion() == 1, "body version");
        require(cctp.localDomain() == 0, "domain");
        require(cctp.localMessageTransmitter() == address(cctp), "transmitter");
        require(cctp.minFee() == 0, "minFee");
        require(cctp.signatureThreshold() == 1, "threshold");
        require(
            cctp.remoteTokenMessengers(19)
                == bytes32(uint256(uint160(0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d))),
            "peer"
        );
    }

    function test_messageLayoutIsV2() public view {
        bytes memory message = cctp.buildMessage(
            bytes32(uint256(7)),
            19,
            bytes32(uint256(uint160(0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d))),
            bytes32(uint256(uint160(0xf7230f56DFa8F9851B83cA67776dBaC1e4a5C3Be))),
            0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48,
            434644924,
            bytes32(uint256(uint160(0x90CE8b7982499ac8e0FfE2EC20D656Bd78F976b3))),
            71173,
            71173,
            bytes32(0),
            1000,
            1000,
            new bytes(0)
        );
        require(message.length == 376, "length");
        require(uint32(uint256(_word(message, 0)) >> 224) == 1, "header.version");
        require(uint32(uint256(_word(message, 4)) >> 224) == 0, "header.sourceDomain");
        require(uint32(uint256(_word(message, 8)) >> 224) == 19, "header.destinationDomain");
        require(_word(message, 12) == bytes32(uint256(7)), "header.nonce");
        require(
            address(uint160(uint256(_word(message, 44)))) == address(cctp),
            "header.sender"
        );
        require(
            address(uint160(uint256(_word(message, 76)))) == 0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d,
            "header.recipient"
        );
        require(uint32(uint256(_word(message, 140)) >> 224) == 1000, "header.minFinality");
        require(uint32(uint256(_word(message, 144)) >> 224) == 1000, "header.finalityExecuted");
        require(uint32(uint256(_word(message, 148)) >> 224) == 1, "body.version");
        require(
            address(uint160(uint256(_word(message, 152)))) == 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48,
            "body.burnToken"
        );
        require(
            address(uint160(uint256(_word(message, 184)))) == 0xf7230f56DFa8F9851B83cA67776dBaC1e4a5C3Be,
            "body.mintRecipient"
        );
        require(uint256(_word(message, 216)) == 434644924, "body.amount");
        require(
            address(uint160(uint256(_word(message, 248)))) == 0x90CE8b7982499ac8e0FfE2EC20D656Bd78F976b3,
            "body.messageSender"
        );
        require(uint256(_word(message, 280)) == 71173, "body.maxFee");
        require(uint256(_word(message, 312)) == 71173, "body.feeExecuted");
        require(uint256(_word(message, 344)) == 0, "body.expiration");
    }

    /// The hook lane's layout: a hook burn appends `hookData` verbatim after the
    /// 228-byte body (offset 376), and the header's `destinationCaller` word is
    /// where the delivery guard reads it (offset 108). The protocol's
    /// `ProofExecutor.depositForBurnWithHook` + `RecoveryHookWrapper` depend on
    /// both offsets; the live production contract serves them, so the fallback
    /// must too.
    function test_hookBurnAppendsHookDataAt376() public view {
        bytes memory hook = hex"deadbeefcafe";
        bytes32 caller = bytes32(uint256(uint160(0x000000000000000000000000000000000000dEaD)));
        bytes memory message = cctp.buildMessage(
            bytes32(uint256(8)),
            19,
            bytes32(uint256(uint160(0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d))),
            bytes32(uint256(uint160(0xf7230f56DFa8F9851B83cA67776dBaC1e4a5C3Be))),
            0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48,
            1_000_000,
            bytes32(uint256(uint160(0x90CE8b7982499ac8e0FfE2EC20D656Bd78F976b3))),
            0,
            0,
            caller,
            1000,
            1000,
            hook
        );
        require(message.length == 376 + hook.length, "hook length");
        require(_word(message, 108) == caller, "header.destinationCaller");
        for (uint256 i = 0; i < hook.length; i++) {
            require(message[376 + i] == hook[i], "hook data");
        }
    }

    function _word(bytes memory data, uint256 offset) private pure returns (bytes32 out) {
        require(offset + 32 <= data.length, "read");
        assembly {
            out := mload(add(add(data, 0x20), offset))
        }
    }
}

/// The delivery-path facts a production client relies on, exercised end to
/// end: a burn through **both** entry points moves the token; a message
/// naming a `destinationCaller` is consumable only by that caller; a delivery
/// credits the recipient `amount - feeExecuted` once, and a used nonce, an
/// attester outside the enabled set, a message for another domain and a fee
/// that leaves nothing are each refused with the contract's own reason.
///
/// This contract uses the cheatcodes the flow needs (`sign`, `prank`, `addr`
/// and the log recorder) and nothing else — no forge-std. The token is a
/// five-function stand-in for the six `IERC20` calls the contract makes.
interface Vm {
    struct Log {
        bytes32[] topics;
        bytes data;
        address emitter;
    }

    function prank(address sender) external;
    function sign(uint256 privateKey, bytes32 digest) external returns (uint8 v, bytes32 r, bytes32 s);
    function addr(uint256 privateKey) external returns (address);
    function recordLogs() external;
    function getRecordedLogs() external returns (Log[] memory);
}

contract TestToken {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        allowance[from][msg.sender] -= amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

contract MirrorCctpV2DeliveryTest {
    Vm private constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 private constant ATTESTER_KEY = 0xA11CE;

    MirrorCctpV2 private cctp;
    TestToken private token;

    function setUp() public {
        cctp = new MirrorCctpV2();
        token = new TestToken();
        uint32[] memory domains = new uint32[](1);
        bytes32[] memory messengers = new bytes32[](1);
        domains[0] = 19;
        messengers[0] = bytes32(uint256(uint160(address(this))));
        cctp.initialize(0, address(token), address(this), domains, messengers);
        cctp.enableAttester(VM.addr(ATTESTER_KEY));
        token.mint(address(this), 1_000_000);
        token.approve(address(cctp), type(uint256).max);
    }

    /// Both burn entry points exist and move the token: the plain one and the
    /// hook one the protocol's `ProofExecutor` calls for the recovery lane.
    function test_both_burnEntryPointsPullTheToken() public {
        uint64 first = cctp.depositForBurn(1_000, 19, _recipient(), address(token), bytes32(0), 0, 2000);
        uint64 second =
            cctp.depositForBurnWithHook(2_000, 19, _recipient(), address(token), bytes32(0), 0, 2000, hex"deadbeef");
        require(second == first + 1, "hook burn nonce");
        require(token.balanceOf(address(cctp)) == 3_000, "burns pulled");
        require(token.balanceOf(address(this)) == 997_000, "caller debited");
    }

    /// A message naming a `destinationCaller` may be consumed only by it, with
    /// a valid attestation — the production order (attestation first, then the
    /// caller guard), measured on the live contract.
    function test_destinationCallerIsTheOnlyConsumer() public {
        address designated = VM.addr(0xB0B);
        bytes32 nonce = bytes32(uint256(9));
        bytes memory message = cctp.buildMessage(
            nonce,
            0, // destination domain: this chain
            bytes32(uint256(uint160(address(cctp)))), // recipient: the local transmitter
            _recipient(),
            address(token),
            1_000,
            bytes32(uint256(uint160(address(this)))),
            0,
            0,
            bytes32(uint256(uint160(designated))),
            2000,
            2000,
            new bytes(0)
        );
        (uint8 v, bytes32 r, bytes32 s) = VM.sign(ATTESTER_KEY, keccak256(message));
        bytes memory attestation = abi.encodePacked(r, s, v);
        // The mirror's payout is the balance the opposite lane burned into the
        // contract; this test seeds it directly.
        token.mint(address(cctp), 1_000);

        address stranger = VM.addr(0xBAD);
        VM.prank(stranger);
        (bool refused,) = address(cctp).call(abi.encodeWithSignature("receiveMessage(bytes,bytes)", message, attestation));
        require(!refused, "a non-designated caller must be refused");

        VM.prank(designated);
        require(cctp.receiveMessage(message, attestation), "the designated caller delivers");
        require(cctp.usedNonces(nonce), "nonce consumed");
    }

    /// The fee words of a burn as the contract emits it: `maxFee` (offset 280)
    /// is the caller's cap, and `feeExecuted` (offset 312) carries that same
    /// cap. It is a placeholder no delivery uses: the off-chain attester
    /// replaces the word, on the message it signs, with the schedule's fee at
    /// the threshold it executes, at most the cap (the relay's `fee_executed`).
    /// Circle's CCTP technical guide, "Message body" (read 2026-12-13): both
    /// are amounts "specified in units of `burnToken`", at body offsets 132
    /// and 164 (148 bytes of header before them here).
    function test_aBurnEmitsItsCapWhereTheAttesterWritesTheFee() public {
        VM.recordLogs();
        cctp.depositForBurn(100_000, 19, _recipient(), address(token), bytes32(0), 250, 1000);
        Vm.Log[] memory logs = VM.getRecordedLogs();
        require(logs.length == 1, "one MessageSent");
        require(logs[0].emitter == address(cctp), "emitter");
        require(logs[0].topics[0] == keccak256("MessageSent(bytes)"), "topic");
        bytes memory message = abi.decode(logs[0].data, (bytes));
        require(message.length == 376, "length");
        require(_uintAt(message, 216) == 100_000, "body.amount");
        require(_uintAt(message, 280) == 250, "body.maxFee is the caller's cap");
        require(_uintAt(message, 312) == 250, "body.feeExecuted is emitted as the cap");
    }

    /// D22. A delivery credits `amount - feeExecuted`, the fee an amount of
    /// the burn token taken once: a gross 1,000,000,000 micro with 200,000
    /// executed under a 500,000 cap credits the recipient 999,800,000, and the
    /// fee stays in the contract (the mirror pays out what it holds; it mints
    /// nothing). The same message again is refused as a used nonce and moves
    /// nothing.
    function test_aDeliveryCreditsAmountLessTheExecutedFeeOnce() public {
        bytes memory message = _inbound(bytes32(uint256(21)), 0, 1_000_000_000, 500_000, 200_000);
        bytes memory attestation = _attest(ATTESTER_KEY, message);
        token.mint(address(cctp), 1_000_000_000);
        address recipient = address(uint160(uint256(_recipient())));
        require(token.balanceOf(recipient) == 0, "recipient starts empty");

        require(cctp.receiveMessage(message, attestation), "delivered");
        require(token.balanceOf(recipient) == 999_800_000, "recipient credited amount - feeExecuted");
        require(token.balanceOf(address(cctp)) == 200_000, "the executed fee stays in the contract");
        require(cctp.usedNonces(bytes32(uint256(21))), "nonce consumed");

        _refused(message, attestation, "MirrorCctpV2: nonce used");
        require(token.balanceOf(recipient) == 999_800_000, "a second delivery credits nothing");
        require(token.balanceOf(address(cctp)) == 200_000, "and pays nothing out");
    }

    /// A signature by a key outside the enabled attester set is refused, and
    /// the nonce stays unused: the same message under the enabled attester's
    /// signature still delivers.
    function test_anAttesterOutsideTheEnabledSetIsRefused() public {
        bytes memory message = _inbound(bytes32(uint256(22)), 0, 1_000, 0, 0);
        token.mint(address(cctp), 1_000);
        _refused(message, _attest(0xBADA77E57E2, message), "MirrorCctpV2: attester");
        require(!cctp.usedNonces(bytes32(uint256(22))), "a refused delivery consumes no nonce");
        require(token.balanceOf(address(uint160(uint256(_recipient())))) == 0, "and credits nothing");
        require(cctp.receiveMessage(message, _attest(ATTESTER_KEY, message)), "the enabled attester delivers");
    }

    /// Domains are checked on both lanes. Inbound: a validly attested message
    /// whose destination domain is not this chain's is refused. Outbound: a
    /// burn to this chain's own domain, or to a domain with no peer messenger,
    /// is refused and pulls no token.
    function test_aWrongDomainIsRefusedOnBothLanes() public {
        bytes memory message = _inbound(bytes32(uint256(23)), 19, 1_000, 0, 0);
        token.mint(address(cctp), 1_000);
        _refused(message, _attest(ATTESTER_KEY, message), "MirrorCctpV2: destination domain");
        require(!cctp.usedNonces(bytes32(uint256(23))), "nonce unused");

        _burnRefused(1_000, 0, 0, "MirrorCctpV2: same domain");
        _burnRefused(1_000, 7, 0, "MirrorCctpV2: no peer messenger");
        require(token.balanceOf(address(this)) == 1_000_000, "a refused burn pulls nothing");
    }

    /// The fee bounds the contract itself holds: a burn's cap must be below
    /// its amount, and a delivery whose executed fee would leave nothing is
    /// refused. The cap `feeExecuted <= maxFee` is the attester's to hold (it
    /// writes the fee); this contract reads no `maxFee` on delivery.
    function test_feeBoundsAreHeldAtTheBurnAndAtTheDelivery() public {
        _burnRefused(1_000, 19, 1_000, "MirrorCctpV2: maxFee");
        bytes memory message = _inbound(bytes32(uint256(24)), 0, 1_000, 1_000, 1_000);
        token.mint(address(cctp), 1_000);
        _refused(message, _attest(ATTESTER_KEY, message), "MirrorCctpV2: fee");
        require(token.balanceOf(address(uint160(uint256(_recipient())))) == 0, "nothing credited");
    }

    /// An inbound message for `_recipient()` from domain 19's lane, naming no
    /// destination caller, executed at the finalized threshold.
    function _inbound(bytes32 nonce, uint32 destinationDomain, uint256 amount, uint256 maxFee, uint256 feeExecuted)
        private
        returns (bytes memory)
    {
        return cctp.buildMessage(
            nonce,
            destinationDomain,
            bytes32(uint256(uint160(address(cctp)))),
            _recipient(),
            address(token),
            amount,
            bytes32(uint256(uint160(address(this)))),
            maxFee,
            feeExecuted,
            bytes32(0),
            2000,
            2000,
            new bytes(0)
        );
    }

    /// The 65-byte `r ‖ s ‖ v` attestation of `message` under `key`.
    function _attest(uint256 key, bytes memory message) private returns (bytes memory) {
        (uint8 v, bytes32 r, bytes32 s) = VM.sign(key, keccak256(message));
        return abi.encodePacked(r, s, v);
    }

    /// The delivery reverts with exactly `reason`.
    function _refused(bytes memory message, bytes memory attestation, string memory reason) private {
        (bool ok, bytes memory ret) =
            address(cctp).call(abi.encodeWithSignature("receiveMessage(bytes,bytes)", message, attestation));
        require(!ok, "the delivery must be refused");
        require(keccak256(bytes(_reason(ret))) == keccak256(bytes(reason)), _reason(ret));
    }

    /// A burn of `amount` to `destinationDomain` capped at `maxFee` reverts
    /// with exactly `reason`.
    function _burnRefused(uint256 amount, uint32 destinationDomain, uint256 maxFee, string memory reason) private {
        (bool ok, bytes memory ret) = address(cctp).call(
            abi.encodeWithSignature(
                "depositForBurn(uint256,uint32,bytes32,address,bytes32,uint256,uint32)",
                amount,
                destinationDomain,
                _recipient(),
                address(token),
                bytes32(0),
                maxFee,
                uint32(2000)
            )
        );
        require(!ok, "the burn must be refused");
        require(keccak256(bytes(_reason(ret))) == keccak256(bytes(reason)), _reason(ret));
    }

    /// The string of an `Error(string)` revert.
    function _reason(bytes memory ret) private pure returns (string memory) {
        require(ret.length >= 68 && bytes4(ret) == 0x08c379a0, "not an Error(string) revert");
        bytes memory encoded = new bytes(ret.length - 4);
        for (uint256 i = 4; i < ret.length; i++) {
            encoded[i - 4] = ret[i];
        }
        return abi.decode(encoded, (string));
    }

    function _uintAt(bytes memory data, uint256 offset) private pure returns (uint256 out) {
        require(offset + 32 <= data.length, "read");
        assembly {
            out := mload(add(add(data, 0x20), offset))
        }
    }

    function _recipient() private returns (bytes32) {
        return bytes32(uint256(uint160(VM.addr(0xFEE))));
    }
}
