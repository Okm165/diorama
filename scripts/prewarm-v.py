#!/usr/bin/env python3
"""prewarm-v.py <place-file>: the shell lines that replay daloc's HyperEVM reads on anvil-v.

anvil-v forks HyperEVM at a pin and fetches every state slot it has not read yet from the
fork source, one at a time (~0.45 s each, 2026-12-21), and it mines nothing while it serves
such a read: a batch of 10 cold reads stopped its 1 s blocks for 3.8 s, and a consumer test deployment's
bring-up (16:35Z) stopped them for 270 s. A slot fetched once is cached for the fork's
life (the fork's state at the pin never changes), so replaying daloc's reads once after the
epoch makes every later daloc start read warm state.

The reads are daloc's own, from its place file (daloc/config/chains/hyperevm.toml, or a
deployment directory's chains/hyperevm.toml): every outside address's account (balance,
nonce, code), each asset token's supply, each lender's reserve data and configuration per
asset, each feed's latest round, each sale pool's slot0 and liquidity, and the sale's quote
ladder exactly as daloc asks it (endpoints/uniswap-v3/src/session.rs: `sizes` quotes of one
whole token doubling, QuoterV2 quoteExactInputSingle), which touches the ticks daloc's
quotes cross. daloc's own contracts are deployed on the fork, so their state is local.

Output: one POSIX sh line per read, run inside the anvil-v container (cast at 127.0.0.1).
A read that reverts still warmed what it touched, so failures are ignored per line.
"""
import re
import sys
import tomllib

ADDRESS = re.compile(r"^0x[0-9a-fA-F]{40}$")


def addresses(value, found):
    """Every address-shaped string in the file, in first-seen order."""
    if isinstance(value, dict):
        for item in value.values():
            addresses(item, found)
    elif isinstance(value, list):
        for item in value:
            addresses(item, found)
    elif isinstance(value, str) and ADDRESS.match(value) and value.lower() not in found:
        found[value.lower()] = value


def lines(place):
    own = {place.get(key, "").lower() for key in ("journal", "executor", "factory", "vault_factory")}
    found = {}
    addresses(place, found)
    out = []
    for low, address in found.items():
        if low in own:
            continue
        out += [f"cast balance {address}", f"cast nonce {address}", f"cast code {address}"]
    tokens = {asset["inst"]: asset["token"] for asset in place.get("asset", [])}
    for token in tokens.values():
        out.append(f'cast call {token} "totalSupply()(uint256)"')
        out.append(f'cast call {token} "decimals()(uint8)"')
    for lender in place.get("lender", []):
        aave = lender.get("aave-v3")
        if not aave:
            continue
        for inst in sorted({aave.get("debt"), *aave.get("collateral", [])} - {None}):
            if inst in tokens:
                out.append(f'cast call {aave["pool"]} "getReserveData(address)" {tokens[inst]}')
                out.append(f'cast call {aave["pool"]} "getConfiguration(address)" {tokens[inst]}')
        for feed in aave.get("feed", []):
            out.append(f'cast call {feed["feed"]} "latestRoundData()"')
    for sale in place.get("sale", []):
        uni = sale.get("uniswap-v3")
        if not uni or sale.get("inst") not in tokens or uni.get("pays") not in tokens:
            continue
        sold, paid = tokens[sale["inst"]], tokens[uni["pays"]]
        out.append(f'cast call {uni["pool"]} "slot0()"')
        out.append(f'cast call {uni["pool"]} "liquidity()(uint128)"')
        out.append(f'D=$(cast call {sold} "decimals()(uint8)")')
        for k in range(int(uni.get("sizes", 0))):
            out.append(
                f'cast call {uni["quoter"]} '
                f'"quoteExactInputSingle((address,address,uint256,uint24,uint160))" '
                f'"({sold},{paid},$(cast parse-units {1 << k} "$D"),{int(uni["fee"])},0)"'
            )
    return [f"{line} >/dev/null 2>&1 || true" if not line.startswith("D=") else line for line in out]


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: prewarm-v.py <daloc place file: chains/hyperevm.toml>")
    with open(sys.argv[1], "rb") as handle:
        place = tomllib.load(handle)
    print("\n".join(lines(place)))


if __name__ == "__main__":
    main()
