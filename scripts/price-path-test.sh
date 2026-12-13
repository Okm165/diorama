#!/usr/bin/env bash
# The path verb (`make price-path`, scripts/price.sh `path`), over every
# tracked path file and price.sh's own functions:
#
#   1. the steps keep the real fall's shape for every asset: they start on
#      the reference, pass every minute's close (scaled to the asset's
#      target), end at its target exactly, keep its bounces, and no asset's
#      step is larger than half its spread bound (a file stating a step is
#      refused) or nearer than `min_step_secs` to the one before;
#   2. one step of several assets moves their venues first, then exactly
#      their stepped pools, each to its asset's price, in ONE joint step (one
#      transaction, one block), then writes exactly their files' feeds: the
#      venues lead as price discovery does, the pools and oracles follow,
#      no asset leads another, and no other feed or pool moves;
#   3. a path's reset walks every asset of it back together, in that order,
#      no asset's step over half its bound, never through `apply_price`;
#   4. a resume (FROM=<step> ORIGIN=...) starts at that step, priced from the
#      path's own start, never from a live reference, and takes a venue the
#      cut path still holds;
#   5. a path's pool hold outlives a path slower than planned: it lasts far
#      past three times the path and its walk back, and ends only by the
#      reset's release, which a reset that fails on its own still sends;
#   6. a jump file (`jump = true`) is one step per close, whatever its size,
#      `minute_secs` apart, ending exactly at its target, and its walk back
#      takes the file's `back_step` when it states one, else the asset's
#      step (half its spread bound);
#   7. a path starts from where an earlier path left its asset held, from
#      the held price, counts its walk back to the live source, and still
#      refuses a hold that is not a path's;
#   8. outside a recorded test run every verb that moves or holds a price
#      refuses before it reaches the cluster (the owner's decision,
#      2026-12-13), and the venue order proof refuses (2026-12-11);
#   9. a run opens on every plane the asset names (each venue with its
#      markets, each chain's engine with its feeds), with its id, asset,
#      stated move, steps, who and deadline, before anything moves; its move
#      is the asset's; its end reaches every plane; a run without who or a
#      deadline is refused.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

fail() { echo "price-path: FAIL: $*" >&2; exit 1; }

files=(config/paths/*.toml)
[ -f "${files[0]}" ] || fail "no path file under config/paths"
for file in "${files[@]}"; do
  python3 -I - "$file" <<'PY' || fail "$file: its steps"
import subprocess, sys
sys.path.insert(0, "scripts")
import price_path
file = sys.argv[1]
spec = price_path.load(file)
rows = [list(map(float, l.split())) for l in subprocess.run(
    ["python3", "-I", "scripts/price_path.py", file], capture_output=True, text=True, check=True).stdout.splitlines()]
assert rows[0] == [0.0] + [0.0] * len(spec["asset"]), f"the first step {rows[0]} is not the reference"
if spec.get("jump"):
    sys.exit(0)  # a jump's steps are law 6's
for t0, t1 in zip(rows, rows[1:]):
    assert t1[0] - t0[0] >= spec["min_step_secs"] - 0.5, f"steps {t1[0] - t0[0]} s apart at +{t1[0]} s"
for col, asset in enumerate(spec["asset"], start=1):
    name = asset["name"]
    assert asset["max_step"] == asset["spread_bound"] / 2, f"{name}: the step is not half the spread bound"
    assert rows[-1][col] == asset["to_pct"], f"{name} ends at {rows[-1][col]}, not {asset['to_pct']}"
    scale = asset["to_pct"] / spec["path"][-1]
    for level in [round(p * scale, 4) for p in spec["path"]][1:-1]:
        assert any(abs(r[col] - level) < 1e-3 for r in rows), f"{name}: the minute close {level} % is not a step"
    worst = max(abs((1 + b[col] / 100) / (1 + a[col] / 100) - 1) for a, b in zip(rows, rows[1:]))
    assert worst <= asset["max_step"] + 1e-6, f"{name}: a step of {worst:.4%}"
    ups = sum(1 for a, b in zip(spec["path"], spec["path"][1:]) if (b - a) * scale > 0)
    assert sum(1 for a, b in zip(rows, rows[1:]) if (b[col] - a[col]) * scale > 0) >= ups, f"{name}: a bounce was dropped"
PY
done
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
printf '\n[[asset]]\nname = "X"\nto_pct = -1.0\nspread_bound = 0.01\nmax_step = 0.005\nfeeds = []\nstep_pools = []\n' | cat "${files[0]}" - > "$tmp/stated.toml"
if python3 -I scripts/price_path.py "$tmp/stated.toml" >/dev/null 2>&1; then fail "a file stating max_step was read"; fi

# The joint file: two assets or more.
joint=""
for file in "${files[@]}"; do
  [ "$(python3 -I scripts/price_path.py "$file" --json | jq '.assets | length')" -ge 2 ] && { joint=$file; break; }
done
[ -n "$joint" ] || fail "no path file moves two assets together"
plan=$(python3 -I scripts/price_path.py "$joint" --json)

# 2. One joint step, price.sh's own functions, the cluster stubbed.
log="$tmp/calls"
(
  CONF=config/scenario.toml; T_NS=t; PATH_FILE="$joint"; PATH_PLAN=""
  die() { echo "die: $*" >> "$log"; exit 1; }
  eval "$(sed -n '/^conf_in() {/,/^}/p; /^conf() {/p; /^assets() {/p; /^row_of_market() {/,/^}/p; /^py() {/p; /^resolve() {/,/^}/p; /^feeds() {/,/^}/p; /^path_plan() {/,/^}/p; /^path_assets() {/p; /^path_asset() {/p; /^path_step_all() {/,/^}/p; /^path_step() {/p' scripts/price.sh)"
  PRINTS_VENUE=hyperliquid
  now() { echo T; }
  sleep() { :; }
  feed_row() { echo '{"decimals": 8}'; }
  feed_post() { echo "feed $1 $3" >> "$log"; }
  venue_hold() { echo "venue $1 $2" >> "$log"; }
  pool_step() { echo "pool alone $1 $2" >> "$log"; echo "swapped"; }
  pools_step() { echo "bundle" >> "$log"; echo "$1" | jq -r '.pools[] | "pool \(.pool) \(.price)"' >> "$log"; }
  pairs=(); price=1000
  for a in $(path_assets); do pairs+=("$a" "$price"); price=$((price + 1000)); done
  path_step_all market test "${pairs[@]}" > /dev/null
) || fail "the joint step did not run: $(cat "$log" 2>/dev/null)"
want_feeds=$(echo "$plan" | jq '[.assets[].feeds[]] | length')
[ "$(grep -c '^feed ' "$log")" = "$want_feeds" ] || fail "feeds written: $(grep '^feed ' "$log" | tr '\n' ';') (the file lists $want_feeds)"
want_pools=$(echo "$plan" | jq -r '[.assets[].step_pools[]] | sort | join(" ")')
[ "$(grep '^pool ' "$log" | awk '{print $2}' | sort | tr '\n' ' ' | sed 's/ $//')" = "$want_pools" ] \
  || fail "pools stepped: $(grep '^pool ' "$log" | tr '\n' ';') (the file steps: $want_pools)"
price=1000
for a in $(echo "$plan" | jq -r '.assets[].name'); do
  for pool in $(echo "$plan" | jq -r --arg a "$a" '.assets[] | select(.name == $a) | .step_pools[]'); do
    grep -q "^pool $pool $price\$" "$log" || fail "$a's pool $pool not stepped to its price $price: $(grep '^pool ' "$log" | tr '\n' ';')"
  done
  price=$((price + 1000))
done
[ "$(grep -c '^bundle' "$log")" = 1 ] && ! grep -q '^pool alone' "$log" || fail "the pools were not stepped in one joint step: $(tr '\n' ';' < "$log")"
last_venue=$(grep -n '^venue ' "$log" | tail -1 | cut -d: -f1)
bundle=$(grep -n '^bundle' "$log" | cut -d: -f1)
last_pool=$(grep -n '^pool ' "$log" | tail -1 | cut -d: -f1)
first_feed=$(grep -n '^feed ' "$log" | head -1 | cut -d: -f1)
[ "$last_venue" -lt "$bundle" ] && [ "$last_pool" -lt "$first_feed" ] || fail "the order is not all venues, one pool bundle, all feeds: $(tr '\n' ';' < "$log")"
written=$(grep '^feed ' "$log" | sed -E 's/^feed ([0-9]+) .*"name":"([^"]*)".*/\1 \2/' | sort | tr '\n' ';')
listed=$(echo "$plan" | jq -r '.assets[].feeds[]' | sort | tr '\n' ';')
[ "$written" = "$listed" ] || fail "the feeds written ($written) are not the file's ($listed)"
[ "$(grep -c '^venue ' "$log")" -ge "$(echo "$plan" | jq '.assets | length')" ] || fail "an asset's venue was not moved: $(tr '\n' ';' < "$log")"

# 3. The walk back of the joint path's reset.
walklog="$tmp/walk"
(
  CONF=config/scenario.toml; PATH_FILE="$joint"; PATH_PLAN=""; RAMP_STEPS=30; RAMP_SECS=1800; INSTANT=""
  die() { echo "die: $*" >> "$walklog"; exit 1; }
  eval "$(sed -n '/^py() {/p; /^path_plan() {/,/^}/p; /^path_assets() {/p; /^ramp_price() {/,/^}/p; /^ramp() {/,/^}/p' scripts/price.sh)"
  scenarios() { SCENARIOS=x; }
  resolve() { MARKETS=$1; }
  held_row() { case "$1" in WETH) echo '{"scope":"asset","live_oracle":"1471.9","mark":"1192.239","posture":"market"}' ;;
                            *) echo '{"scope":"asset","live_oracle":"48000","mark":"40800","posture":"market"}' ;; esac; }
  sleep() { :; }
  path_step_all() { shift 2; echo "step $*" >> "$walklog"; }
  apply_price() { echo "apply $1 $2" >> "$walklog"; }
  ramp $(path_assets) > /dev/null
) || fail "the walk back did not run: $(cat "$walklog" 2>/dev/null)"
python3 -I - "$walklog" "$joint" <<'PY' || exit 1
import sys
sys.path.insert(0, "scripts")
import price_path
spec = price_path.load(sys.argv[2])
lines = open(sys.argv[1]).read().splitlines()
assert not any(l.startswith("apply") for l in lines), "a walk-back step went through apply_price, not the path's order"
start = {"WETH": (1192.239, 1471.9), "WBTC": (40800.0, 48000.0)}
for asset in spec["asset"]:
    name = asset["name"]
    prices = [start[name][0]]
    for l in lines:
        cells = l.split()[1:]
        assert len(cells) == 2 * len(spec["asset"]), f"a step moved {len(cells) // 2} assets, not all: {l}"
        prices.append(float(cells[cells.index(name) + 1]))
    prices.append(start[name][1])
    worst = max(abs(b / a - 1) for a, b in zip(prices, prices[1:]))
    assert worst <= asset["max_step"] + 1e-9, f"{name}: a walk-back step of {worst:.4%} (at most {asset['max_step']:.4%})"
    assert all(b > a for a, b in zip(prices, prices[1:])), f"{name}: the walk back does not only rise"
    print(f"  walk back {name}: {len(prices) - 1} steps, the largest {worst:.4%}")
PY


# 4. A resume: the joint path from step 57, dry, priced from its start.
resumelog="$tmp/resume"
origin=(1446.47 46945)
(
  CONF=config/scenario.toml; PATH_PLAN=""; ORIGIN="${origin[*]}"
  die() { echo "die: $*" >> "$resumelog"; exit 1; }
  eval "$(sed -n '/^conf_in() {/,/^}/p; /^conf() {/p; /^assets() {/p; /^row_of_market() {/,/^}/p; /^py() {/p; /^resolve() {/,/^}/p; /^feeds() {/,/^}/p; /^path_plan() {/,/^}/p; /^path_assets() {/p; /^path_asset() {/p; /^path() {/,/^}/p' scripts/price.sh)"
  now() { echo T; }
  check_mode() { :; }; need_scenarios() { :; }; scenarios() { :; }; check_move() { :; }
  held_row() { echo '{"scope":"asset"}'; }
  reference() { echo "a live reference was read" >> "$resumelog"; echo 1; }
  path "$joint" market 1 57 >> "$resumelog"
) || fail "the resume did not run: $(cat "$resumelog" 2>/dev/null)"
! grep -q "live reference\|^die" "$resumelog" || fail "the resume read a live reference or refused a held venue: $(grep -E 'live|die' "$resumelog")"
want=$(python3 -I scripts/price_path.py "$joint" --targets "${origin[@]}" | tail -n +58 | awk '{ printf "%s %s\n", $3, $5 }')
got=$(grep -E '^  step +[0-9]+  \+' "$resumelog" | sed -E 's/^  step +[0-9]+ +\+ *[0-9]+ s//' | awk '{ printf "%s %s\n", $3, $6 }')
[ "$(grep -E '^  step +[0-9]+  \+' "$resumelog" | head -1 | awk '{print $2}')" = 57 ] || fail "the resume does not start at step 57: $(grep -m1 'step' "$resumelog")"
[ "$got" = "$want" ] || fail "the resume's prices are not the path's from its start: $(echo "$got" | head -2 | tr '\n' ';') vs $(echo "$want" | head -2 | tr '\n' ';')"
echo "  resume: steps 57-$(( $(python3 -I scripts/price_path.py "$joint" | wc -l) - 1 )) priced from the start ${origin[*]}"
# 5. A path's pool hold outlives a path slower than planned.
holdlog="$tmp/holds"
(
  CONF=config/scenario.toml; PATH_PLAN=""; RAMP_SECS=1800; SCENARIOS=""
  die() { echo "die: $*" >> "$holdlog"; exit 1; }
  eval "$(sed -n '/^conf_in() {/,/^}/p; /^conf() {/p; /^assets() {/p; /^row_of_market() {/,/^}/p; /^py() {/p; /^resolve() {/,/^}/p; /^feeds() {/,/^}/p; /^path_plan() {/,/^}/p; /^path_assets() {/p; /^path_asset() {/p; /^PATH_HOLD_SECS=/p; /^path() {/,/^}/p' scripts/price.sh)"
  now() { echo T; }; sleep() { :; }
  check_mode() { :; }; need_scenarios() { :; }; scenarios() { :; }; check_move() { :; }; market_caveat() { :; }
  held_row() { :; }; reference() { echo 1000; }; path_step_all() { :; }; pools_settled() { :; }; status_asset() { :; }
  keeper_control() { echo "keeper $1 $2" >> "$holdlog"; }
  path "$joint" market "" > /dev/null
) || fail "the path did not run: $(cat "$holdlog" 2>/dev/null)"
planned=$(( $(python3 -I scripts/price_path.py "$joint" | tail -1 | awk '{print $1}') + 1800 ))
seconds=$(grep '^keeper arbitrage/hold ' "$holdlog" | sed 's/^keeper arbitrage\/hold //' | jq -s 'map(.seconds) | min')
[ -n "$seconds" ] && [ "$seconds" != null ] || fail "the path held no pool: $(cat "$holdlog")"
[ "$seconds" -ge $((3 * planned)) ] && [ "$seconds" -ge 86400 ] \
  || fail "a pool hold of $seconds s ends inside a path three times slower than its $planned s (path and walk back)"
(
  CONF=config/scenario.toml; PATH_PLAN=""; PATH_FILE="$joint"; SCENARIOS=""
  die() { echo "die: $*" >> "$holdlog"; exit 1; }
  eval "$(sed -n '/^conf_in() {/,/^}/p; /^conf() {/p; /^assets() {/p; /^row_of_market() {/,/^}/p; /^py() {/p; /^resolve() {/,/^}/p; /^path_plan() {/,/^}/p; /^path_assets() {/p; /^release_path_pools() {/,/^}/p; /^reset_handback() {/,/^}/p; /^reset() {/,/^}/p' scripts/price.sh)"
  now() { echo T; }
  path_of_hold() { :; }; release() { echo "release $1" >> "$holdlog"; }; status_asset() { :; }
  keeper_control() { echo "keeper $1 $2" >> "$holdlog"; echo '{"released": true}'; }
  ramp() { die "a walk-back step failed"; }
  reset WETH > /dev/null 2>&1
) && fail "the failing reset exited 0"
for pool in $(echo "$plan" | jq -r '.hold_pools[]'); do
  grep -q "^keeper arbitrage/release .*$pool" "$holdlog" || fail "a reset that failed on its own left $pool held: $(tr '\n' ';' < "$holdlog")"
done
for a in $(echo "$plan" | jq -r '.assets[].name'); do
  grep -q "^release $a\$" "$holdlog" || fail "a reset that failed on its own left $a held: $(tr '\n' ';' < "$holdlog")"
done
echo "  holds: a path's pool hold lasts $seconds s against $planned s planned, and a failed reset releases it"
# 6. A jump file: one step per close, whatever its size; its walk back takes the asset's step.
jumps=0
for file in "${files[@]}"; do
  [ "$(python3 -I scripts/price_path.py "$file" --json | jq '.jump')" = true ] || continue
  jumps=$((jumps + 1))
  python3 -I - "$file" <<'PY' || fail "$file: its jump"
import subprocess, sys
sys.path.insert(0, "scripts")
import price_path
file = sys.argv[1]
spec = price_path.load(file)
rows = [list(map(float, l.split())) for l in subprocess.run(
    ["python3", "-I", "scripts/price_path.py", file], capture_output=True, text=True, check=True).stdout.splitlines()]
assert len(rows) == len(spec["path"]), f"{len(rows) - 1} steps for {len(spec['path']) - 1} closes"
for m, row in enumerate(rows):
    assert row[0] == m * spec["minute_secs"], f"step {m} at +{row[0]} s, not +{m * spec['minute_secs']}"
for col, asset in enumerate(spec["asset"], start=1):
    scale = asset["to_pct"] / spec["path"][-1]
    want = [round(p * scale, 4) for p in spec["path"]]
    want[-1] = asset["to_pct"]
    assert [r[col] for r in rows] == want, f"{asset['name']}: {[r[col] for r in rows]} are not its closes {want}"
    end = 1 + asset["to_pct"] / 100
    back = price_path.back_steps(spec, [(end, 1.0)], 1)
    step = spec.get("back_step", asset["max_step"])
    assert (1 / end) ** (1 / back) - 1 <= step + 1e-9, f"{asset['name']}: a walk-back step over {step}"
    assert (1 / end) ** (1 / (back - 1)) - 1 > step, f"{asset['name']}: {back} walk-back steps where fewer of at most {step} do"
print(f"  jump {file}: {len(rows) - 1} step(s) to {spec['asset'][0]['to_pct']} %, walked back in {back} steps")
PY
done
[ "$jumps" -ge 1 ] || fail "no path file is a jump"
# 7. A path continues from an earlier path's hold; a hold that is not a path's is refused.
first_jump=""
for f in "${files[@]}"; do
  [ "$(python3 -I scripts/price_path.py "$f" --json | jq '.jump')" = true ] && { first_jump=$f; break; }
done
chain_case() { # chain_case <held reason> -> the path's output, or its refusal
  (
    CONF=config/scenario.toml; PATH_PLAN=""; SCENARIOS="x"; HELD_BY="$1"
    die() { echo "die: $*"; exit 1; }
    eval "$(sed -n '/^conf_in() {/,/^}/p; /^conf() {/p; /^assets() {/p; /^row_of_market() {/,/^}/p; /^py() {/p; /^resolve() {/,/^}/p; /^feeds() {/,/^}/p; /^path_plan() {/,/^}/p; /^path_assets() {/p; /^path_asset() {/p; /^continues_path() {/,/^}/p; /^path() {/,/^}/p' scripts/price.sh)"
    now() { echo T; }; check_mode() { :; }; need_scenarios() { :; }; scenarios() { :; }; check_move() { :; }
    held_row() { jq -cn --arg r "$HELD_BY" '{scope: "asset", reason: $r, live_oracle: "1450"}'; }
    reference() { echo 1160.28; }
    path "$first_jump" market 1
  ) 2>&1
}
out=$(chain_case "make price-path FILE=$first_jump step 1/1") || true
echo "$out" | grep -q "continues from the held price" && echo "$out" | grep -q "dry run: nothing was moved" \
  || fail "a path did not continue from an earlier path's hold: $(echo "$out" | tr '\n' ';' | cut -c1-200)"
echo "$out" | grep -qE "step +1 .* 928\.224" || fail "the continued path is not priced from the held 1160.28: $(echo "$out" | grep step | tr '\n' ';')"
want_back=$(python3 -I scripts/price_path.py "$first_jump" --back 1 928.224 1450)
echo "$out" | grep -qE "back \(.*\): $want_back steps .*still 1450" \
  || fail "the walk back is not counted to the live source 1450 ($want_back steps): $(echo "$out" | grep back)"
out=$(chain_case "make price ASSET=WETH PCT=-10") || true
echo "$out" | grep -q "^die: .*already held by a scenario" || fail "a hold that is not a path's was not refused: $(echo "$out" | tr '\n' ';' | cut -c1-200)"
echo "  chain: a path continues from an earlier path's hold at the held price; a hold by hand is refused"
# 8. Outside a run, every price override refuses before it reaches the cluster.
for verb in move basis outage hold path; do
  out=$(KUBECTL=false RUN= ./scripts/price.sh "$verb" WETH 2>&1) && fail "price.sh $verb ran"
  echo "$out" | grep -q "only inside a recorded test run" || fail "price.sh $verb did not refuse outside a run: $out"
done
out=$(KUBECTL=false bash scripts/venue-order-proof.sh 2>&1) && fail "venue-order-proof ran"
echo "$out" | grep -q "disabled by the owner's order" || fail "venue-order-proof did not refuse by the order: $(echo "$out" | head -2)"
echo "  overrides: outside a run every price move and hold refuses, and the order proof refuses"

# 9. A run opens on every plane before it moves; its end reaches every plane.
runlog="$tmp/run"
(
  die() { echo "die: $*" >> "$runlog"; exit 1; }
  eval "$(sed -n '/^run_body() {/,/^}/p; /^feeds_on() {/p; /^run_start() {/,/^}/p; /^run_end() {/,/^}/p' scripts/price.sh)"
  V_NS=v
  now() { echo T; }
  engine_ns() { [ "$1" = 1 ] && echo t || echo v; }
  venues() { echo "v/hyperliquid v/lighter"; }
  resolve() { MARKETS=ETH; POOL_999=""; }
  feeds() { printf '999 ETH/USD\n1 WETH/USD (guard)\n1 ETH/USD (Aave)\n'; }
  drop_unseeded() { :; }
  plane_post() {
    echo "post $2 $3 $4" >> "$runlog"
    case "$2:$3" in lighter:*/run/start) ;; *run/start) echo '{}' ;; *run/end) echo '{"names":["x"]}' ;; esac
  }
  move() { echo "move $*" >> "$runlog"; }
  run_start weth-18 WETH "" -18 2 30 market 30 master
  run_end weth-18
) > /dev/null || fail "the run did not run: $(cat "$runlog" 2>/dev/null)"
python3 -I - "$runlog" <<'PY' || exit 1
import json, sys
lines = open(sys.argv[1]).read().splitlines()
starts = [l for l in lines if "/run/start " in l]
moves = [i for i, l in enumerate(lines) if l.startswith("move ")]
assert len(moves) == 1 and all(lines.index(l) < moves[0] for l in starts), f"a plane opened after the move: {lines}"
assert lines[moves[0]] == "move WETH  -18 2 30 market", lines[moves[0]]
body = lambda who: json.loads([l for l in starts if l.split()[1] == who][0].split(" ", 3)[3])
venue = body("hyperliquid")
assert venue == {"id": "weth-18", "asset": "WETH", "names": ["ETH"], "moves": "PCT=-18 STEPS=2 STEP_SECS=30 MODE=market", "steps": 2, "by": "master", "deadline_secs": 1800}, venue
engines = [json.loads(l.split(" ", 3)[3])["names"] for l in starts if l.split()[1] == "engine"]
assert engines == [["WETH/USD (guard)", "ETH/USD (Aave)"], ["ETH/USD"]], engines
ends = sorted(l.split()[1] for l in lines if "/run/end " in l)
assert ends == ["engine", "engine", "hyperliquid", "lighter", "pool-keeper"], ends
PY
for missing in "BY" "DEADLINE"; do
  out=$( (
    die() { echo "die: $*"; exit 1; }
    eval "$(sed -n '/^run_start() {/,/^}/p' scripts/price.sh)"
    if [ "$missing" = BY ]; then run_start r WETH "" -18 2 30 market 30 ""; else run_start r WETH "" -18 2 30 market "" master; fi
  ) 2>&1) && fail "a run without $missing was started"
  echo "$out" | grep -q "^die: $missing=" || fail "a run without $missing was not refused by name: $out"
done
echo "  runs: a run opens on every plane the asset names before it moves, its end reaches every plane, and it states who and a deadline"
echo "price path: ${#files[@]} path files keep their real fall's shape per asset under half each one's spread bound; a joint step moves all venues, then all pools in one bundle, then all feeds; a path's reset walks all its assets back together in that step and order; a resume starts at its step, priced from the path's start; a path's holds end only by the reset; a jump is one step per close; a path continues from an earlier path's hold"
