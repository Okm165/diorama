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
