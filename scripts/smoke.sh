#!/usr/bin/env bash
# End-to-end smoke test for either mirror stack. Run from the repo root:
#   ./scripts/smoke.sh --side mainnet
#   ./scripts/smoke.sh --side venue
#
# The two mirrors have different facts (a fork pin vs a follow head, the
# simulator's market plane vs the source's liveness, the bridge counters vs the source/T
# parity), so the checks are side-specific. The action is one generic smoke
# runner; the side is the CLI specialization.
set -euo pipefail

SIDE="mainnet"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --side) SIDE="$2"; shift 2 ;;
    --side=*) SIDE="${1#*=}"; shift ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$SIDE" in
  mainnet) NS="${NS:-diorama-mainnet}" ;;
  venue) NS="${NS:-diorama-venue}" ;;
  *) echo "ERROR: --side must be mainnet or venue (got $SIDE)" >&2; exit 2 ;;
esac

source "$(dirname "${BASH_SOURCE[0]}")/lib-common.sh"

echo "== $SIDE mirror smoke test (namespace $NS) =="

echo "-- pods"
kubectl -n "$NS" get pods --no-headers | awk '{printf "  %-42s %-10s %s\n", $1, $3, $5}'

run() { kubectl -n "$NS" exec -i deploy/engine -- "$@"; }

# The smoke's JSON-RPC helper: every call runs inside the engine pod.
rpc() { # rpc <url> <method> [params-json]
  local url="$1" method="$2" params="${3:-[]}"
  run curl -sf -m 20 -X POST "$url" -H 'Content-Type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$method\",\"params\":$params}"
}

if [[ "$SIDE" = "mainnet" ]]; then
  echo "-- source (the private Ethereum node, as the engine reads it)"
  m=$(run curl -sf -m 10 localhost:8080/metrics 2>/dev/null || true)
  src=$(echo "$m" | awk '/^diorama_source_head /{print $2}')
  if [ -n "$src" ] && [ "$src" != "0" ]; then ok "source head = $src"; else bad "the engine reads no source head"; fi

  echo "-- anvil T"
  # The head through the guard (the consumer's endpoint, the row's `rpc`); the
  # anvil_ read from the node itself (the row's `node`): the guard is not a
  # diorama service's path and refuses the node-only namespaces.
  h=$(rpc "http://anvil-t:8545" eth_blockNumber | jq -r .result)
  info=$(rpc "http://anvil-t-node:8545" anvil_nodeInfo | jq -c '{head: .result.currentBlockNumber, pin: .result.forkConfig.forkBlockNumber}')
  if [ "$h" != "null" ]; then ok "anvil-t: $info"; else bad "anvil-t unreachable"; fi

  echo "-- engine"
  st=$(run curl -sf -m 10 http://engine:8080/status || echo FAIL)
  if [ "$st" != "FAIL" ]; then
    ok "engine status: $(echo "$st" | jq -c '{reth_head, head, cursor_t, lag}')"
  else
    bad "engine /status unreachable"
  fi

  echo "-- state parity (the engine's own convergence counters)"
  m=$(run curl -sf -m 10 http://engine:8080/metrics 2>/dev/null || true)
  if [ -n "$m" ]; then
    t_fail=$(echo "$m" | awk '/^diorama_t_convergence_failures_total /{print $2}' || true)
    sweep=$(echo "$m" | awk '/^diorama_full_sweep_mismatches_total /{print $2}' || true)
    lag=$(echo "$m" | awk '/^diorama_lag_blocks /{print $2}' || true)
    if [ "${t_fail:-1}" = "0" ] && [ "${sweep:-1}" = "0" ]; then
      ok "probe parity: t_convergence_failures=0, full_sweep_mismatches=0 (lag ${lag:-?} blocks)"
    else
      bad "parity counters non-zero: t_convergence_failures=${t_fail:-?}, full_sweep_mismatches=${sweep:-?} - inspect drift.jsonl and logs-engine"
    fi
  else
    bad "engine /metrics unreachable"
  fi
else
  # V answers its wire id (its `[chains]` row's `evm_chain_id`, the mirror
  # rule's 900000999), never the chain it forks.
  want_chain=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." \
    && cargo run -q -p diorama-config -- get config/units/hyperevm/unit.toml chains.hyperevm.evm_chain_id)
  echo "-- anvil V (the fork-mode devnet chain, chain-id ${want_chain:-?})"
  v_head=""; v_pin=""
  if head_hex=$(rpc http://anvil-v:8545 eth_blockNumber | jq -r .result) && [ -n "$head_hex" ] && [ "$head_hex" != "null" ]; then
    v_head=$((head_hex))
    chain=$(rpc http://anvil-v:8545 eth_chainId | jq -r .result)
    if [ -n "$want_chain" ] && [ "$(printf '%d' "$chain" 2>/dev/null)" = "$want_chain" ]; then
      ok "anvil-v: chain $want_chain, head $v_head"
    else
      bad "anvil-v chain id $chain (want ${want_chain:-<evm_chain_id missing from the hyperevm row>})"
    fi
    # The eth_ reads above go through the guard (the consumer's view); the
    # anvil_ reads go to the node (the row's `node`), as anvil T's do.
    v_pin=$(rpc http://anvil-v-node:8545 anvil_nodeInfo | jq -r '.result.forkConfig.forkBlockNumber // empty')
    if [ -n "$v_pin" ] && [ "$v_pin" != "null" ]; then
      if [ "$v_head" -ge "$v_pin" ]; then
        ok "anvil-v fork pin = $v_pin (head $v_head >= pin)"
      else
        bad "anvil-v head $v_head is below its pin $v_pin"
      fi
    else
      # A no-params anvil_reset drops the fork entirely (measured):
      # the pin must always be explicit.
      bad "anvil-v has no fork pin (anvil_reset must carry the explicit forking config)"
    fi
    automine=$(rpc http://anvil-v-node:8545 anvil_getAutomine | jq -r .result)
    if [ "$automine" = "false" ]; then
      ok "automine off (the engine owns block production)"
    else
      bad "automine=$automine: devnet txs would mine outside the driver"
    fi
  else
    bad "anvil-v unreachable"
  fi

  echo "-- engine (venue profile)"
  if h=$(run curl -sf -m 10 http://engine:8080/healthz); then ok "engine /healthz: $h"; else bad "engine /healthz unreachable"; fi
  status=$(run curl -sf -m 10 http://engine:8080/status || echo FAIL)
  if [ "$status" != "FAIL" ]; then
    ok "engine status: $(echo "$status" | jq -c '{head, cursor, fork_pin, epoch_pin, halted}')"
    e_pin=$(echo "$status" | jq -r '.fork_pin // empty')
    if [ -n "$v_pin" ] && [ "$e_pin" = "$v_pin" ]; then
      ok "engine pin matches V's fork pin ($e_pin)"
    elif [ -n "$v_pin" ]; then
      bad "engine pin $e_pin != V's fork pin $v_pin (the driver is on a different base)"
    fi
  else
    bad "engine /status unreachable"
  fi
  metrics=$(run curl -sf -m 10 http://engine:8080/metrics || true)
  if echo "$metrics" | grep -q '^venue_head '; then
    ok "engine /metrics serves the venue set ($(echo "$metrics" | grep -c '^venue_') series)"
  else
    bad "engine /metrics missing venue_head"
  fi

  # Every venue pod (the `venue` kind), by its own Service: the control API's
  # probes, the venue-neutral pair every venue serves.
  for venue in $(kubectl -n "$NS" get deploy -l app.kubernetes.io/component=venue -o jsonpath='{.items[*].metadata.name}'); do
    echo "-- venue $venue"
    if h=$(run curl -sf -m 10 "http://$venue:8091/healthz"); then ok "$venue /healthz: $h"; else bad "$venue /healthz unreachable"; fi
    ready=$(run curl -s -o /dev/null -w '%{http_code}' -m 10 "http://$venue:8091/readyz" || true)
    case "$ready" in
      200) ok "$venue /readyz: the market plane is fresh" ;;
      503) bad "$venue /readyz: market plane warming up" ;;
      *) bad "$venue /readyz unreachable (HTTP $ready)" ;;
    esac
  done
  echo "-- hyperliquid (its market plane and bridge counters)"
  sim_metrics=$(run curl -sf -m 10 http://hyperliquid:8091/metrics || true)
  if echo "$sim_metrics" | grep -q '^venue_follow_ws_up'; then
    ws=$(echo "$sim_metrics" | awk '/^venue_follow_ws_up\{/{print $2}')
    ok "market-plane ws connected: $ws"
  else
    bad "sim /metrics missing venue_follow_ws_up"
  fi

  echo "-- bridge (Core<->EVM, sim-side counters)"
  if echo "$sim_metrics" | grep -q '^venue_bridge_credits_total'; then
    ok "bridge metrics live: $(echo "$sim_metrics" | awk '/^venue_bridge_(credits|completions|refusals|malformed)_total /{printf "%s=%s ", $1, $2}')"
  else
    bad "bridge metrics missing (venue_bridge_*)"
  fi

  echo "-- client-facing info shape"
  if [ "$ready" = "200" ]; then
    meta=$(run curl -sf -m 20 -X POST http://hyperliquid:8090/info -H 'Content-Type: application/json' -d '{"type":"meta"}' || true)
    n=$(echo "$meta" | jq -r '.universe | length' 2>/dev/null || echo 0)
    if [ "${n:-0}" -gt 0 ]; then ok "sim /info meta: $n markets"; else bad "sim /info meta empty"; fi
  else
    info "sim not ready yet; skipping the /info shape check"
  fi
fi

echo
echo "== $pass passed, $fail failed =="
[ "$fail" -eq 0 ]
