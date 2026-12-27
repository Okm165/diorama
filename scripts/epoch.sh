#!/usr/bin/env bash
# epoch.sh — start a fresh epoch on both mirror chains: one command, explicit
# pins, no prompts.
#
#   make epoch TAG=<commit> T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]
#
# A chain rewrite on either chain is a full reset of the harness: every piece
# of state that belongs to the old epoch is cleared on all three instances,
# both anvils fork again at the given pins, and the run ends with assertions.
# It exits 0 only when every assertion holds.
#
# Inputs
#   NO_BUILD  (environment, optional) 1: compile nothing; every local image at TAG must already be in k3s
#           (built when TAG landed, F33), else the epoch stops before anything is stopped.
#   TAG     the commit the images are built from, stated by whoever runs the
#           epoch from a tree clean at it (the script reads no repository
#           state). The build tags the images with it and the apply sets it
#           (`scripts/staged.sh`); the tracked manifests are not written.
#   T_PIN   the chain-1 fork block. It must be final on the source and inside
#           the engine's replay window. The source's finalized block:
#             curl -s -H 'content-type: application/json' \
#               -d '{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["finalized",false]}' \
#               <[endpoints.evm] http> | jq -r '.result.number' | xargs printf '%d\n'
#   DALOC_PLACE  (environment, optional) daloc's HyperEVM place file
#           (daloc/config/chains/hyperevm.toml, or a deployment directory's
#           chains/hyperevm.toml): once anvil-v serves, its reads are replayed
#           on it (scripts/prewarm-v.sh) so the consumer's first start reads
#           warm state. Unset: the prewarm is skipped, and says so.
#   DALOC_VENUES  (environment, optional) daloc's venue files
#           (daloc/config/venues): held to the routes the venues serve and the
#           markets their units keep (scripts/surface-check.py, DIO-I99), refused
#           before anything stops. Unset: skipped, said so, and a summary row.
#   V_PIN   the chain-999 fork block. Absent: the fork source's head minus
#           V_PIN_OFFSET, resolved again after the image build (the head moves
#           while the images build) and written like an explicit pin (re-run
#           with V_PIN=<that block> to reproduce it).
#
# What it does, in order (every probe that can fail runs before anything is
# stopped: a red probe leaves the running epoch as it was)
#   0. checks its inputs and the fork sources, builds the images the manifests
#      name, tagged TAG, then resolves the venue pin again and checks every
#      venue fork source on it (each probe tried 3 times, 5 s then 15 s apart,
#      and failing closed with the source's own answer);
#   1. scales every workload of the three instances to zero and waits for the
#      pods to be gone;
#   2. clears the epoch's persisted state (a Job per namespace, on the claims):
#      both anvils' state dump, pin and boot marker; each engine's cursor,
#      shadow registry, journal and drift log; the Hyperliquid simulator's
#      sim.json, feed.json and scenario-journal.json; the Lighter simulator's
#      lighter.json, lighter-sim.json and lighter-feed.json; the bridge's
#      cctp.json. No past state is kept. The fork RPC caches and any parked
#      or backup file are left alone;
#   3. writes the pins into the chains' host files (`fork_pin`);
#   4. applies the three instances at TAG and waits for the rollouts;
#   5. asserts, one line per check, and soaks for SOAK_SECS.
#
# Idempotent: every step is "delete if present, then create". A re-run with
# the same pins produces the same epoch from scratch.
#
# It does not touch anything outside the three instance namespaces. The
# consumer's deployment (contracts, databases, services) belongs to the
# consumer: redeploy it after this exits 0.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

KUBECTL="${KUBECTL:-kubectl}"
MAKE="${MAKE:-make}"
SOAK_SECS="${SOAK_SECS:-300}"
V_PIN_OFFSET="${V_PIN_OFFSET:-20}"
# The engine replays a fresh pin up to the source's state window (10,064
# blocks, `RETH_STATE_WINDOW_BLOCKS`); past it the engine pauses for good.
T_PIN_MAX_AGE="${T_PIN_MAX_AGE:-9000}"
# The follow's steady state is its margin (Ethereum's follow_margin_blocks:
# 1) plus the block in flight; LAG_MAX is the falling-behind alarm, not a target.
LAG_MAX="${LAG_MAX:-8}"
LAG_WAIT_SECS="${LAG_WAIT_SECS:-900}"
# A cold read through a node answers in a fraction of a second when its fork
# source does; the forwarder's first retry adds four.
COLD_READ_MAX_SECS="${COLD_READ_MAX_SECS:-10}"

T_NS=diorama-mainnet
V_NS=diorama-venue
C_NS=diorama-cctp
# Each chain's host file: where its pin is written (the epoch's identity).
T_SPEC=config/units/ethereum/host.toml
V_SPEC=config/units/hyperevm/host.toml
C_SPEC=config/units/cctp/host.toml

T_PIN="${1:-}"
V_PIN="${2:-}"

die() { echo "epoch: $*" >&2; exit 1; }
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }
step() { printf '\n== %s  %s\n' "$(now)" "$*"; }

FAILED=0
check() { # check <ok|FAIL> <name> <measured>
  printf '%-4s %s  %-34s %s\n' "$1" "$(now)" "$2" "$3"
  [ "$1" = ok ] || FAILED=$((FAILED + 1))
}
expect() { # expect <name> <measured> <test...>: the test decides ok/FAIL
  local name="$1" measured="$2"; shift 2
  if "$@"; then check ok "$name" "$measured"; else check FAIL "$name" "$measured"; fi
}

# ---- the files' own facts ---------------------------------------------------

# One value of a unit, read by the loader itself (its three layers merged and
# checked): a list prints one element per line.
cfg_get() { # cfg_get <unit> <dotted path>
  cargo run -q -p diorama-config -- get "config/units/$1/unit.toml" "$2"
}
spec_pin() { sed -n 's/^fork_pin[[:space:]]*=[[:space:]]*\([0-9_]*\).*/\1/p' "$1" | head -n1 | tr -d '_'; }
# The wire id each fork answers (its `[chains]` row's `evm_chain_id`, the
# mirror rule's 900_000_000 + the forked chain): the value the anvil pod's
# `anvil-env` hands it for `--chain-id`.
T_EVM_CHAIN_ID=$(cfg_get ethereum chains.ethereum.evm_chain_id)
V_EVM_CHAIN_ID=$(cfg_get hyperevm chains.hyperevm.evm_chain_id)
[ -n "$T_EVM_CHAIN_ID" ] || die "the ethereum unit names no evm_chain_id"
[ -n "$V_EVM_CHAIN_ID" ] || die "the hyperevm unit names no evm_chain_id"

rpc() { # rpc <url> <method> <params-json> -> .result (raw), or empty
  curl -s -m 20 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$2\",\"params\":$3}" "$1" | jq -r '.result // empty'
}
dec() { printf '%d' "$1"; }

# ---- 0. inputs ---------------------------------------------------------------

for tool in "$KUBECTL" jq curl awk sed; do
  command -v "$tool" >/dev/null || die "$tool is not on PATH"
done
for f in "$T_SPEC" "$V_SPEC" "$C_SPEC"; do
  [ -f "$f" ] || die "$f is missing (copy its host.example.toml and fill it in)"
done
[ -n "${TAG:-}" ] || die "usage: make epoch TAG=<commit> T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]"
[[ "$T_PIN" =~ ^[0-9]+$ ]] || die "usage: make epoch TAG=<commit> T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]"
[ -z "$V_PIN" ] || [[ "$V_PIN" =~ ^[0-9]+$ ]] || die "V_PIN must be a block number"
# The consumer's venue files ask only routes the venues serve and markets
# their units keep (DIO-I99), before anything stops.
if [ -n "${DALOC_VENUES:-}" ]; then
  python3 -I scripts/surface-check.py --consumer "$DALOC_VENUES" || die "the consumer's venue files ask what the venues do not serve or keep (above)"
else
  echo "surface-check: skipped (DALOC_VENUES unset)"
fi

T_SOURCE=$(cfg_get ethereum chain.source | head -n1)
V_SOURCE=$(cfg_get hyperevm chain.fork | head -n1)
[ -n "$T_SOURCE" ] || die "the ethereum unit names no chain.source"
[ -n "$V_SOURCE" ] || die "the hyperevm unit names no chain.fork"
TRANSMITTER=$(sed -n 's/^message_transmitter[[:space:]]*=[[:space:]]*"\(0x[0-9a-fA-F]*\)".*/\1/p' config/units/cctp/unit.toml | sort -u)
[ "$(echo "$TRANSMITTER" | wc -l)" = 1 ] && [ -n "$TRANSMITTER" ] \
  || die "config/units/cctp/unit.toml must name one message_transmitter for both chains"

step "inputs"
[ "$(rpc "$T_SOURCE" eth_chainId '[]')" = 0x1 ] || die "the chain-1 source does not answer chain id 1"
T_HEAD=$(dec "$(rpc "$T_SOURCE" eth_blockNumber '[]')")
T_FINAL=$(dec "$(curl -s -m 20 -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["finalized",false]}' "$T_SOURCE" | jq -r '.result.number')")
T_PIN_HASH=$(curl -s -m 20 -H 'content-type: application/json' \
  -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_getBlockByNumber\",\"params\":[\"$(printf '0x%x' "$T_PIN")\",false]}" "$T_SOURCE" | jq -r '.result.hash // empty')
[ -n "$T_PIN_HASH" ] || die "the chain-1 source does not serve block $T_PIN"
[ "$T_PIN" -le "$T_FINAL" ] || die "T_PIN $T_PIN is above the source's finalized block $T_FINAL: a pin must be final"
[ $((T_HEAD - T_PIN)) -le "$T_PIN_MAX_AGE" ] \
  || die "T_PIN $T_PIN is $((T_HEAD - T_PIN)) blocks behind the source head $T_HEAD; the engine replays at most $T_PIN_MAX_AGE"

[ "$(rpc "$V_SOURCE" eth_chainId '[]')" = 0x3e7 ] || die "the chain-999 fork source does not answer chain id 999"
V_PIN_GIVEN=0
[ -z "$V_PIN" ] || V_PIN_GIVEN=1
resolve_v_pin() {
  V_HEAD=$(dec "$(rpc "$V_SOURCE" eth_blockNumber '[]')")
  if [ "$V_PIN_GIVEN" = 1 ]; then
    V_PIN_HOW="given"
  else
    V_PIN=$((V_HEAD - V_PIN_OFFSET))
    V_PIN_HOW="resolved before the stop: fork source head $V_HEAD - $V_PIN_OFFSET"
  fi
  V_PIN_HASH=$(curl -s -m 20 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_getBlockByNumber\",\"params\":[\"$(printf '0x%x' "$V_PIN")\",false]}" "$V_SOURCE" | jq -r '.result.hash // empty')
  [ -n "$V_PIN_HASH" ] || die "the chain-999 fork source does not serve block $V_PIN"
  [ "$V_PIN" -le "$V_HEAD" ] || die "V_PIN $V_PIN is above the fork source's head $V_HEAD"
}
# Every fork source the venue names beside the primary must be there too: a
# fallback that is gone is found here, not on the day the primary fails.
check_v_fallbacks() {
  V_FALLBACKS=$(cfg_get hyperevm chain.fork | tail -n +2)
  for url in $V_FALLBACKS; do
    host=$(echo "$url" | sed -E 's#^https?://([^/?\#]*@)?([^/?\#]+).*#\2#')
    probe_fallback "$url" "$host"
    echo "chain 999  fork source $host answers and agrees on the pin block"
  done
}
# One fallback probed up to 3 times (5 s, then 15 s between): a source that
# blinks once is not a source that is gone, but one that never answers right
# fails the epoch closed, before anything is stopped, with its last answer.
probe_fallback() { # probe_fallback <url> <host>
  local url="$1" host="$2" try id answer hash why=""
  for try in 1 2 3; do
    id=$(curl -s -m 20 -H 'content-type: application/json' \
      -d '{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}' "$url" 2>&1 || true)
    if [ "$(echo "$id" | jq -r '.result // empty' 2>/dev/null)" != 0x3e7 ]; then
      why="does not answer chain id 999: eth_chainId answered ${id:-nothing}"
    else
      answer=$(curl -s -m 20 -H 'content-type: application/json' \
        -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_getBlockByNumber\",\"params\":[\"$(printf '0x%x' "$V_PIN")\",false]}" "$url" 2>&1 || true)
      hash=$(echo "$answer" | jq -r '.result.hash // empty' 2>/dev/null || true)
      [ "$hash" = "$V_PIN_HASH" ] && return 0
      why="serves block $V_PIN as ${hash:-nothing}, not $V_PIN_HASH: it answered $(echo "${answer:-nothing}" | head -c 300)"
    fi
    echo "chain 999  fork source $host, try $try of 3: $why" >&2
    [ "$try" = 3 ] || sleep $(( try == 1 ? 5 : 15 ))
  done
  die "the chain-999 fork source $host $why (3 tries; nothing was stopped)"
}
resolve_v_pin
check_v_fallbacks

echo "chain 1    pin $T_PIN  hash $T_PIN_HASH  (source head $T_HEAD, finalized $T_FINAL, pin is $((T_HEAD - T_PIN)) behind head)"
echo "chain 999  pin $V_PIN  hash $V_PIN_HASH  ($V_PIN_HOW)"

# ---- 0b. images, then the venue pin again, before the stop ---------------

if [ "${NO_BUILD:-}" = 1 ]; then
  # A recovery deploys the images built when TAG landed (F33, 22 Dec 2026: compiling them one at a time under
  # load ~45 took ~18 min of the crash's critical path); a missing one stops here, before anything is stopped.
  step "the images, built when TAG landed (NO_BUILD=1: nothing is compiled)"
  bash scripts/images-ready.sh "$TAG" || die "NO_BUILD=1 and an image at $TAG is not in k3s (nothing was stopped)"
else
  step "build the images (one at a time)"
  for i in "$T_NS" "$V_NS" "$C_NS"; do
    $MAKE --no-print-directory build INSTANCE="$i" TAG="$TAG"
  done
fi
IMAGES=$(grep -rhoE 'image: localhost/[^ ]+' k8s/base k8s/kinds --include='*.yaml' | awk -v tag="$TAG" '{print $2 ":" tag}' | sort -u | tr '\n' ' ')
echo "images: $IMAGES"

# The venue pin is resolved again here: the image build takes minutes and the fork source's head moves. A pin
# resolved before it is born ~1,000 blocks behind, and the follow pays for that replay at the provider's minute.
# Both the build and this probe run before the stop: a red one leaves the running epoch untouched (decided
# 21 Dec 2026: probed after the wipe, a fallback that blinked once left the mirror stopped and wiped, with no epoch).
if [ "$V_PIN_GIVEN" = 0 ]; then
  resolve_v_pin
  check_v_fallbacks
fi

# ---- 1. stop ------------------------------------------------------------------

step "scale every workload to zero"
for ns in "$C_NS" "$V_NS" "$T_NS"; do
  $KUBECTL get ns "$ns" >/dev/null 2>&1 || continue
  $KUBECTL -n "$ns" scale deploy --all --replicas=0 >/dev/null
  $KUBECTL -n "$ns" delete job epoch-wipe --ignore-not-found >/dev/null
done
for ns in "$C_NS" "$V_NS" "$T_NS"; do
  $KUBECTL get ns "$ns" >/dev/null 2>&1 || continue
  # anvil's exit dump has 600 s; the wipe must not race a container that is
  # still writing.
  waited=0
  while [ -n "$($KUBECTL -n "$ns" get pods -o name)" ]; do
    [ "$waited" -lt 720 ] || die "$ns: pods are still there after ${waited}s: $($KUBECTL -n "$ns" get pods -o name | tr '\n' ' ')"
    sleep 5; waited=$((waited + 5))
  done
  echo "$ns: no pods (${waited}s)"
done

# ---- 2. clear the old epoch's state ------------------------------------------

WIPE_IMAGE=$(grep -rhoE 'image: docker.io/library/alpine:[^ ]+' k8s/base --include='*.yaml' | head -1 | awk '{print $2}')
[ -n "$WIPE_IMAGE" ] || die "no pinned alpine image in k8s/base"

# What belongs to an epoch, per claim. Everything else on a volume stays: the
# fork RPC cache (keyed by block, reusable) and files somebody parked by hand.
WIPE_SCRIPT='set -eu
for d in /mnt/*; do
  case "$(basename "$d")" in
    anvil-t-state|anvil-v-state) rm -f "$d/anvil-state.json" "$d/state.json" "$d/pin" "$d/.anvil-booted" "$d/.anvil-serving" ;;
    engine-state)                rm -f "$d/cursor.json" "$d/shadow.json" "$d"/drift.jsonl*; rm -rf "$d/journal" ;;
    hyperliquid-state)           rm -f "$d/sim.json" "$d/feed.json" "$d/scenario-journal.json" ;;
    lighter-state)               rm -f "$d/lighter.json" "$d/lighter-sim.json" "$d/lighter-feed.json" ;;
    cctp-state)                  rm -f "$d/cctp.json" ;;
    *) echo "unexpected claim $d" >&2; exit 1 ;;
  esac
  echo "$(basename "$d"): left: $(ls -A "$d" | tr "\n" " ")"
done'

wipe() { # wipe <namespace> <claim>...
  local ns="$1"; shift
  local claims existing
  existing=$($KUBECTL -n "$ns" get pvc -o json | jq -c '[.items[].metadata.name]')
  claims=$(jq -cn --argjson have "$existing" '$ARGS.positional - ($ARGS.positional - $have)' --args "$@")
  if [ "$claims" = "[]" ]; then echo "$ns: no claims yet (a first boot)"; return 0; fi
  jq -n --arg image "$WIPE_IMAGE" --arg ns "$ns" --arg script "$WIPE_SCRIPT" --argjson c "$claims" '
    {apiVersion: "batch/v1", kind: "Job",
     metadata: {name: "epoch-wipe", namespace: $ns,
       labels: {"app.kubernetes.io/name": "epoch-wipe", "app.kubernetes.io/part-of": $ns}},
     spec: {backoffLimit: 0, template: {
       metadata: {labels: {"app.kubernetes.io/name": "epoch-wipe"}},
       spec: {restartPolicy: "Never",
         containers: [{name: "wipe", image: $image, command: ["/bin/sh", "-c"], args: [$script],
           resources: {requests: {cpu: "5m", memory: "16Mi"}, limits: {memory: "64Mi"}},
           volumeMounts: [$c[] | {name: ., mountPath: ("/mnt/" + .)}]}],
         volumes: [$c[] | {name: ., persistentVolumeClaim: {claimName: .}}]}}}}' \
    | $KUBECTL apply -f - >/dev/null
  $KUBECTL -n "$ns" wait --for=condition=complete job/epoch-wipe --timeout=300s >/dev/null \
    || { $KUBECTL -n "$ns" logs job/epoch-wipe --tail=40 || true; die "$ns: the state wipe did not complete"; }
  $KUBECTL -n "$ns" logs job/epoch-wipe | sed "s|^|$ns/|"
  $KUBECTL -n "$ns" delete job epoch-wipe >/dev/null
}

step "clear the old epoch's state"
wipe "$T_NS" anvil-t-state engine-state lighter-state
wipe "$V_NS" anvil-v-state engine-state hyperliquid-state
wipe "$C_NS" cctp-state

# ---- 3. the pins ---------------------------------------------------------------

# One `fork_pin` line under the chain's section, with the line that says where
# it came from. An older pin line (and this script's older note) is replaced.
write_pin() { # write_pin <file> <section> <pin> <note>
  local file="$1" tmp
  # A host-facts-only file may not have the section yet.
  grep -qxF "[$2]" "$file" || printf '\n[%s]\n' "$2" >> "$file"
  tmp=$(mktemp "$file.XXXXXX")
  awk -v sec="[$2]" -v pin="$3" -v note="$4" '
    /^# make epoch: / { next }
    /^fork_pin[[:space:]]*=/ { next }
    { print }
    $0 == sec { print "# make epoch: " note; print "fork_pin = " pin }
  ' "$file" > "$tmp"
  cat "$tmp" > "$file" && rm -f "$tmp"
}

step "write the mainnet pin"
STAMP=$(now)
write_pin "$T_SPEC" chain "$T_PIN" "chain-1 pin written $STAMP, hash $T_PIN_HASH (given; the source's finalized block was $T_FINAL)"
echo "$T_SPEC: fork_pin = $(spec_pin "$T_SPEC")"

step "write the venue pin"
STAMP=$(now)
write_pin "$V_SPEC" chain "$V_PIN" "chain-999 pin written $STAMP, hash $V_PIN_HASH ($V_PIN_HOW)"
echo "$V_SPEC: fork_pin = $(spec_pin "$V_SPEC")"
echo "chain 999  pin $V_PIN  hash $V_PIN_HASH  ($V_PIN_HOW)"

# ---- 4. apply ------------------------------------------------------------------

step "apply the three instances"
APPLIED_AT=$(now)
for i in "$T_NS" "$V_NS" "$C_NS"; do
  $MAKE --no-print-directory apply INSTANCE="$i" TAG="$TAG" >/dev/null
  echo "$i: applied"
done
# The forwarders first (each anvil forks through its own), then the anvils,
# which fork before they serve (V from a public archive: 20 min is its own
# startup budget); the engines and the bridge wait for them.
$KUBECTL -n "$T_NS" rollout status deploy/fork-source --timeout=300s
$KUBECTL -n "$V_NS" rollout status deploy/fork-source --timeout=300s
$KUBECTL -n "$T_NS" rollout status deploy/anvil-t --timeout=1260s
$KUBECTL -n "$V_NS" rollout status deploy/anvil-v --timeout=1260s
# anvil-v mines nothing while it serves a read of state it has not fetched
# yet (~0.45 s a slot, serial): daloc's first start on a fresh fork stopped
# its blocks for 270 s (a test deployment, 2026-12-21 16:35Z). Its reads are replayed
# now, before any consumer starts; a fetched slot stays for the fork's life.
PREWARM=""
if [ -n "${DALOC_PLACE:-}" ]; then
  PREWARM=$(V_NS="$V_NS" KUBECTL="$KUBECTL" ./scripts/prewarm-v.sh "$DALOC_PLACE")
  echo "$PREWARM"
else
  echo "prewarm-v: skipped (DALOC_PLACE unset)"
fi
$KUBECTL -n "$T_NS" rollout status deploy/engine --timeout=960s
# The mainnet engine's lag the moment it serves: the figure the follow has to
# bring down (before its first applied block the cursor reads 0, so the lag
# reads as the whole source height).
LAG_FIRST=$($KUBECTL -n "$T_NS" exec deploy/engine -- curl -s -m 10 localhost:8080/metrics | awk '$1 == "diorama_lag_blocks" { print $2 }')
LAG_FIRST_AT=$(now)
# The venue's first ready after a cold pin and the official endpoint's 100 calls a minute measured 1,352 s; the
# Deployment's own progressDeadlineSeconds is 2,400, so this wait must not be shorter.
$KUBECTL -n "$V_NS" rollout status deploy/engine --timeout=2400s
$KUBECTL -n "$V_NS" rollout status deploy/hyperliquid --timeout=600s
$KUBECTL -n "$T_NS" rollout status deploy/lighter --timeout=600s
$KUBECTL -n "$C_NS" rollout status deploy/cctp-bridge --timeout=960s

# ---- 5. assert -----------------------------------------------------------------

t_cast() { $KUBECTL -n "$T_NS" exec deploy/anvil-t -c anvil -- cast "$@" --rpc-url http://127.0.0.1:8545; }
v_cast() { $KUBECTL -n "$V_NS" exec deploy/anvil-v -c anvil -- cast "$@" --rpc-url http://127.0.0.1:8545; }
t_engine() { $KUBECTL -n "$T_NS" exec deploy/engine -- curl -s -m 10 "$@"; }
# (awk reads to the end: leaving early would close the pipe under kubectl and
# fail the read under pipefail.)
metric() { t_engine localhost:8080/metrics | awk -v m="$1" '$1 == m { print $2 }'; }
pods() { # every pod of the three namespaces as "ns/name uid restarts ready phase"
  for ns in "$T_NS" "$V_NS" "$C_NS"; do
    $KUBECTL -n "$ns" get pods -o json | jq -r --arg ns "$ns" '.items[] |
      "\($ns)/\(.metadata.name) \(.metadata.uid) \([.status.containerStatuses[]?.restartCount] | add // 0) \([.status.containerStatuses[]?.ready] | all) \(.status.phase)"'
  done | sort
}
is() { [ "$1" = "$2" ]; }
at_least() { [ "$1" -ge "$2" ]; }
at_most() { [ "$1" -le "$2" ]; }

step "assertions (applied at $APPLIED_AT)"

# The anvils answer their wire ids (their rows' `evm_chain_id`), never the
# chains they fork: the sources were asserted as 1 and 999 above.
got=$(t_cast chain-id); expect "anvil-t chain id" "$got" is "$got" "$T_EVM_CHAIN_ID"
got=$(v_cast chain-id); expect "anvil-v chain id" "$got" is "$got" "$V_EVM_CHAIN_ID"

# The pin, in its four homes: the host file, the file the pod mounts, the
# volume's pin file, and the block the anvil says it forked at.
pin_homes() { # pin_homes <ns> <anvil deployment> <cast fn> <host spec>
  local mounted file fork
  mounted=$($KUBECTL -n "$1" exec "deploy/$2" -c anvil -- sed -n 's/^FORK_PIN=\([0-9]*\)$/\1/p' /run/anvil/anvil.env | head -n1)
  file=$($KUBECTL -n "$1" exec "deploy/$2" -c anvil -- cat /state/pin | tr -d '[:space:]')
  fork=$("$3" rpc anvil_nodeInfo | jq -r '.forkConfig.forkBlockNumber')
  echo "host=$(spec_pin "$4") mounted=$mounted /state/pin=$file forkBlockNumber=$fork"
}
all_equal() { # all_equal <want> "<k=v k=v ...>"
  local kv; for kv in $2; do [ "${kv##*=}" = "$1" ] || return 1; done
}
got=$(pin_homes "$T_NS" anvil-t t_cast "$T_SPEC"); expect "chain-1 pin agrees ($T_PIN)" "$got" all_equal "$T_PIN" "$got"
got=$(pin_homes "$V_NS" anvil-v v_cast "$V_SPEC"); expect "chain-999 pin agrees ($V_PIN)" "$got" all_equal "$V_PIN" "$got"

# The mainnet engine follows: not paused, and its lag behind the source
# shrinks to the follow margin.
lag=$(metric diorama_lag_blocks); waited=0
while [ "${lag:-999999}" -gt "$LAG_MAX" ] && [ "$waited" -lt "$LAG_WAIT_SECS" ]; do
  sleep 10; waited=$((waited + 10)); lag=$(metric diorama_lag_blocks)
done
health=$(t_engine -o /dev/null -w '%{http_code}' localhost:8080/healthz)
expect "mainnet engine guard" "/healthz $health ($(t_engine localhost:8080/healthz))" is "$health" 200
expect "mainnet engine lag" "${LAG_FIRST:-?} at $LAG_FIRST_AT -> ${lag:-?} blocks now (bound $LAG_MAX; source head $(metric diorama_source_head), cursor $(metric diorama_cursor_block))" \
  at_most "${lag:-999999}" "$LAG_MAX"

# The bridge: running, never restarted since the apply, its attester enabled
# in the real transmitter's own set on both chains.
bridge=$($KUBECTL -n "$C_NS" get pods -l app.kubernetes.io/name=cctp-bridge -o json \
  | jq -r '.items | map("\(.status.phase) ready=\([.status.containerStatuses[]?.ready] | all) restarts=\([.status.containerStatuses[]?.restartCount] | add // 0)") | join(",")')
expect "cctp-bridge pod" "$bridge" is "$bridge" "Running ready=true restarts=0"
pubkey=$($KUBECTL -n "$C_NS" exec deploy/cctp-bridge -- curl -s -m 10 localhost:8095/v2/publicKeys | jq -r '.publicKeys[0].publicKey // empty')
if [ -n "$pubkey" ]; then
  # An address is the last 20 bytes of keccak256 of the uncompressed key
  # without its 0x04 prefix.
  hash=$($KUBECTL -n "$T_NS" exec deploy/anvil-t -c anvil -- cast keccak "0x${pubkey#0x04}")
  attester="0x${hash: -40}"
  for side in t v; do
    enabled=$("${side}_cast" call "$TRANSMITTER" 'isEnabledAttester(address)(bool)' "$attester")
    threshold=$("${side}_cast" call "$TRANSMITTER" 'signatureThreshold()(uint256)')
    [ "$side" = t ] && chain=1 || chain=999
    expect "attester on chain $chain" "isEnabledAttester($attester)=$enabled signatureThreshold=$threshold" \
      test "$enabled" = true -a "$threshold" = 1
  done
else
  check FAIL "attester" "the bridge serves no /v2/publicKeys"
fi

ready=$($KUBECTL -n "$V_NS" exec deploy/hyperliquid -- curl -s -m 10 -o /dev/null -w '%{http_code}' localhost:8091/readyz)
markets=$($KUBECTL -n "$V_NS" exec deploy/hyperliquid -- curl -s -m 10 -H 'content-type: application/json' -d '{"type":"meta"}' localhost:8090/info | jq -r '.universe | length')
expect "the hyperliquid venue answers" "/readyz $ready, /info meta lists ${markets:-0} markets" \
  test "$ready" = 200 -a "${markets:-0}" -gt 0

# A fresh fork has read almost nothing yet: every first touch of an address is
# a request to the fork source. Three addresses nobody has touched, read
# through each node; each must answer inside COLD_READ_MAX_SECS, or the fork
# is not ready for a consumer whose first minutes are all cold reads.
cold_reads() { # cold_reads <cast fn> <label> -> "a b c" seconds, 99 for a failed read
  local i addr t0 out=""
  for i in 1 2 3; do
    addr="0x$(printf 'epoch cold read %s %s %s' "$STAMP" "$2" "$i" | sha256sum | cut -c1-40)"
    t0=$(date +%s%N)
    if "$1" balance "$addr" >/dev/null 2>&1; then out="$out $(( ($(date +%s%N) - t0) / 1000000 ))"; else out="$out 99000"; fi
  done
  echo "$out"
}
for side in t v; do
  [ "$side" = t ] && chain=1 || chain=999
  got=$(cold_reads "${side}_cast" "$chain"); worst=$(echo "$got" | tr ' ' '\n' | sort -n | tail -1)
  expect "chain-$chain cold reads" "three untouched addresses through the node:$(echo "$got" | sed 's/ \([0-9]*\)/ \1 ms/g') (bound ${COLD_READ_MAX_SECS}s each; 99000 = failed)" \
    at_most "$worst" $((COLD_READ_MAX_SECS * 1000))
done

# The prewarm's second pass reads only warm state: a warm read answers from
# anvil's own memory (~35 ms each through cast, measured 2026-12-21), a cold
# one waits for the fork source (>= 230 ms on the fastest archive), so
# 100 ms a read separates the two.
if [ -n "$PREWARM" ]; then
  warm=$(echo "$PREWARM" | sed -n 's/^prewarm-v pass 2: \([0-9]*\) reads in \([0-9]*\) ms$/\1 \2/p')
  warm_reads=${warm% *}; warm_ms=${warm#* }
  expect "chain-999 prewarm warm" "$(echo "$PREWARM" | tr '\n' ';')" \
    test "${warm_ms:-0}" -gt 0 -a "${warm_ms:-0}" -le $(( ${warm_reads:-0} * 100 ))
else
  check ok "chain-999 prewarm" "skipped: DALOC_PLACE unset"
fi
check ok "consumer venue surface" "${DALOC_VENUES:+served and kept: }${DALOC_VENUES:-skipped: DALOC_VENUES unset}"

# The clocks. T stamps each block with the wall clock, clamped to parent+1
# (crates/chain/src/parent/apply/mod.rs slot_timestamp), so it runs behind the
# clock by its follow lag; V's blocks carry the wall clock itself. The block is
# read FIRST and the clock after: read the other way round, a slow RPC (an
# IO-bound host) shows as a block ahead of the clock (06:41Z 22 Dec, -14 s).
clock_lag() { local ts; ts=$("$1" block latest --field timestamp) || ts=0; echo $(( $(date -u +%s) - ts )); }
within() { [ "$1" -ge "$2" ] && [ "$1" -le "$3" ]; }
got=$(clock_lag t_cast); expect "chain-1 clock" "latest block is ${got}s behind the wall clock (bound 120)" within "$got" 0 120
got=$(clock_lag v_cast); expect "chain-999 clock" "latest block is ${got}s behind the wall clock (bound 5)" within "$got" -1 5

# The mainnet feed bridge: every feed written, none failing, none paused.
feeds=$(t_engine localhost:8080/admin/feed | jq -r '[.[] | select(.owner != "bridge" or .last_error != null or .confirmed_answer == null) | .name] | "\(length) of the configured feeds not in step: \(join(", "))"' 2>/dev/null || echo "no /admin/feed")
expect "chain-1 feed bridge" "$feeds" test "${feeds%% *}" = 0

# The soak: both heads advance for SOAK_SECS and no pod is replaced or
# restarted meanwhile.
PODS_BEFORE=$(pods); T0=$(t_cast block-number); V0=$(v_cast block-number); LAG0=$(metric diorama_lag_blocks)
echo "soak  $(now)  ${SOAK_SECS}s from chain-1 head $T0, chain-999 head $V0"
sleep "$SOAK_SECS"
PODS_AFTER=$(pods); T1=$(t_cast block-number); V1=$(v_cast block-number); LAG1=$(metric diorama_lag_blocks)
# Half the nominal cadence (12 s on chain 1, 1 s on chain 999) is the floor.
expect "chain-1 head advancing" "$T0 -> $T1 (+$((T1 - T0)) in ${SOAK_SECS}s)" at_least $((T1 - T0)) $((SOAK_SECS / 24))
expect "chain-999 head advancing" "$V0 -> $V1 (+$((V1 - V0)) in ${SOAK_SECS}s)" at_least $((V1 - V0)) $((SOAK_SECS / 2))
expect "mainnet engine lag after soak" "$LAG0 -> $LAG1 blocks (bound $LAG_MAX)" at_most "${LAG1:-999999}" "$LAG_MAX"
restarted=$(echo "$PODS_AFTER" | awk '$3 != 0 || $4 != "true" || $5 != "Running"' | tr '\n' ';')
expect "no pod restarted in the soak" "$(echo "$PODS_AFTER" | wc -l) pods, same set: $([ "$PODS_BEFORE" = "$PODS_AFTER" ] && echo yes || echo no)${restarted:+; not clean: $restarted}" \
  test "$PODS_BEFORE" = "$PODS_AFTER" -a -z "$restarted"

step "result"
echo "chain 1    pin $T_PIN  $T_PIN_HASH"
echo "chain 999  pin $V_PIN  $V_PIN_HASH  ($V_PIN_HOW)"
echo "images     $IMAGES"
if [ "$FAILED" -ne 0 ]; then
  echo "epoch: $FAILED assertion(s) FAILED - this epoch is not usable as it stands" >&2
  exit 1
fi
echo "epoch: every assertion holds. Re-run with: make epoch TAG=$TAG T_PIN=$T_PIN V_PIN=$V_PIN"
