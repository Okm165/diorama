#!/usr/bin/env bash
# The release's ramp (`make price-reset`, `[release]` of config/scenario.toml),
# from scripts/price.sh's own `ramp_price` over the tracked rows: a held price
# walks back to its source in `ramp_steps` equal geometric steps - each step
# the same factor, in one direction, the last one the source itself - so the
# -40 % gap's return (837.6 -> 1,396, +67 %) moves under 2 % a step instead of
# 51 % in one (H5, 2026-12-08).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

fail() { echo "price-ramp: FAIL: $*" >&2; exit 1; }

# The two functions, as price.sh defines them (it runs commands at its top
# level, so it is not sourced whole).
eval "$(sed -n '/^py() {/p; /^ramp_price() {/,/^}/p' scripts/price.sh)"
steps=$(awk '/^\[release\]/{f=1;next} /^\[/{f=0} f && /^ramp_steps/{print $3}' config/scenario.toml)
[ -n "$steps" ] && [ "$steps" -gt 1 ] || fail "config/scenario.toml declares no ramp ([release] ramp_steps)"

held=837.6 source=1396
path=$(for i in $(seq 0 "$steps"); do ramp_price "$held" "$source" "$i" "$steps"; done)
python3 -I - "$held" "$source" "$steps" "$path" <<'PY' || exit 1
import sys
from decimal import Decimal
held, source, steps = Decimal(sys.argv[1]), Decimal(sys.argv[2]), int(sys.argv[3])
path = [Decimal(line) for line in sys.argv[4].split()]
assert len(path) == steps + 1, f"{len(path)} prices for {steps} steps"
assert path[0] == held and path[-1] == source, f"from {path[0]} to {path[-1]}"
ratios = [b / a for a, b in zip(path, path[1:])]
assert all(r > 1 for r in ratios), "the price must only move toward the source"
assert max(ratios) - min(ratios) < Decimal("0.000001"), f"unequal steps: {min(ratios)}..{max(ratios)}"
assert max(ratios) < Decimal("1.02"), f"a step of {max(ratios)}: the return must read as a drift"
PY
echo "price ramp: $steps equal geometric steps from the held price to the source, under 2 % each on a -40 % gap's return"

# The ramp never stands in the release's way (2026-12-08: a WBTC pool outside
# its band killed `make price-reset` at ramp step 2, and ETH stayed held at
# 1,155.76, live 1,435, on every plane for everyone): a step that fails ends
# the ramp and returns, so the release that follows it runs; and each step's
# own work counts against its share of ramp_secs (it took over 40 minutes
# for a 30-minute ramp).
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
ramp_case() { # ramp_case <fail at step|0> -> "<status> <sleeps...>"
  ( eval "$(sed -n '/^ramp() {/,/^}/p' scripts/price.sh)"
    RAMP_STEPS=3 RAMP_SECS=180 SCENARIOS=x
    scenarios() { SECONDS=$((SECONDS + 50)); }          # each step's own work: 50 s of its 60
    resolve() { MARKETS=ETH; }
    held_row() { echo '{"scope":"asset","live_oracle":"1400","mark":"1100","posture":"market"}'; }
    sleep() { echo "$1" >> "$tmp/sleeps.$2"; }
    apply_price() { case "$4" in *"ramp $1/"*) echo "price: pools still outside their bands" >&2; exit 1 ;; esac; }
    eval "$(declare -f sleep | sed "s/\$2/$1/")"
    eval "$(declare -f apply_price | sed "s/\$1\\//$1\\//")"
    ramp WETH >/dev/null 2>&1; echo "$? $(cat "$tmp/sleeps.$1" 2>/dev/null | tr '\n' ' ')" )
}
# each sleep is the step's 60 s less its 50 s of work: at most 10, and less by
# the wall seconds the case itself took under load (bash's SECONDS keeps
# ticking), never the whole 60
short() { local s; for s in $1; do [ "$s" -le 10 ] && [ "$s" -gt 0 ] || return 1; done; }
read -r code sleeps <<<"$(ramp_case 0)"
[ "$code" = 0 ] && [ "$(echo $sleeps | wc -w)" = 2 ] && short "$sleeps" \
  || fail "a whole ramp: status $code, sleeps '$sleeps' (want 0 and two sleeps of at most 10: 60 s a step less its 50 s of work)"
read -r code sleeps <<<"$(ramp_case 2)"
[ "$code" = 0 ] && [ "$(echo $sleeps | wc -w)" = 1 ] && short "$sleeps" \
  || fail "a failing step: status $code, sleeps '$sleeps' (want 0 at step 2, after one sleep)"

# A reset cut short hands back before it ends: TERM in the middle of the ramp
# releases every asset at once.
cat > "$tmp/reset.sh" <<SH
set -uo pipefail
PATH_FILE=""
$(sed -n '/^release_path_pools() {/,/^}/p; /^reset_handback() {/,/^}/p; /^reset() {/,/^}/p' scripts/price.sh)
now() { echo now; }; assets() { echo WETH WBTC; }; path_of_hold() { :; }
ramp() { command sleep 30 & wait \$!; }
release() { echo "released \$1" >> "$tmp/released"; }
reset ""
SH
bash "$tmp/reset.sh" >/dev/null 2>&1 & pid=$!
command sleep 1
kill -TERM "$pid" || fail "the reset ended before it was interrupted"
wait "$pid" || true
[ "$(sort "$tmp/released" 2>/dev/null | tr '\n' ' ')" = "released WBTC released WETH " ] \
  || fail "an interrupted reset released '$(cat "$tmp/released" 2>/dev/null | tr '\n' ' ')' (want both assets)"
echo "price ramp: a failing step hands back at once, each step's work counts against its share, an interrupted reset releases every asset"
