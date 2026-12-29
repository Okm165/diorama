#!/usr/bin/env bash
# The anvil containers' memory watch, run as rendered (`kubectl kustomize` of
# each overlay), against a fake anvil and a fake cgroup:
#
#   1. anonymous memory over the unit's share of the limit: the watcher stops
#      anvil with SIGTERM, anvil writes its dump and exits, the script exits 0
#      (the container restarts from the dump) and says so in one line;
#   2. under it: nothing fires, and the pod's SIGTERM still reaches anvil (it
#      dumps) and the script exits with anvil's status;
#   3. before either stop, block production is held: the engine is paused
#      (and V's own interval miner set to 0) before anvil is sent SIGTERM, and
#      `/state/.engine-held` says this run paused it; the next run, once anvil
#      answers, resumes the engine and removes the mark; an engine an operator
#      had already halted is neither paused nor resumed (measured 2026-12-17: a
#      block mined during T's exit dump was re-mined after the restart with
#      another hash, and DALOC's journal source halted on the changed block);
#   4. anvil's log reaches the pod without colour (the container sets
#      NO_COLOR) and without its per-RPC-method lines, in the format anvil
#      writes them under RUST_LOG (`<time>  INFO node::user: eth_call`,
#      measured 2026-12-10) and bare; a mined block's and transaction's lines
#      stay. Under a RUST_LOG that asks for debug the method lines are kept,
#      as DEBUG lines.
#
# The fake anvil writes `dump` when it is sent SIGTERM, as anvil writes its
# state file; a fake `cast` answers a still head and records `rpc` calls; a fake
# engine records each request and answers `/status` with `$DIR/halted`. Every
# effect lands in `$DIR/events` in order. The test substitutes the cgroup's
# directory, `/state` and the engine's URL.
set -euo pipefail
# $1: the tree to render (config-lint passes its generated one, which has the
# anvil start values a fresh checkout lacks); this checkout by default.
cd "${1:-$(dirname "${BASH_SOURCE[0]}")/..}"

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

start_engine() { # a fake engine on a free port: each request a line of $DIR/events; /status from $DIR/halted
  python3 -I -c '
import http.server, os, sys
d = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def answer(self):
        with open(os.path.join(d, "events"), "a") as f: f.write(self.command + " " + self.path + "\n")
        halted = open(os.path.join(d, "halted")).read().strip()
        body = ("{\"head\":1,\"halted\":" + halted + "}").encode() if self.path == "/status" else b"{}"
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    do_GET = do_POST = answer
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(os.path.join(d, "port.next"), "w").write(str(s.server_address[1])); os.rename(os.path.join(d, "port.next"), os.path.join(d, "port"))
s.serve_forever()
' "$DIR" &
  ENGINE_PID=$!
  for _ in $(seq 1 50); do [ -s "$DIR/port" ] && break; sleep 0.1; done
}

run_case() { # run_case <overlay> <deployment> <anon bytes> <external TERM: 0|1> [RUST_LOG] [halted] [held] -> sets OUT, EVENTS, RC, DIR
  DIR=$(mktemp -d)
  mkdir -p "$DIR/bin" "$DIR/cgroup" "$DIR/state"
  cat > "$DIR/bin/anvil" <<'EOF'
#!/bin/sh
trap 'echo dumped >> "$FAKE_DIR/events"; echo dumped > "$FAKE_DIR/dump"; exit 0' TERM
echo "args: $*"
t=2026-12-10T01:43:31.240330Z
printf '%s  INFO node::user: eth_call\n%s  INFO node::user: anvil_setStorageAt\neth_getLogs\n' "$t" "$t"
printf '%s  INFO node::user:     Block Number: 53482877\n' "$t"
printf '%s  INFO node::user:     Transaction: 0xabc\n%s  INFO node::user:     Error: reverted with: EvmError: Revert\n' "$t" "$t"
while :; do sleep 1; done
EOF
  cat > "$DIR/bin/cast" <<'EOF'
#!/bin/sh
case "$1" in
  block-number) echo 7 ;;
  rpc) echo "rpc $2 $3" >> "$FAKE_DIR/events" ;;
  *) exit 1 ;;
esac
EOF
  chmod +x "$DIR/bin/anvil" "$DIR/bin/cast"
  echo 1000000 > "$DIR/cgroup/memory.max"
  printf 'anon %s\nfile 5\n' "$3" > "$DIR/cgroup/memory.stat"
  echo "${6:-false}" > "$DIR/halted"
  [ "${7:-0}" = 1 ] && : > "$DIR/state/.engine-held"
  : > "$DIR/events"
  start_engine
  script_of "$1" "$2" | sed -e "s#/sys/fs/cgroup#$DIR/cgroup#g" -e "s#/state/#$DIR/state/#g" \
    -e "s#http://engine:8080#http://127.0.0.1:$(cat "$DIR/port")#g" > "$DIR/watch.sh"
  (
    export PATH="$DIR/bin:$PATH" FAKE_DIR="$DIR" MEMORY_STOP_AT_PERCENT=85 MEMORY_CHECK_SECS=1 \
      EVM_URL=x EVM_FORK_URL=x PIN=1 EVM_CHAIN_ID=1 RUST_LOG="${5:-warn}"
    sh "$DIR/watch.sh" > "$DIR/out" 2>&1 &
    pid=$!
    if [ "$4" = 1 ]; then sleep 3; kill -TERM "$pid"; fi
    for _ in $(seq 1 60); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
    kill -0 "$pid" 2>/dev/null && { kill -KILL "$pid"; echo hung >> "$DIR/out"; }
    wait "$pid"; echo "rc=$?" >> "$DIR/out"
  ) || true
  kill "$ENGINE_PID" 2>/dev/null; wait "$ENGINE_PID" 2>/dev/null || true
  OUT=$(cat "$DIR/out")
  EVENTS=$(cat "$DIR/events")
}

line_of() { grep -n -m1 -F "$1" <<<"$EVENTS" | cut -d: -f1 || true; } # the first line of EVENTS holding $1, empty if none

held_before_dump() { # held_before_dump <deployment>: the engine paused (and V's miner stopped) before anvil dumped
  local pause dump
  pause=$(line_of "POST /admin/pause"); dump=$(line_of "dumped")
  [ -n "$pause" ] && [ -n "$dump" ] && [ "$pause" -lt "$dump" ] || fail "$1: anvil was stopped before the engine was paused: $EVENTS / $OUT"
  [ -f "$DIR/state/.engine-held" ] || fail "$1: the stop did not mark its hold: $OUT"
  if [ "$1" = anvil-v ]; then
    local miner; miner=$(line_of "rpc evm_setIntervalMining 0")
    [ -n "$miner" ] && [ "$miner" -lt "$dump" ] || fail "$1: anvil's interval miner was not stopped before the dump: $EVENTS"
  fi
}

for pair in diorama-mainnet:anvil-t diorama-venue:anvil-v; do
  overlay=${pair%:*} deploy=${pair#*:}
  run_case "$overlay" "$deploy" 900000 0
  [ -f "$DIR/dump" ] || fail "$deploy over its share: anvil was not stopped cleanly (no dump): $OUT"
  grep -q "memory watch: anonymous memory 900000 B is over 85%" <<<"$OUT" || fail "$deploy: no line when it fires: $OUT"
  grep -q '^rc=0$' <<<"$OUT" || fail "$deploy: the script must exit 0 after a clean stop: $OUT"
  held_before_dump "$deploy"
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
  held_before_dump "$deploy"
  rm -rf "$DIR"
  run_case "$overlay" "$deploy" 100000 1 "warn,node=debug"
  grep -q "2026-12-10T01:43:31.240330Z  DEBUG node::user: eth_call" <<<"$OUT" && grep -q 'DEBUG node::user: eth_getLogs' <<<"$OUT" || fail "$deploy: under a debug RUST_LOG the method lines are not kept as DEBUG: $OUT"
  grep -E -q 'INFO node::user: (eth_call|anvil_setStorageAt)$' <<<"$OUT" && fail "$deploy: a method line stayed INFO under debug: $OUT"
  grep -q 'INFO node::user:     Block Number: 53482877' <<<"$OUT" || fail "$deploy: a block line left INFO under debug: $OUT"
  rm -rf "$DIR"
  # the previous run's hold is released once anvil answers, and only then
  run_case "$overlay" "$deploy" 100000 1 warn false 1
  resume=$(line_of "POST /admin/resume"); pause=$(line_of "POST /admin/pause")
  [ -n "$resume" ] && [ -n "$pause" ] && [ "$resume" -lt "$pause" ] || fail "$deploy: the previous run's hold was not released at the start: $EVENTS / $OUT"
  rm -rf "$DIR"
  # an operator's halt is neither paused over nor released
  run_case "$overlay" "$deploy" 900000 0 warn true
  [ -f "$DIR/dump" ] || fail "$deploy under an operator's halt: anvil was not stopped: $OUT"
  grep -q -E "POST /admin/(pause|resume)" <<<"$EVENTS" && fail "$deploy: an operator's halt was paused over or released: $EVENTS"
  [ -f "$DIR/state/.engine-held" ] && fail "$deploy: a hold this run did not set was marked as its own"
  rm -rf "$DIR"
done
echo "anvil watch: both anvils hold block production before a stop (and release only their own hold at the next start), stop cleanly over their share, forward the pod's SIGTERM under it, and log without colour; per-RPC-method lines are DEBUG, dropped unless RUST_LOG asks for debug"
