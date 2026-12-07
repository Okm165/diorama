#!/usr/bin/env bash
# substrate-attest — the read-only "is the research substrate actually
# trustworthy right now?" pass. It asserts the invariants the risk work
# depends on, in the order a failure becomes a wrong financial answer:
#
#   1. both mirrors' follow cursors are within their observation bounds;
#   2. the venue simulator's market plane is fresh;
#   3. the chain-999 pools the scenario table names stay with the venue;
#   4. the CCTP bridge is readable and its parked set is named;
#   5. the host has memory and CPU headroom.
#
# It attests the mirror alone: what a deployment on top of it runs is that
# deployment's to check. It never writes, restarts, deploys, or sends a
# transaction. Exit non-zero when any hard invariant fails; WARNs are printed
# but do not fail the pass.
#
# Usage: scripts/substrate-attest.sh
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib-common.sh"

K="${KUBECTL:-kubectl}"
NS_MAINNET="${NS_MAINNET:-diorama-mainnet}"
NS_VENUE="${NS_VENUE:-diorama-venue}"
NS_CCTP="${NS_CCTP:-diorama-cctp}"
# Conservative decision bounds. Override per deployment only with a recorded
# reason: these are the values the research conclusions rely on.
MAINNET_LAG_BOUND="${MAINNET_LAG_BOUND:-60}"
VENUE_LAG_BOUND="${VENUE_LAG_BOUND:-50}"
PIN_AGE_BOUND="${PIN_AGE_BOUND:-2000}"
VENUE_SOURCE_PIN_AGE_BOUND="${VENUE_SOURCE_PIN_AGE_BOUND:-1000}"

warn=0
warning() { echo "  ! $*"; warn=$((warn + 1)); }

metric() { # metric <namespace> <deployment> <metric-name>
  "$K" -n "$1" exec "deploy/$2" -- curl -sf localhost:8080/metrics 2>/dev/null \
    | awk -v m="$3" '$1 == m { print $2; exit }'
}

status() { # status <namespace> <deployment> <key>
  "$K" -n "$1" exec "deploy/$2" -- curl -sf localhost:8080/status 2>/dev/null \
    | json "d.get(\"$3\")"
}

pods_ready() { # pods_ready <namespace>
  local ns=$1 total ready
  total=$("$K" -n "$ns" get pods --no-headers 2>/dev/null | grep -vc 'Completed')
  ready=$("$K" -n "$ns" get pods --no-headers 2>/dev/null | grep -v 'Completed' \
    | awk '$2 ~ /^[0-9]+\/[0-9]+$/ { split($2, a, "/"); if (a[1] == a[2]) n++ } END { print n + 0 }')
  [ "$total" -gt 0 ] && [ "$ready" -eq "$total" ]
}

echo "== pods =="
for ns in "$NS_MAINNET" "$NS_VENUE" "$NS_CCTP"; do
  if pods_ready "$ns"; then
    ok "$ns: all running pods ready"
  else
    bad "$ns: not all running pods ready"
    "$K" -n "$ns" get pods --no-headers 2>/dev/null | grep -v 'Completed' \
      | awk '$2 ~ /^[0-9]+\/[0-9]+$/ { split($2, a, "/"); if (a[1] != a[2]) print "      " $1 " " $2 " " $3 " restarts=" $4 }'
  fi
done

echo "== halt =="
for pair in "$NS_MAINNET:engine" "$NS_VENUE:engine"; do
  ns=${pair%%:*}; deploy=${pair#*:}
  halted=$(metric "$ns" "$deploy" diorama_halted)
  if [ "${halted:-1}" = "0" ]; then
    ok "$ns/$deploy not halted"
  else
    bad "$ns/$deploy halted=${halted:-unknown} — a halted engine must not be treated as ready"
  fi
done

echo "== follow cursors =="
mainnet_lag=$(metric "$NS_MAINNET" engine diorama_lag_blocks)
mainnet_pin_age=$(metric "$NS_MAINNET" engine diorama_pin_age_blocks)
if [ -n "$mainnet_lag" ] && [ "$mainnet_lag" -le "$MAINNET_LAG_BOUND" ] 2>/dev/null; then
  ok "mainnet lag ${mainnet_lag} blocks (bound ${MAINNET_LAG_BOUND})"
else
  bad "mainnet lag ${mainnet_lag:-unknown} blocks (bound ${MAINNET_LAG_BOUND})"
fi
if [ -n "$mainnet_pin_age" ] && [ "$mainnet_pin_age" -le "$PIN_AGE_BOUND" ] 2>/dev/null; then
  ok "mainnet pin age ${mainnet_pin_age} blocks (bound ${PIN_AGE_BOUND})"
else
  bad "mainnet pin age ${mainnet_pin_age:-unknown} blocks (bound ${PIN_AGE_BOUND}) — a stale base is a new epoch risk"
fi

venue_head=$(metric "$NS_VENUE" engine venue_source_head)
venue_followed=$(metric "$NS_VENUE" engine venue_source_followed)
venue_pin=$(status "$NS_VENUE" engine fork_pin)
if [ -n "$venue_head" ] && [ -n "$venue_followed" ]; then
  venue_lag=$((venue_head - venue_followed))
  if [ "$venue_lag" -le "$VENUE_LAG_BOUND" ]; then
    ok "venue follow ${venue_followed}/${venue_head} (lag ${venue_lag}, bound ${VENUE_LAG_BOUND})"
  else
    bad "venue follow ${venue_followed}/${venue_head} (lag ${venue_lag}, bound ${VENUE_LAG_BOUND}) — venue marks are last-good, not observed"
  fi
else
  bad "venue follow cursor is unreadable (source_head/followed absent)"
fi
if [ -n "$venue_head" ] && [ -n "$venue_pin" ]; then
  venue_source_pin_age=$((venue_head - venue_pin))
  if [ "$venue_source_pin_age" -le "$VENUE_SOURCE_PIN_AGE_BOUND" ]; then
    ok "venue fork pin ${venue_pin} is ${venue_source_pin_age} blocks behind source head (fork-base age; state freshness is the follow lag above)"
  else
    warning "venue fork pin ${venue_pin} is ${venue_source_pin_age} blocks behind source head ${venue_head} — fork-base age; re-pin when the source archive no longer covers the pin (state freshness is the follow lag above)"
  fi
else
  warning "venue fork pin/source head unreadable; fork-base age not measured"
fi

# The at-pin probes are the independent parity check. A zero ok count with
# zero failures is inert, not green: the source pool is latest-only and the
# configured targets may be devnet-owned/fixtures. Probe coverage is the hard
# gate; fork-base age is not a state-freshness proxy.
venue_probe_ok=$(metric "$NS_VENUE" engine venue_probe_ok_total)
venue_probe_failed=$(metric "$NS_VENUE" engine venue_probe_failures_total)
venue_probe_skipped=$(metric "$NS_VENUE" engine venue_probe_skipped_total)
if [ "${venue_probe_ok:-0}" -gt 0 ] && [ "${venue_probe_failed:-0}" -eq 0 ]; then
  ok "venue at-pin probes: ${venue_probe_ok} ok, ${venue_probe_failed} failed, ${venue_probe_skipped:-0} skipped"
else
  bad "venue at-pin probes: ok=${venue_probe_ok:-0} failed=${venue_probe_failed:-0} skipped=${venue_probe_skipped:-0} — the fork base is unverified (latest-only source or devnet-owned targets)"
fi

echo "== venue market plane =="
sim_ready=$("$K" -n "$NS_VENUE" exec deploy/engine -- curl -s -o /dev/null -w '%{http_code}' -m 5 http://hyperliquid:8090/readyz 2>/dev/null | tr -d '\r')
if [ "$sim_ready" = "200" ]; then
  ok "venue-sim /readyz 200 (market plane fresh)"
else
  bad "venue-sim /readyz ${sim_ready:-unreachable}"
fi

# The scenario record (GET /control/scenarios). A held venue price is a
# scenario's, not the market's — and a market-mode hold (`make price …
# MODE=market`, `make basis … MODE=market`) is served WITHOUT `controlOwned`,
# so nothing in the market data says so. This pass names every one in force,
# and every market-mode window of the last day (released ones too): the
# served price history, and any volatility measured from it, carry a
# market-mode move like a real one until it ages out.
scenarios=$("$K" -n "$NS_VENUE" exec deploy/venue-sim -- curl -sf -m 15 localhost:8091/control/scenarios 2>/dev/null </dev/null || true)
if [ -z "$scenarios" ]; then
  warning "venue-sim serves no scenario record (GET /control/scenarios: an image older than market mode); a held venue price is visible only by its controlOwned bit"
else
  while IFS='|' read -r kind line; do
    case "$kind" in
      ok) ok "$line" ;;
      warn) warning "$line" ;;
      info) info "$line" ;;
    esac
  done < <(printf '%s' "$scenarios" | python3 -I -c '
import json, sys, time
d = json.load(sys.stdin)
now = time.time() * 1000
def ago(ms): return "%d s" % ((now - ms) / 1000) if ms else "unknown age"
def utc(ms): return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ms / 1000))
held = d.get("held", [])
for h in held:
    scope = ", perp only (basis: the spot pair, the feeds and the pool stay on their sources)" if h["scope"] == "perp" else ""
    live = " (live oracle %s)" % h["live_oracle"] if h.get("live_oracle") else ""
    if h["posture"] == "market":
        print("warn|venue %s HELD at %s%s by a MARKET-MODE scenario%s, %s, by %s: served WITHOUT controlOwned, so the market data does not mark it - evidence from this window is a scenario, not organic data (make price-reset ends it)"
              % (h["coin"], h["mark"], live, scope, ago(h["since_ms"]), h["reason"] or "an unnamed caller"))
    else:
        print("warn|venue %s HELD at %s%s by an owned scenario%s, %s, by %s: served controlOwned"
              % (h["coin"], h["mark"], live, scope, ago(h["since_ms"]), h["reason"] or "an unnamed caller"))
for coin in d.get("scripted_books", []):
    print("warn|venue %s book scripted by /control/set_book (served controlOwned)" % coin)
for coin in d.get("funding", []):
    print("warn|venue %s funding held by /control/set_funding (served fundingOwned)" % coin)
if d.get("stalled_until_ms"):
    print("warn|venue live plane STALLED until %s (the staleness drill)" % utc(d["stalled_until_ms"]))
if not held and not d.get("scripted_books") and not d.get("funding") and not d.get("stalled_until_ms"):
    print("ok|no venue scenario in force: every venue market is served from the live venue")
# Market-mode windows of the last 24 h, from the journal.
open_at, windows = {}, []
for e in d.get("journal", []):
    coin, act = e["coin"], e["action"]
    if act == "hold" and e.get("posture") == "market":
        open_at.setdefault(coin, e)
    elif act == "hold":
        if coin in open_at: windows.append((open_at.pop(coin), e["at_ms"]))
    elif act == "release" and coin in open_at:
        windows.append((open_at.pop(coin), e["at_ms"]))
    elif act == "reset":
        windows += [(start, e["at_ms"]) for start in open_at.values()]
        open_at = {}
windows += [(start, None) for start in open_at.values()]
for start, end in windows:
    if (end or now) < now - 86400000: continue
    print("info|market-mode scenario on venue %s (%s) %s .. %s, by %s: in the served price history (and any volatility measured from it) like a real move until it ages out"
          % (start["coin"], start.get("scope", "asset"), utc(start["at_ms"]), utc(end) if end else "now", start.get("reason") or "an unnamed caller"))
')
fi

echo "== chain-999 pools =="
# The pools the scenario table names (config/scenario.toml: `pool_999`, its
# asset's token `token_999`, held to the row's first venue market). Chain 1
# names none: its pools are the source's, mirrored at every block.
#
# Chain 999 mirrors no pool: the venue follow reads a watched account's
# balance, nonce and code and the slots its closures declare, never a pool's
# storage. A pool there is the fork pin's state plus the devnet's own swaps,
# so it needs a writer of its own: the venue simulator's arbitrageur, declared
# per pool in config/scenario.toml (`arbitrage = true`) and reported by the
# simulator itself (GET /control/arbitrage - the table the pod mounted, not
# this checkout's). The check is measured here, not taken from that report:
# the pool's slot0 against the venue's price for the pool's reference market,
# within the pool's own fee - an arbitraged pool does not stay outside that
# band. What the report adds is who is responsible:
#   * a kept pool inside its band passes;
#   * a kept pool outside it is read again after two of the arbitrageur's
#     intervals (a pass may be mid-swap), and fails the pass if it is still
#     outside - a declared writer that is not writing;
#   * a pool a scenario holds away from the venue is named with the hold's
#     owner and the seconds left (a warning: deliberate, and expiring);
#   * a pool the table does not keep (`arbitrage = false`), or that the
#     simulator's own table does not name, or a simulator that serves no
#     arbitrageur, is a warning: nothing moves it between scenarios.
pool_rows=$(python3 -I -c '
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    table = tomllib.load(f)
for row in table.get("asset", {}).values():
    if row.get("pool_999"):
        print(row["pool_999"], row["token_999"], (row.get("venue") or "-").split()[0])
' "$(dirname "${BASH_SOURCE[0]}")/../config/scenario.toml" 2>/dev/null)
if [ -z "$pool_rows" ]; then
  info "config/scenario.toml names no chain-999 pool"
else
  v_cast() { "$K" -n "$NS_VENUE" exec deploy/anvil-v -- cast "$@" --rpc-url http://localhost:8545 2>/dev/null </dev/null | tr -d '\r'; }
  arbitrage=$("$K" -n "$NS_VENUE" exec deploy/venue-sim -- curl -sf -m 15 localhost:8091/control/arbitrage 2>/dev/null </dev/null || true)
  arbitrage_row() { # arbitrage_row <pool> -> "<asset> <market> <arbitrage> <state> <interval_ms>", or nothing
    printf '%s' "$arbitrage" | python3 -I -c '
import json, sys
try:
    doc = json.load(sys.stdin)
except Exception:
    raise SystemExit
for row in doc.get("pools", []):
    if row["pool"].lower() == sys.argv[1].lower():
        print(row["asset"], row["reference_market"], str(row["arbitrage"]).lower(), row["state"], doc["interval_ms"])
' "$1" 2>/dev/null
  }
  arbitrage_field() { # arbitrage_field <pool> <python expression over `row`> -> its value, or nothing
    printf '%s' "$arbitrage" | python3 -I -c '
import json, sys
try:
    doc = json.load(sys.stdin)
except Exception:
    raise SystemExit
for row in doc.get("pools", []):
    if row["pool"].lower() == sys.argv[1].lower():
        value = eval(sys.argv[2])
        if value is not None:
            print(value)
' "$1" "$2" 2>/dev/null
  }
  venue_price() { # venue_price <market> -> the oracle price of a perp, the mid of a spot pair
    case "$1" in
      @*|*/*)
        "$K" -n "$NS_VENUE" exec deploy/engine -- curl -s -m 5 -H 'content-type: application/json' \
          -d '{"type":"allMids"}' http://hyperliquid:8090/info 2>/dev/null </dev/null | json "d.get('$1')" ;;
      *)
        "$K" -n "$NS_VENUE" exec deploy/engine -- curl -s -m 5 -H 'content-type: application/json' \
          -d '{"type":"metaAndAssetCtxs"}' http://hyperliquid:8090/info 2>/dev/null </dev/null \
          | json "next((ctx['oraclePx'] for market, ctx in zip(d[0]['universe'], d[1]) if market['name'] == '$1'), None)" ;;
    esac
  }
  # pool_verdict <pool> <asset token> <market> <fee> -> "<in|out> <price> <gap %> <band %> <venue price>"
  pool_verdict() {
    local pool=$1 base=$2 market=$3 fee=$4 sqrt token0 token1 dec0 dec1 venue
    sqrt=$(v_cast call "$pool" 'slot0()(uint160,int24,uint16,uint16,uint16,uint8,bool)' | head -1 | awk '{print $1}')
    token0=$(v_cast call "$pool" 'token0()(address)'); token1=$(v_cast call "$pool" 'token1()(address)')
    dec0=$(v_cast call "$token0" 'decimals()(uint8)'); dec1=$(v_cast call "$token1" 'decimals()(uint8)')
    venue=$(venue_price "$market")
    python3 -I -c '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 60
sqrt, dec0, dec1, base_is_0, venue, fee = sys.argv[1:7]
one_per_zero = (Decimal(sqrt) / Decimal(2) ** 96) ** 2 * Decimal(10) ** (int(dec0) - int(dec1))
price = one_per_zero if base_is_0 == "1" else 1 / one_per_zero
gap = price / Decimal(venue) - 1
band = Decimal(fee) / Decimal(1_000_000)
print("out" if abs(gap) > band else "in", round(price, 6), round(gap * 100, 3), round(band * 100, 2), venue)
' "$sqrt" "$dec0" "$dec1" "$([ "${token0,,}" = "${base,,}" ] && echo 1 || echo 0)" "$venue" "$fee" 2>/dev/null
  }
  while read -r pool token_in table_market; do
    fee=$(v_cast call "$pool" 'fee()(uint24)' | awk '{print $1}')
    label="chain 999 ($table_market)"
    if [ -z "$fee" ]; then
      bad "$label: the pool answers no fee() - no pool at that address on V"
      continue
    fi
    set -- $(arbitrage_row "$pool")
    asset=${1:-}; market=${2:-$table_market}; kept=${3:-}; state=${4:-}; interval_ms=${5:-}
    if [ -z "$arbitrage" ]; then
      # No report to name the pool's market: this checkout's table does, so
      # the distance is still measured.
      set -- $(pool_verdict "$pool" "$token_in" "$market" "$fee")
      at=""; [ -z "${2:-}" ] || at=" at $2, ${3} % from the venue's $market price $5,"
      warning "$label: pool $pool$at has no standing writer — the venue simulator serves no arbitrageur (GET /control/arbitrage: an image older than it, or config/scenario.toml not mounted), so it is the fork pin's state plus the devnet's own swaps"
      continue
    fi
    if [ -z "$asset" ]; then
      warning "$label: pool $pool has no writer — the simulator's mounted config/scenario.toml does not name it, so it is the fork pin's state plus the devnet's own swaps"
      continue
    fi
    set -- $(pool_verdict "$pool" "$token_in" "$market" "$fee")
    if [ "${1:-}" != in ] && [ "${1:-}" != out ]; then
      bad "$label: pool $pool could not be priced against the venue's $market price (slot0 or the venue's price unread)"
      continue
    fi
    at="pool $pool at $2, ${3} % from the venue's $market price $5"
    if [ "$state" = held ]; then
      warning "$label: $at — HELD away from the venue by a scenario ($(arbitrage_field "$pool" 'row["hold"]["reason"]'), $(arbitrage_field "$pool" 'row["hold"]["seconds_left"]') s left): the arbitrageur leaves it alone until the hold ends (make price-reset ASSET=$asset ends it now)"
      continue
    fi
    if [ "$kept" != true ]; then
      if [ "$1" = in ]; then
        ok "$label: $at (inside its ${4} % fee); not kept: arbitrage = false in config/scenario.toml"
      else
        warning "$label: $at, outside its own ${4} % fee — nothing moves it between scenarios (arbitrage = false in config/scenario.toml): make price-reset ASSET=$asset swaps it to the venue's price"
      fi
      continue
    fi
    if [ "$1" = out ]; then
      # A pass may be mid-swap: a kept pool is outside its band for at most a
      # pass that had already started plus the one that trades it.
      sleep $(( (interval_ms * 2 + 999) / 1000 ))
      set -- $(pool_verdict "$pool" "$token_in" "$market" "$fee")
      at="pool $pool at ${2:-unread}, ${3:-?} % from the venue's $market price ${5:-unread}"
    fi
    said=$(arbitrage_field "$pool" 'row.get("said")')
    if [ "${1:-}" = in ] && [ -z "$said" ]; then
      ok "$label: $at (inside its ${4} % fee); kept there by the arbitrageur"
    elif [ "${1:-}" = in ]; then
      bad "$label: $at (inside its ${4} % fee), but the arbitrageur that keeps it reports: $said"
    else
      bad "$label: $at, outside its own ${4:-?} % fee for longer than two of the arbitrageur's ${interval_ms} ms passes — its declared writer is not trading it back${said:+: $said}"
    fi
  done <<EOF_ROWS
$pool_rows
EOF_ROWS
fi

echo "== CCTP bridge =="
bridge=$("$K" -n "$NS_VENUE" exec deploy/engine -- curl -sf -m 10 http://cctp-bridge.diorama-cctp.svc.cluster.local:8096/health 2>/dev/null || true)
if [ -z "$bridge" ]; then
  bad "CCTP bridge health unreadable"
else
  bridge_status=$(printf '%s' "$bridge" | json 'd.get("status")')
  parked=$(printf '%s' "$bridge" | json 'd.get("parked")')
  if [ "$bridge_status" = "ok" ] && [ "$parked" = "0" ]; then
    ok "CCTP bridge ok, no parked burns"
  else
    bad "CCTP bridge status=${bridge_status:-unknown} parked=${parked:-unknown} — parked burns are prior-epoch/rewound and need an explicit re-run or archive"
  fi
fi

echo "== storage =="
for ns in "$NS_MAINNET" "$NS_VENUE" "$NS_CCTP"; do
  notbound=$("$K" -n "$ns" get pvc --no-headers 2>/dev/null | awk '$2 != "Bound" {print $1}' | wc -l)
  if [ "$notbound" -eq 0 ]; then
    ok "$ns: all PVCs Bound"
  else
    bad "$ns: ${notbound} PVC(s) not Bound"
  fi
  classes=$("$K" -n "$ns" get pvc -o jsonpath='{range .items[*]}{.spec.storageClassName}{"\n"}{end}' 2>/dev/null | sort -u)
  for class in $classes; do
    [ -z "$class" ] && continue
    if "$K" get sc "$class" >/dev/null 2>&1; then
      ok "$ns: StorageClass $class exists"
    else
      bad "$ns: StorageClass $class is missing (a fresh cluster would leave the PVC Pending)"
    fi
  done
done

echo "== journals =="
mainnet_journal=$("$K" -n "$NS_MAINNET" exec deploy/engine -- sh -c 'ls /state/journal 2>/dev/null | wc -l' 2>/dev/null | tr -d '[:space:]')
if [ "${mainnet_journal:-0}" -gt 0 ]; then
  ok "mainnet journal has ${mainnet_journal} files"
else
  bad "mainnet journal is empty (rewind/recovery disabled)"
fi
venue_journal=$("$K" -n "$NS_VENUE" exec deploy/engine -- sh -c 'ls /state/journal 2>/dev/null | wc -l' 2>/dev/null | tr -d '[:space:]')
if [ "${venue_journal:-0}" -gt 0 ]; then
  ok "venue journal has ${venue_journal} files"
else
  warning "venue journal is empty; recovery relies on shadow.json + sim.json"
fi
venue_sim_state=$("$K" -n "$NS_VENUE" exec deploy/venue-sim -- sh -c 'test -s /state/sim.json && echo yes' 2>/dev/null | tr -d '[:space:]')
if [ "$venue_sim_state" = "yes" ]; then
  ok "venue-sim state file present"
else
  bad "venue-sim state file missing/empty"
fi

echo "== cctp store =="
store=$("$K" -n "$NS_CCTP" exec deploy/cctp-bridge -- sh -c 'cat /state/cctp.json 2>/dev/null' 2>/dev/null)
if [ -z "$store" ]; then
  bad "cctp store missing"
else
  store_count=$(printf '%s' "$store" | json 'len(d.get("messages", []))' 2>/dev/null || echo "")
  if [ -n "$store_count" ] && [ "$store_count" -gt 0 ]; then
    ok "cctp store has ${store_count} records"
  else
    warning "cctp store has 0 records; a fresh epoch or a lost store — check the archive before trusting cross-chain"
  fi
fi

echo "== pod restarts =="
for ns in "$NS_MAINNET" "$NS_VENUE" "$NS_CCTP"; do
  restarted=$("$K" -n "$ns" get pods --no-headers 2>/dev/null | awk '$4+0 > 0 {print $1"="$4}' | paste -sd, -)
  if [ -z "$restarted" ]; then
    ok "$ns: no current pod restarts"
  else
    warning "$ns: current pod restarts: $restarted"
  fi
done

echo "== host =="
avail_mb=$(awk '/MemAvailable:/ {print int($2/1024)}' /proc/meminfo)
load=$(awk '{print int($1)}' /proc/loadavg)
cpus=$(nproc)
if [ "$avail_mb" -ge 8192 ]; then
  ok "host memory available ${avail_mb} MiB"
else
  warning "host memory available ${avail_mb} MiB (< 8192)"
fi
if [ "$load" -le $((cpus * 2)) ]; then
  ok "host load ${load} on ${cpus} CPUs"
else
  warning "host load ${load} on ${cpus} CPUs (> 2x)"
fi

echo "== summary =="
echo "substrate-attest: $pass ok, $fail bad, $warn warning(s)"
[ "$fail" = "0" ]
