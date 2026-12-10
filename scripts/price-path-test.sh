#!/usr/bin/env bash
# The path verb (`make price-path`, scripts/price.sh `path`), over every
# tracked path file and price.sh's own functions:
#
#   1. the steps keep the real fall's shape: they start on the reference,
#      pass every minute's close (scaled), end at `to_pct` exactly, keep its
#      bounces, and no step is larger than `max_step` or nearer than
#      `min_step_secs` to the one before;
#   2. one step writes only the file's feeds, then swaps only the file's
#      stepped pools to the step's price, then waits for chain 1's next block,
#      then moves the venues: neither the venue nor the sale route leads or
#      trails the lender's oracle by a step, and no other feed or pool moves;
#   3. the step is derived, half the file's spread bound (a file stating one is
#      refused), and a path's reset walks back in the path's own step and
#      order: from the held bottom to the source, no step over half the bound,
#      every one through the path's step (feeds, block, venues).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

fail() { echo "price-path: FAIL: $*" >&2; exit 1; }

files=(config/paths/*.toml)
[ -f "${files[0]}" ] || fail "no path file under config/paths"
for file in "${files[@]}"; do
  python3 -I - "$file" <<'PY' || fail "$file: its steps"
import math, subprocess, sys, tomllib
sys.path.insert(0, "scripts")
import price_path
file = sys.argv[1]
spec = price_path.load(file)
assert spec["max_step"] == spec["spread_bound"] / 2, "the step is not half the spread bound"

steps = [tuple(map(float, l.split())) for l in subprocess.run(
    ["python3", "-I", "scripts/price_path.py", file], capture_output=True, text=True, check=True).stdout.splitlines()]
assert steps[0] == (0.0, 0.0), f"the first step {steps[0]} is not the reference"
assert steps[-1][1] == spec["to_pct"], f"ends at {steps[-1][1]}, not {spec['to_pct']}"
scale = spec["to_pct"] / spec["path"][-1]
levels = [round(p * scale, 4) for p in spec["path"]][1:-1]
for level in levels:
    assert any(abs(pct - level) < 1e-3 for _, pct in steps), f"the minute close {level} % is not a step"
for (t0, a), (t1, b) in zip(steps, steps[1:]):
    move = (1 + b / 100) / (1 + a / 100) - 1
    assert abs(move) <= spec["max_step"] + 1e-6, f"a step of {move:.4%} at +{t1} s"
    assert t1 - t0 >= spec["min_step_secs"] - 0.5, f"steps {t1 - t0} s apart at +{t1} s"
ups = sum(1 for a, b in zip(spec["path"], spec["path"][1:]) if b > a)
assert sum(1 for (_, a), (_, b) in zip(steps, steps[1:]) if b > a) >= ups, "a bounce of the real path was dropped"
PY
done

# 2. One step's order and planes, with price.sh's own functions and the
#    cluster stubbed: the file's feed, then a new chain-1 block, then the venue.
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
log="$tmp/calls"
(
  CONF=config/scenario.toml; T_NS=t; PATH_FILE="${files[0]}"; PATH_PLAN=""
  die() { echo "die: $*" >> "$log"; exit 1; }
  eval "$(sed -n '/^conf_in() {/,/^}/p; /^conf() {/p; /^assets() {/p; /^row_of_market() {/,/^}/p; /^py() {/p; /^resolve() {/,/^}/p; /^feeds() {/,/^}/p; /^path_plan() {/,/^}/p; /^path_step() {/,/^}/p' scripts/price.sh)"
  PRINTS_VENUE=hyperliquid
  now() { echo T; }
  sleep() { :; }
  feed_row() { echo '{"decimals": 8}'; }
  feed_post() { echo "feed $1 $3" >> "$log"; }
  # chain 1's head: 100 for the first two reads, then a new block (a file:
  # t_head runs in a command substitution, a subshell)
  echo 0 > "$tmp/reads"
  t_head() { local n; n=$(( $(cat "$tmp/reads") + 1 )); echo "$n" > "$tmp/reads"; echo "head read" >> "$log"; [ "$n" -lt 3 ] && echo 100 || echo 101; }
  venue_hold() { echo "venue $1 $2" >> "$log"; }
  pool_step() { echo "pool $1 $2" >> "$log"; echo "swapped"; }
  resolve "$(path_plan | jq -r .asset)"
  path_step "$(path_plan | jq -r .asset)" 1200 market test > /dev/null
) || fail "the step did not run: $(cat "$log" 2>/dev/null)"
want_feeds=$(python3 -I scripts/price_path.py "${files[0]}" --json | jq -r '.feeds | length')
[ "$(grep -c '^feed ' "$log")" = "$want_feeds" ] || fail "feeds written: $(grep '^feed ' "$log" | tr '\n' ';') (the file lists $want_feeds)"
first_venue=$(grep -n '^venue ' "$log" | head -1 | cut -d: -f1)
last_feed=$(grep -n '^feed ' "$log" | tail -1 | cut -d: -f1)
# the third head read is the first to see a new block: all three before the venue
heads=$(head -n "${first_venue:-0}" "$log" | grep -c '^head read' || true)
[ -n "$first_venue" ] && [ "$last_feed" -lt "$first_venue" ] || fail "the venue moved before the feed: $(tr '\n' ';' < "$log")"
[ "$heads" -ge 3 ] || fail "the venue moved before chain 1's next block ($heads head reads): $(tr '\n' ';' < "$log")"
grep -q 'ETH/USD (Aave)' "$log" && ! grep -q 'guard' "$log" || fail "a feed the file does not list was written: $(tr '\n' ';' < "$log")"
want_pools=$(python3 -I scripts/price_path.py "${files[0]}" --json | jq -r '.step_pools | sort | join(" ")')
[ "$(grep '^pool ' "$log" | awk '{print $2}' | sort | tr '\n' ' ' | sed 's/ $//')" = "$want_pools" ] \
  || fail "pools stepped: $(grep '^pool ' "$log" | tr '\n' ';') (the file steps: $want_pools)"
grep -q '^pool .* 1200$' "$log" || fail "a pool was not stepped to the step's price: $(grep '^pool ' "$log" | tr '\n' ';')"
first_pool=$(grep -n '^pool ' "$log" | head -1 | cut -d: -f1)
[ "$last_feed" -lt "$first_pool" ] && [ "$first_pool" -lt "$first_venue" ] \
  || fail "the order is not feeds, pools, venues: $(tr '\n' ';' < "$log")"
# 3. A file that states its step is refused; the walk back of a path's reset.
printf 'max_step = 0.005\n' | cat "${files[0]}" - > "$tmp/stated.toml"
if python3 -I scripts/price_path.py "$tmp/stated.toml" >/dev/null 2>&1; then fail "a file stating max_step was read"; fi
back="$tmp/back"
(
  CONF=config/scenario.toml; PATH_FILE="${files[0]}"; PATH_PLAN=""; RAMP_STEPS=30; RAMP_SECS=1800; INSTANT=""
  die() { echo "die: $*" >> "$back"; exit 1; }
  eval "$(sed -n '/^py() {/p; /^path_plan() {/,/^}/p; /^ramp_price() {/,/^}/p; /^ramp() {/,/^}/p' scripts/price.sh)"
  scenarios() { SCENARIOS=x; }
  resolve() { MARKETS=ETH; }
  held_row() { echo '{"scope":"asset","live_oracle":"1471.9","mark":"1192.239","posture":"market"}'; }
  sleep() { :; }
  path_step() { echo "path $2" >> "$back"; }
  apply_price() { echo "apply $2" >> "$back"; }
  ramp WETH > /dev/null
) || fail "the walk back did not run: $(cat "$back" 2>/dev/null)"
python3 -I - "$back" "${files[0]}" <<'PY' || exit 1
import sys
sys.path.insert(0, "scripts")
import price_path
spec = price_path.load(sys.argv[2])
calls = open(sys.argv[1]).read().split()
assert "apply" not in calls, "a step of the walk back went through apply_price, not the path's order"
prices = [1192.239] + [float(x) for kind, x in zip(calls[::2], calls[1::2]) if kind == "path"] + [1471.9]
assert len(prices) >= 3, f"no walk back: {calls}"
worst = max(abs(b / a - 1) for a, b in zip(prices, prices[1:]))
assert worst <= spec["max_step"] + 1e-9, f"a walk-back step of {worst:.4%} (at most {spec['max_step']:.4%})"
assert all(b > a for a, b in zip(prices, prices[1:])), "the walk back does not only rise toward the source"
print(f"  walk back: {len(prices) - 1} steps, the largest {worst:.4%}")
PY

echo "price path: ${#files[@]} path file(s) keep their real fall's shape in steps under their cap; a step writes only its file's feeds, then steps its pools, waits a chain-1 block, then moves the venues; the step is half the spread bound, and a path's reset walks back in that step and order"
