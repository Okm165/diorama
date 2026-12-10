#!/usr/bin/env bash
# The anvil containers' memory watch, run as rendered (`kubectl kustomize` of
# each overlay), against a fake anvil and a fake cgroup:
#
#   1. anonymous memory over the unit's share of the limit: the watcher stops
#      anvil with SIGTERM, anvil writes its dump and exits, the script exits 0
#      (the container restarts from the dump) and says so in one line;
#   2. under it: nothing fires, and the pod's SIGTERM still reaches anvil (it
#      dumps) and the script exits with anvil's status;
#   3. anvil's log reaches the pod without colour (the container sets
#      NO_COLOR) and without its per-RPC-method lines, in the format anvil
#      writes them under RUST_LOG (`<time>  INFO node::user: eth_call`,
#      measured 2026-12-10) and bare; a mined block's and transaction's lines
#      stay. Under a RUST_LOG that asks for debug the method lines are kept,
#      as DEBUG lines.
#
# The fake anvil writes `dump` when it is sent SIGTERM, as anvil writes its
# state file. The test substitutes only the cgroup's directory.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

fail() { echo "anvil-watch: FAIL: $*" >&2; exit 1; }

script_of() { # script_of <overlay> <deployment>: the anvil container's tail, from its launch
  kubectl kustomize "k8s/overlays/$1" | python3 -I -c '
import sys, yaml
for d in yaml.safe_load_all(sys.stdin):
    if d and d["kind"] == "Deployment" and d["metadata"]["name"] == sys.argv[1]:
        body = d["spec"]["template"]["spec"]["containers"][0]["args"][0]
        print(body[body.index("# anvil runs as the shell'"'"'s child"):])
' "$2"
}

run_case() { # run_case <overlay> <deployment> <anon bytes> <external TERM: 0|1> [RUST_LOG] -> sets OUT, RC, DIR
  DIR=$(mktemp -d)
  mkdir -p "$DIR/bin" "$DIR/cgroup"
  cat > "$DIR/bin/anvil" <<'EOF'
#!/bin/sh
trap 'echo dumped > "$FAKE_DIR/dump"; exit 0' TERM
echo "args: $*"
t=2026-12-10T01:43:31.240330Z
printf '%s  INFO node::user: eth_call\n%s  INFO node::user: anvil_setStorageAt\neth_getLogs\n' "$t" "$t"
printf '%s  INFO node::user:     Block Number: 53482877\n' "$t"
printf '%s  INFO node::user:     Transaction: 0xabc\n%s  INFO node::user:     Error: reverted with: EvmError: Revert\n' "$t" "$t"
while :; do sleep 1; done
EOF
  chmod +x "$DIR/bin/anvil"
  echo 1000000 > "$DIR/cgroup/memory.max"
  printf 'anon %s\nfile 5\n' "$3" > "$DIR/cgroup/memory.stat"
  script_of "$1" "$2" | sed "s#/sys/fs/cgroup#$DIR/cgroup#g" > "$DIR/watch.sh"
  (
    export PATH="$DIR/bin:$PATH" FAKE_DIR="$DIR" MEMORY_STOP_AT_PERCENT=85 MEMORY_CHECK_SECS=1 \
      EVM_URL=x EVM_FORK_URL=x PIN=1 EVM_CHAIN_ID=1 RUST_LOG="${5:-warn}"
    sh "$DIR/watch.sh" > "$DIR/out" 2>&1 &
    pid=$!
    if [ "$4" = 1 ]; then sleep 3; kill -TERM "$pid"; fi
    for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
    kill -0 "$pid" 2>/dev/null && { kill -KILL "$pid"; echo hung >> "$DIR/out"; }
    wait "$pid"; echo "rc=$?" >> "$DIR/out"
  ) || true
  OUT=$(cat "$DIR/out")
}

for pair in diorama-mainnet:anvil-t diorama-venue:anvil-v; do
  overlay=${pair%:*} deploy=${pair#*:}
  run_case "$overlay" "$deploy" 900000 0
  [ -f "$DIR/dump" ] || fail "$deploy over its share: anvil was not stopped cleanly (no dump): $OUT"
  grep -q "memory watch: anonymous memory 900000 B is over 85%" <<<"$OUT" || fail "$deploy: no line when it fires: $OUT"
  grep -q '^rc=0$' <<<"$OUT" || fail "$deploy: the script must exit 0 after a clean stop: $OUT"
  rm -rf "$DIR"
  run_case "$overlay" "$deploy" 100000 1
  rendered=$(kubectl kustomize "k8s/overlays/$overlay")
  grep -q 'name: NO_COLOR' <<<"$rendered" || fail "$deploy: the anvil container does not set NO_COLOR"
  grep -E -q '(INFO node::user: |^)(eth_call|anvil_setStorageAt|eth_getLogs)$' <<<"$OUT" && fail "$deploy: a per-RPC-method line reached the log: $OUT"
  grep -q 'Block Number: 53482877' <<<"$OUT" || fail "$deploy: a mined block's line was dropped: $OUT"
  grep -q 'Transaction: 0xabc' <<<"$OUT" && grep -q 'reverted with' <<<"$OUT" || fail "$deploy: a mined transaction's lines were dropped: $OUT"
  [ -f "$DIR/dump" ] || fail "$deploy: the pod's SIGTERM did not reach anvil: $OUT"
  grep -q 'memory watch' <<<"$OUT" && fail "$deploy under its share: the watcher fired: $OUT"
  grep -q 'hung' <<<"$OUT" && fail "$deploy: the script did not end after anvil did: $OUT"
  rm -rf "$DIR"
  run_case "$overlay" "$deploy" 100000 1 "warn,node=debug"
  grep -q "2026-12-10T01:43:31.240330Z  DEBUG node::user: eth_call" <<<"$OUT" && grep -q 'DEBUG node::user: eth_getLogs' <<<"$OUT" || fail "$deploy: under a debug RUST_LOG the method lines are not kept as DEBUG: $OUT"
  grep -E -q 'INFO node::user: (eth_call|anvil_setStorageAt)$' <<<"$OUT" && fail "$deploy: a method line stayed INFO under debug: $OUT"
  grep -q 'INFO node::user:     Block Number: 53482877' <<<"$OUT" || fail "$deploy: a block line left INFO under debug: $OUT"
  rm -rf "$DIR"
done
echo "anvil watch: both anvils stop cleanly over their share, forward the pod's SIGTERM under it, and log without colour; per-RPC-method lines are DEBUG, dropped unless RUST_LOG asks for debug"
