#!/usr/bin/env bash
# anvil-v's chain shape, as rendered (`kubectl kustomize` of the venue overlay).
#
# Its block gas limit, read from the chain at the pin, run against a local
# anvil standing in for the fork source, whose last blocks are HyperEVM's
# shape: small blocks at 3M gas and one big block at 30M among them.
#
#   1. the limit is the largest among the blocks up to the pin (the big
#      blocks'), and it is persisted;
#   2. a source that cannot be read keeps the value read before;
#   3. a source that cannot be read with nothing read before refuses to boot.
#
# Its finality: an anvil given the rendered `--slots-in-an-epoch` answers
# `safe` and `finalized` with its head, as HyperEVM does.
#
# The test substitutes the state directory and the source's URL; the rule is
# the rendered script's. Needs anvil and cast (foundry) on PATH or in
# ~/.foundry/bin.
set -euo pipefail
# $1: the tree to render (config-lint passes its generated one, which has the
# anvil start values a fresh checkout lacks); this checkout by default.
cd "${1:-$(dirname "${BASH_SOURCE[0]}")/..}"
PATH="$PATH:$HOME/.foundry/bin"

fail() { echo "anvil-chain: FAIL: $*" >&2; exit 1; }
# stand_in <anvil args...>: start a stand-in anvil and wait until it answers,
# setting anvil_url and anvil_pid. Its port is one the kernel reports free (a
# bind to port 0), never a random guess: a guessed port met another process
# (the gate of cabaedb, 22 Dec: 'exited before it answered'). An anvil that
# exits before it answers lost a race for its port, so another free port is
# tried, 8 times. An answer counts only if this anvil is still alive after
# it, so another process on the port is never taken for it. Waits up to 60 s
# for each anvil to listen (it was 5 s, then on regardless: the gate of
# 1a8dae4).
pids=""
trap 'kill $pids 2>/dev/null || true' EXIT
stand_in() {
  local _try _ port
  for _try in $(seq 8); do
    port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
    anvil --port "$port" --silent --no-mining "$@" >/dev/null 2>&1 &
    anvil_pid=$! anvil_url="http://127.0.0.1:$port"
    pids="$pids $anvil_pid"
    for _ in $(seq 600); do
      kill -0 "$anvil_pid" 2>/dev/null || continue 2
      if cast chain-id --rpc-url "$anvil_url" >/dev/null 2>&1; then
        sleep 0.2
        kill -0 "$anvil_pid" 2>/dev/null && return 0
        continue 2
      fi
      sleep 0.1
    done
    fail "the stand-in anvil at $anvil_url did not answer within 60 s"
  done
  fail "no stand-in anvil came up on 8 free ports (each exited before it answered)"
}
command -v anvil >/dev/null && command -v cast >/dev/null || fail "anvil and cast are needed"

script=$(kubectl kustomize k8s/overlays/diorama-venue | python3 -I -c '
import sys, yaml
for d in yaml.safe_load_all(sys.stdin):
    if d and d["kind"] == "Deployment" and d["metadata"]["name"] == "anvil-v":
        print(d["spec"]["template"]["spec"]["containers"][0]["args"][0])
')
segment=$(echo "$script" | sed -n '/# The block gas limit, read/,/# The gas limit read ends here./{/ends here/!p}')
[ -n "$segment" ] || fail "no gas-limit segment in the rendered anvil-v"
slots=$(echo "$script" | sed -n 's/.*--slots-in-an-epoch \([0-9]*\).*/\1/p' | head -1)
[ -n "$slots" ] || fail "the rendered anvil-v names no --slots-in-an-epoch (anvil's default puts safe 32 blocks back)"

stand_in
url=$anvil_url
# 100 blocks: small blocks, one big one 40 blocks before the head.
cast rpc --rpc-url "$url" anvil_setBlockGasLimit 0x2dc6c0 >/dev/null
cast rpc --rpc-url "$url" anvil_mine 0x3c >/dev/null
cast rpc --rpc-url "$url" anvil_setBlockGasLimit 0x1c9c380 >/dev/null
cast rpc --rpc-url "$url" anvil_mine 0x1 >/dev/null
cast rpc --rpc-url "$url" anvil_setBlockGasLimit 0x2dc6c0 >/dev/null
cast rpc --rpc-url "$url" anvil_mine 0x27 >/dev/null
pin=$(cast block-number --rpc-url "$url")

run() { # run <state dir> <source url>: the segment's output and status, then the limit it chose
  local rc=0
  ( PIN=$pin EVM_FORK_URL=$2 sh -c "$(echo "$segment" | sed "s#/state#$1#g"); echo \"chosen=\$GAS_LIMIT\"" ) > "$1/out" 2>&1 || rc=$?
  echo "rc=$rc" >> "$1/out"
}

dir=$(mktemp -d)
run "$dir" "$url"
grep -q '^chosen=30000000$' "$dir/out" || fail "the big blocks' limit was not chosen: $(cat "$dir/out")"
[ "$(cat "$dir/gas-limit")" = 30000000 ] || fail "the limit read was not persisted"
run "$dir" "http://127.0.0.1:1"
grep -q '^chosen=30000000$' "$dir/out" || fail "an unreadable source did not keep the limit read before: $(cat "$dir/out")"
rm -f "$dir/gas-limit"
run "$dir" "http://127.0.0.1:1"
grep -q '^rc=1$' "$dir/out" || fail "an unreadable source with nothing read before booted: $(cat "$dir/out")"
rm -rf "$dir"

stand_in --slots-in-an-epoch "$slots"
final=$anvil_url
cast rpc --rpc-url "$final" anvil_mine 0x5 >/dev/null
tags="$(cast block latest --field number --rpc-url "$final") $(cast block safe --field number --rpc-url "$final") $(cast block finalized --field number --rpc-url "$final")"
[ "$tags" = "5 5 5" ] || fail "latest, safe, finalized read $tags with --slots-in-an-epoch $slots: HyperEVM is final at its head"
echo "anvil chain: anvil-v takes HyperEVM's big-block limit read at the pin, keeps it through an unreadable source, refuses to boot with none, and is final at its head"
