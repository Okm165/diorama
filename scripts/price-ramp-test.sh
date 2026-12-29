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

# The ramp never releases early: a step that does not hold is applied again at
# the same price, after the step's share of ramp_secs, until it holds, and the
# walk then goes on from that step; each step's own work counts against its
# share of ramp_secs, so the ramp lasts ramp_secs when every step holds.
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
HELD_ROW='{"scope":"asset","live_oracle":"1400","mark":"1100","posture":"market"}'
ramp_case() { # ramp_case <step that fails once|0> -> "<status> <steps applied...> | <sleeps...>"
  ( eval "$(sed -n '/^retried() {/,/^}/p; /^ramp() {/,/^}/p' scripts/price.sh)"
    RAMP_STEPS=3 RAMP_SECS=180 SCENARIOS=x CASE="ramp$1" FAIL_AT="$1"
    scenarios() { SECONDS=$((SECONDS + 50)); }          # each step's own work: 50 s of its 60
    resolve() { MARKETS=ETH ROW=WETH; }
    held_row() { echo "$HELD_ROW"; }
    sleep() { echo "$1" >> "$tmp/sleeps.$CASE"; }
    apply_price() {
      local step=${4#*ramp }; step=${step%%/*}
      echo "$step" >> "$tmp/applies.$CASE"
      if [ "$step" = "$FAIL_AT" ] && [ ! -e "$tmp/failed.$CASE" ]; then
        : > "$tmp/failed.$CASE"; echo "price: pools still outside their bands" >&2; exit 1
      fi
    }
    rc=0; ramp WETH >/dev/null 2>&1 || rc=$?; echo "$rc $(tr '\n' ' ' < "$tmp/applies.$CASE" 2>/dev/null)| $(tr '\n' ' ' < "$tmp/sleeps.$CASE" 2>/dev/null)" )
}
# a step's sleep is its 60 s less its 50 s of work: at most 10, and less by the
# wall seconds the case itself took under load (bash's SECONDS keeps ticking),
# never the whole 60; a retry waits the whole share, 60
short() { [ "$1" -le 10 ] && [ "$1" -gt 0 ]; }
sleeps_are() { # sleeps_are "<sleeps>" <s|60>...: each sleep short (s) or exactly the share (60), in order
  local -a got=($1); shift; local -a want=("$@"); local i
  [ "${#got[@]}" = "${#want[@]}" ] || return 1
  for ((i = 0; i < ${#want[@]}; i++)); do
    case "${want[i]}" in s) short "${got[i]}" || return 1 ;; *) [ "${got[i]}" = "${want[i]}" ] || return 1 ;; esac
  done
}
IFS='|' read -r head sleeps <<<"$(ramp_case 0)"; read -r code applied <<<"$head"
[ "$code" = 0 ] && [ "$applied" = "1 2" ] && sleeps_are "$sleeps" s s \
  || fail "a whole ramp: status $code, steps '$applied', sleeps '$sleeps' (want 0, steps 1 2, two sleeps of at most 10)"
IFS='|' read -r head sleeps <<<"$(ramp_case 2)"; read -r code applied <<<"$head"
[ "$code" = 0 ] && [ "$applied" = "1 2 2" ] && sleeps_are "$sleeps" s 60 s \
  || fail "a step that fails once: status $code, steps '$applied', sleeps '$sleeps' (want 0, steps 1 2 2: step 2 applied again after the share's 60 s, never released)"
# a path's walk back moves its assets together in each step: the same, its
# step that fails once applied again, never released
path_case() { # path_case <step that fails once> -> "<status> <steps applied...> | <sleeps...>"
  ( eval "$(sed -n '/^retried() {/,/^}/p; /^ramp() {/,/^}/p' scripts/price.sh)"
    RAMP_STEPS=3 RAMP_SECS=180 SCENARIOS=x CASE="path$1" FAIL_AT="$1" PATH_FILE=x
    scenarios() { SECONDS=$((SECONDS + 50)); }
    resolve() { MARKETS=ETH ROW=WETH; }
    held_row() { echo "$HELD_ROW"; }
    path_assets() { echo WETH; }
    python3() { echo 3; }                                # the path's own step count: the release's 3
    sleep() { echo "$1" >> "$tmp/sleeps.$CASE"; }
    path_step_all() {
      local step=${2#*ramp }; step=${step%%/*}
      echo "$step" >> "$tmp/applies.$CASE"
      if [ "$step" = "$FAIL_AT" ] && [ ! -e "$tmp/failed.$CASE" ]; then
        : > "$tmp/failed.$CASE"; echo "price: pools still outside their bands" >&2; exit 1
      fi
    }
    rc=0; ramp WETH >/dev/null 2>&1 || rc=$?; echo "$rc $(tr '\n' ' ' < "$tmp/applies.$CASE" 2>/dev/null)| $(tr '\n' ' ' < "$tmp/sleeps.$CASE" 2>/dev/null)" )
}
IFS='|' read -r head sleeps <<<"$(path_case 1)"; read -r code applied <<<"$head"
[ "$code" = 0 ] && [ "$applied" = "1 1 2" ] && sleeps_are "$sleeps" 60 s s \
  || fail "a path's step that fails once: status $code, steps '$applied', sleeps '$sleeps' (want 0, steps 1 1 2: step 1 applied again after the share's 60 s, never released)"

# A step is settled on the moved asset's own pools alone: a pool of another row
# outside its band (its own market moving, the arbitrageur still trading it
# back) neither fails the step nor costs it a pass; the moved asset's own pool
# outside its band after three passes fails it, named.
settled_case() { # settled_case <moved row> <the keeper's status> -> "<status> <passes>"
  ( eval "$(sed -n '/^pools_settled() {/,/^}/p' scripts/price.sh)"
    V_NS=x
    http() { cat "$tmp/status.json"; }
    pool_pass() { echo pass >> "$tmp/passes"; }
    die() { echo "price: $*" >&2; exit 1; }
    : > "$tmp/passes"; printf '%s' "$2" > "$tmp/status.json"
    rc=0; ( pools_settled "$1" ) >/dev/null 2>"$tmp/said" || rc=$?; echo "$rc $(wc -l < "$tmp/passes")" )
}
weth_out='{"pools":[{"chain":"1","asset":"WETH","state":"outside"},{"chain":"1","asset":"WBTC","state":"inside"},{"chain":"1","asset":"WBTC","state":"inside"}]}'
wbtc_out='{"pools":[{"chain":"1","asset":"WETH","state":"inside"},{"chain":"1","asset":"WBTC","state":"outside"}]}'
got=$(settled_case WBTC "$weth_out")
[ "$got" = "0 0" ] || fail "a WBTC step with only WETH's pool outside: '$got' (want '0 0': settled, no pass)"
got=$(settled_case WBTC "$wbtc_out"); said=$(cat "$tmp/said")
[ "$got" = "1 3" ] && [ -n "$(printf '%s' "$said" | grep -F "WBTC on chain 1")" ] \
  || fail "a WBTC step with its own pool outside: '$got', said '$said' (want '1 3', naming WBTC on chain 1)"
got=$(settled_case WETH "$weth_out")
[ "$got" = "1 3" ] || fail "a WETH step with its own pool outside: '$got' (want '1 3')"

# The walk back of one asset with another row's pool out of band all the way:
# the ramp as price.sh runs it (ramp, its step, the step's settle), every plane
# but the keeper's status stubbed: each step is applied once, none retried.
unrelated_case() {
  ( eval "$(sed -n '/^retried() {/,/^}/p; /^ramp() {/,/^}/p; /^apply_price() {/,/^}/p; /^pools_settled() {/,/^}/p' scripts/price.sh)"
    RAMP_STEPS=3 RAMP_SECS=180 SCENARIOS=x V_NS=x POOL_999=""
    scenarios() { SECONDS=$((SECONDS + 50)); }
    resolve() { MARKETS=BTC ROW=WBTC; }
    held_row() { echo "$HELD_ROW"; }
    sleep() { echo "$1" >> "$tmp/sleeps.unrelated"; }
    now() { echo now; }; feeds() { :; }; pool_pass() { :; }
    venue_hold() { echo "$2" >> "$tmp/held.unrelated"; echo held; }
    http() { printf '%s' "$weth_out"; }
    die() { echo "price: $*" >&2; exit 1; }
    rc=0; ramp WBTC >/dev/null 2>&1 || rc=$?; echo "$rc $(cat "$tmp/held.unrelated" 2>/dev/null | wc -l) $(cat "$tmp/sleeps.unrelated" 2>/dev/null | wc -l)" )
}
got=$(unrelated_case)
[ "$got" = "0 2 2" ] \
  || fail "a WBTC walk back with WETH's pool outside: '$got' (want '0 2 2': both steps applied once, two step sleeps, no retry, no early release)"
echo "price ramp: a step that does not hold is applied again, never released; a step settles on its own asset's pools; another row's pool out of band leaves the walk whole"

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
echo "price ramp: an interrupted reset releases every asset"
