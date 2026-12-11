#!/usr/bin/env bash
# The order-lane proof's local stack: one locally booted venue simulator and
# its market plane, all on 127.0.0.1.
#
#   scripts/venue-sim-stack.sh up <dir>   # boot; writes <dir>/stack.env
#   scripts/venue-sim-stack.sh down <dir> # stop; removes the dir
#
# The stack is the real `diorama-venue-service` bin (its poller, WS client,
# freshness gates, order lane and both API surfaces) pointed at a local
# Hyperliquid-shaped upstream (scripts/venue-upstream-mock.py) — no egress
# off the host. `up` waits for /readyz before it returns.
set -euo pipefail

CMD="${1:?usage: venue-sim-stack.sh up|down <dir>}"
DIR="${2:?usage: venue-sim-stack.sh up|down <dir>}"

# Fixed local ports (the fork's direct-mode convention; the upstream mock
# rides two more beside them).
INFO_PORT="${INFO_PORT:-18790}"
CTRL_PORT="${CTRL_PORT:-18791}"
UPSTREAM_REST="${UPSTREAM_REST:-127.0.0.1:18795}"
UPSTREAM_WS="${UPSTREAM_WS:-127.0.0.1:18796}"

repo_root() { cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd; }

bin() {
  if [ -n "${DIORAMA_VENUE_SIM_BIN:-}" ]; then
    echo "$DIORAMA_VENUE_SIM_BIN"
    return
  fi
  (cd "$(repo_root)" && cargo build -q -p diorama-venue-service)
  echo "$(repo_root)/target/debug/diorama-venue-service"
}

write_unit() { # write_unit <path>
  cat > "$1" <<EOF
# The order-lane proof's local venue unit: the real Hyperliquid venue wiring,
# every upstream on 127.0.0.1 (the local upstream mock). The gateway chain's
# address is the defaults' row; nothing answers it here, so the Core<->EVM
# bridge only retries (the proof drives the order lane, not deposits). The
# state root and both listeners are the defaults' keys: the launch overrides
# them (DIORAMA__VENUE__*), never a second home in this file.
[unit]
name = "hyperliquid"
kind = "venue"
# A proof's own stack: its control routes (orders, books, stalls) are what it
# drives (\`[unit] controls\`, off in the deployed units).
controls = true
namespace = "venue-order-proof"

[venue]
protocol = "hyperliquid"
gateway = "hyperevm"
gateway_poll_interval_ms = 1000
verify_signatures = false

[venue.source]
rest = ["http://$UPSTREAM_REST"]
ws = ["ws://$UPSTREAM_WS"]
poll_interval_ms = 500
timeout_secs = 10
reserve_per_minute = 600
markets = ["ETH"]
spot_markets = []

[venue.adapter]
system_gas_stipend_wei = "1000000000000000000"
EOF
}

up() {
  mkdir -p "$DIR/state"
  local sim_bin
  sim_bin="$(bin)"
  write_unit "$DIR/unit.toml"

  python3 "$(repo_root)/scripts/venue-upstream-mock.py" "$UPSTREAM_REST" "$UPSTREAM_WS" \
    > "$DIR/upstream.log" 2>&1 &
  echo $! > "$DIR/upstream.pid"

  DIORAMA__VENUE__STATE_DIR="$DIR/state" \
  DIORAMA__VENUE__API__ADDR=127.0.0.1 \
  DIORAMA__VENUE__API__PORT="$INFO_PORT" \
  DIORAMA__VENUE__CONTROL__ADDR=127.0.0.1 \
  DIORAMA__VENUE__CONTROL__PORT="$CTRL_PORT" \
  "$sim_bin" run --config "$DIR/unit.toml" > "$DIR/sim.log" 2>&1 &
  echo $! > "$DIR/sim.pid"

  cat > "$DIR/stack.env" <<EOF
export SIM_INFO="http://127.0.0.1:$INFO_PORT"
export SIM_CTRL="http://127.0.0.1:$CTRL_PORT"
EOF

  # The readiness wait: the market plane must be warm (meta, ctxs, book, the
  # spot registry) and the WS lane connected before a proof may start.
  local code=""
  for _ in $(seq 1 120); do
    code="$(curl -s -m 2 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$INFO_PORT/readyz" || true)"
    [ "$code" = "200" ] && break
    if ! kill -0 "$(cat "$DIR/sim.pid")" 2>/dev/null; then
      echo "venue-sim-stack: the simulator exited during boot:" >&2
      tail -20 "$DIR/sim.log" >&2
      exit 1
    fi
    sleep 1
  done
  if [ "$code" != "200" ]; then
    echo "venue-sim-stack: the simulator never went ready (last /readyz: $code)" >&2
    tail -20 "$DIR/sim.log" >&2
    exit 1
  fi
  echo "venue-sim-stack: ready (info :$INFO_PORT, control :$CTRL_PORT)"
}

down() {
  for pidfile in sim.pid upstream.pid; do
    if [ -f "$DIR/$pidfile" ]; then
      kill "$(cat "$DIR/$pidfile")" 2>/dev/null || true
      rm -f "$DIR/$pidfile"
    fi
  done
  rm -rf "$DIR"
}

case "${CMD}" in
  up) up ;;
  down) down ;;
  *) echo "usage: venue-sim-stack.sh up|down <dir>" >&2; exit 2 ;;
esac
