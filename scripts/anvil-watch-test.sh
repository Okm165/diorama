#!/usr/bin/env bash
# The anvil containers' memory watch, run as rendered (`kubectl kustomize` of
# each overlay), against a fake anvil and a fake cgroup:
#
#   1. anonymous memory over the unit's share of the limit: the watcher stops
#      anvil with SIGTERM, anvil writes its dump and exits, the script exits 0
#      (the container restarts from the dump) and says so in one line;
#   2. under it: nothing fires, and the pod's SIGTERM still reaches anvil (it
#      dumps) and the script exits with anvil's status;
#   3. anvil's log reaches the pod without colour and without the lines that
#      are only an RPC method name; a mined transaction's lines stay.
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

run_case() { # run_case <overlay> <deployment> <anon bytes> <external TERM: 0|1> -> sets OUT, RC, DIR
  DIR=$(mktemp -d)
  mkdir -p "$DIR/bin" "$DIR/cgroup"
  cat > "$DIR/bin/anvil" <<'EOF'
#!/bin/sh
trap 'echo dumped > "$FAKE_DIR/dump"; exit 0' TERM
echo "args: $*"
printf 'eth_call\nanvil_setStorageAt\n    Transaction: 0xabc\n    Error: reverted with: EvmError: Revert\n'
while :; do sleep 1; done
EOF
  chmod +x "$DIR/bin/anvil"
  echo 1000000 > "$DIR/cgroup/memory.max"
  printf 'anon %s\nfile 5\n' "$3" > "$DIR/cgroup/memory.stat"
  script_of "$1" "$2" | sed "s#/sys/fs/cgroup#$DIR/cgroup#g" > "$DIR/watch.sh"
  (
    export PATH="$DIR/bin:$PATH" FAKE_DIR="$DIR" MEMORY_STOP_AT_PERCENT=85 MEMORY_CHECK_SECS=1 \
      EVM_URL=x EVM_FORK_URL=x PIN=1 EVM_CHAIN_ID=1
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
  grep -q -- '--color never' <<<"$OUT" || fail "$deploy: anvil is not started with --color never: $OUT"
  grep -qx 'eth_call' <<<"$OUT" && fail "$deploy: a bare RPC method name reached the log: $OUT"
  grep -q 'Transaction: 0xabc' <<<"$OUT" && grep -q 'reverted with' <<<"$OUT" || fail "$deploy: a mined transaction's lines were dropped: $OUT"
  [ -f "$DIR/dump" ] || fail "$deploy: the pod's SIGTERM did not reach anvil: $OUT"
  grep -q 'memory watch' <<<"$OUT" && fail "$deploy under its share: the watcher fired: $OUT"
  grep -q 'hung' <<<"$OUT" && fail "$deploy: the script did not end after anvil did: $OUT"
  rm -rf "$DIR"
done
echo "anvil watch: both anvils stop cleanly over their share, forward the pod's SIGTERM under it, and log without colour or bare method names"
