#!/usr/bin/env bash
# price.sh — the scenario verb: one asset's price, moved on every plane of the
# harness together, and released together.
#
#   make run-start RUN=<id> ASSET=WETH PCT=-18 STEPS=2 STEP_SECS=30 DEADLINE=30 BY=<who>
#                                           a recorded test run: the only door to
#                                           every move below (see "recorded test
#                                           runs"); the others take RUN=<id> of an
#                                           open run
#   make run-end RUN=<id>                   end it now: every plane hands back
#   make runs                               every plane's runs and audit log
#   make price ASSET=WHYPE PCT=-10          a signed percentage of where it is now
#   make price ASSET=WHYPE PRICE=52         an absolute price (USD)
#   make price ASSET=WHYPE PCT=-30 STEPS=3  the same move in equal steps, STEP_SECS apart
#   make price ASSET=WHYPE PCT=-12 MODE=market
#                                           the same move, the venue served as a market
#   make basis ASSET=WHYPE BP=+80 [MODE=market]
#                                           the venue's perp alone, BP basis points
#   make price-reset [ASSET=WHYPE]          back to the sources (every asset without ASSET)
#   make feed-outage ASSET=WHYPE            stop writing the asset's feeds: they age
#   make pool-hold ASSET=WHYPE SECS=600 [PCT=-5 | PRICE=58]
#                                           keep the pool away from the venue's price
#   make price-status [ASSET=WHYPE]         every plane's price, read-only
#   make price-path FILE=config/paths/<f>.toml [DRY=1] [MODE=owned|market]
#                                           a real fall's shape, step by step (below)
#
# The real market keeps a venue, its feeds and its pools together by
# arbitrage, so one invocation moves all of them to one number, seconds
# apart, in this order:
#   1. the venues' markets for the asset   (each venue POST /control/price)
#   2. its feed on every chain that has one (the engines' POST /admin/feed/override)
#   3. the pool the asset is sold into      (pool-keeper POST /control/arbitrage/step)
# `config/scenario.toml` names them per asset.
#
# A scenario is state the components hold: the simulator owns the market at
# the price, each engine holds the feed at the scripted answer and restates it
# at the scripted heartbeat. The pool has one sender, the simulator's
# arbitrageur: this script asks it for the pool step, at once, and between
# scenarios it keeps the pool inside its own fee band around the venue's price
# (a pool row with `arbitrage = false` is only ever moved by the step, and
# drifts in between). `price-reset` hands the markets back, resumes the feeds
# (each returns to its source's value), ends a hold and steps the pool to the
# venue's live price.
#
# The pool follows the VENUE. A scenario that moves the venue is followed by
# the pool; one that moves only a feed (the outage, a feed-only asset) leaves
# the pool with the venue; a swap that pushes the pool away from the venue is
# traded back. To keep the pool away from the venue on purpose, hold it:
# `pool-hold` stops the arbitrageur on that pool for SECS (and, with PCT or
# PRICE, swaps the pool to the dislocated price first). The hold ends at its
# expiry or at `price-reset`.
#
# MODE says how the venue's held markets are SERVED, nothing else:
#   owned   (the default) the served context carries `controlOwned`, a field
#           the real venue does not serve, marking the mark as a scenario's;
#   market  the controlled-test posture: the same mark, oracle and book with
#           no ownership bit, an ordinary market as the real venue serves a
#           move. It is a scenario all the same: the simulator keeps the hold,
#           its reason and its journal (GET /control/scenarios), `price-status`
#           and `substrate-attest` name it, and `price-reset` releases it. A
#           market-mode move enters the served price history like a real one:
#           it moves measured volatility until it ages out of the window.
# Funding is never held by a price move in either mode: the served rate is the
# live venue's, and `fundingOwned` stays unset (a funding scenario is
# `/control/set_funding`, which marks it).
#
# The basis verb moves the venue's perp market(s) for the asset alone — mark,
# oracle and the perp's book, by BP basis points of where the perp is — and
# leaves the venue's spot pair, the chain feeds and the pool on their sources:
# the pool keeper keeps the pool on the live market underneath a
# perp-only hold, so the move opens a basis instead of being arbitraged away.
#
# An asset is named by its row in config/scenario.toml or by its reference
# venue market (`HYPE` is the WHYPE row, `ETH` the WETH row).
#
# The outage is the feed-only verb: `/admin/feed/pause` stops the feed's
# writer and nothing restates the round, so it ages past its heartbeat.
# `price-reset` resumes it.
#
# The path verb walks one asset along a file's steps (scripts/price_path.py:
# a real fall's minute closes, cut into small steps) and moves only the planes
# the file names: the asset's venue markets (every venue that lists them), the
# feeds and the pools it steps; the pools it holds stay still. Each step moves
# them in the order a real market does: the venues first (price discovery
# leads there), then every stepped pool in ONE transaction (one block of
# chain 1 shows them all), then the feeds (the oracles follow), so a reader of
# any two never sees them further apart than one step. DRY=1 prints the steps and
# the checks and moves nothing; an interrupt stops at the last step, every
# plane held there, and FROM=<step> ORIGIN="<price per asset>" resumes it at
# that step (the step moves every plane to it, aligning any a cut left a step
# behind); `price-reset` walks back over the same planes (the file is
# read back from the hold's reason) and releases the pools it held.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

KUBECTL="${KUBECTL:-kubectl}"
CONF=config/scenario.toml
T_NS=diorama-mainnet
V_NS=diorama-venue
die() { echo "price: $*" >&2; exit 1; }
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }

for tool in "$KUBECTL" jq python3 awk; do
  command -v "$tool" >/dev/null || die "$tool is not on PATH"
done
[ -f "$CONF" ] || die "$CONF is missing"

# ---- the table ---------------------------------------------------------------

conf_in() { # conf_in <file> <section> <key> -> the quoted value, or nothing
  awk -v sec="[$2]" -v key="$3" '
    $0 == sec { f = 1; next }
    /^\[/ { f = 0 }
    f && $0 ~ "^" key "[[:space:]]*=" { if (match($0, /"[^"]*"/)) { print substr($0, RSTART + 1, RLENGTH - 2); exit } }
  ' "$1"
}
conf() { conf_in "$CONF" "$@"; }
conf_num() { # conf_num <section> <key> -> the unquoted number, or nothing
  awk -v sec="[$1]" -v key="$2" '
    $0 == sec { f = 1; next }
    /^\[/ { f = 0 }
    f && $0 ~ "^" key "[[:space:]]*=" { if (match($0, /[0-9]+/)) { print substr($0, RSTART, RLENGTH); exit } }
  ' "$CONF"
}
assets() { sed -n 's/^\[asset\.\(.*\)\]$/\1/p' "$CONF"; }

# ---- the components' own doors -------------------------------------------------

# http <namespace> <deployment> <curl args...>: the body, or death on a
# refusal with the component's own words.
http() {
  local ns="$1" deploy="$2" out code; shift 2
  out=$($KUBECTL -n "$ns" exec "deploy/$deploy" -- curl -sS -m "${HTTP_TIMEOUT:-60}" -H 'content-type: application/json' -w '\n%{http_code}' "$@") \
    || die "$deploy in $ns did not answer"
  code=${out##*$'\n'}
  [ "${code:0:1}" = 2 ] || die "$deploy refused (HTTP $code): ${out%$'\n'*}"
  printf '%s\n' "${out%$'\n'*}"
}
# The venue pods (the `venue` kind, each beside the chain its cash crosses:
# `<namespace>/<name>` across both mirrors): each serves its own control API,
# and a move across venues is this script's - one request to each.
venues() {
  $KUBECTL get deploy -A -l app.kubernetes.io/component=venue \
    -o jsonpath='{range .items[*]}{.metadata.namespace}/{.metadata.name}{" "}{end}'
}
# The namespace/name of a venue by its unit's name.
venue_ref() { venues | tr ' ' '\n' | grep -m1 "/$1\$" || die "no venue pod named $1"; }
# The row's venue's info API (its prices as the venue serves them).
sim_info() {
  [ -n "$HOME_VENUE" ] || die "the asset names no venue (its row's \`venue\`)"
  local ref; ref=$(venue_ref "$HOME_VENUE")
  http "${ref%/*}" "${ref#*/}" -d "$1" localhost:8090/info
}
# venue_control <namespace/venue> <route> <body>: the venue's answer; a venue
# that does not list the asset answers 404 and is skipped (nothing printed).
venue_control() {
  local ns="${1%/*}" venue="${1#*/}" out code
  out=$($KUBECTL -n "$ns" exec "deploy/$venue" -- curl -sS -m 60 -H 'content-type: application/json' \
    -w '\n%{http_code}' -d "$3" "localhost:8091/control/$2") || die "$venue in $ns did not answer"
  code=${out##*$'\n'}
  case "$code" in
    2*) printf '%s\n' "${out%$'\n'*}" ;;
    404) ;;
    *) die "$venue refused (HTTP $code): ${out%$'\n'*}" ;;
  esac
}
# The price route on every venue that lists the asset (an asset-wide move) or
# on the row's venue alone (a perp-only one): "<venue> <answer>" per venue
# that took it.
venues_price() { # venues_price <scope> <body>
  local venue answer list
  if [ "$1" = perp ]; then
    [ -n "$HOME_VENUE" ] || die "a perp-only move needs the asset's row to name its venue"
    list=$(venue_ref "$HOME_VENUE")
  else
    list=$(venues)
  fi
  for venue in $list; do
    answer=$(venue_control "$venue" price "$2")
    [ -z "$answer" ] || printf '%s %s\n' "${venue#*/}" "$answer"
  done
}
# Hand a market back to the live source on every venue that holds it.
hand_back() { # hand_back <coin>
  venues_price asset "$(jq -cn --arg c "$1" '{coin: $c}')" >/dev/null
  # The scenario read is stale now: the next status reads the venues again
  # (2026-12-11 02:51Z: a reset's closing status still showed "SCENARIO held"
  # a minute after both venues had released).
  SCENARIOS=""
}
# The pool keeper's control API: the one sender of a pool move.
# Its deadline is a pass's: at most `max_swaps_per_pass` swaps a pool, and on
# chain 1 each swap is a block of about 12 s (a 60 s call ran out half-applied
# on a -40 % gap, s11 2026-12-08).
keeper_control() { HTTP_TIMEOUT=600 http "$V_NS" pool-keeper -d "$2" "localhost:8097/control/$1"; }
engine_ns() { [ "$1" = 1 ] && echo "$T_NS" || echo "$V_NS"; }
feed_list() { http "$(engine_ns "$1")" engine localhost:8080/admin/feed; }
feed_post() { http "$(engine_ns "$1")" engine -d "$3" "localhost:8080/admin/feed/$2" >/dev/null; }
feed_row() { feed_list "$1" | jq -c --arg n "$2" '.[] | select(.name == $n)'; }

py() { python3 -I -c "$@"; }

# ---- an asset's planes --------------------------------------------------------

MARKETS=""; HOME_VENUE=""; FEED_1=""; FEED_999=""; POOL_999=""
row_of_market() { # row_of_market <venue market> -> the row naming that market
  local row
  for row in $(assets); do
    case " $(conf "asset.$row" markets) " in *" $1 "*) echo "$row"; return 0 ;; esac
  done
  return 0
}
resolve() { # resolve <asset>: fills the plane variables
  local asset="$1" row
  [ -n "$asset" ] || die "ASSET is required (config/scenario.toml lists them: $(assets | tr '\n' ' '))"
  row=$(row_of_market "$asset")
  if ! assets | grep -qxF "$asset" && [ -n "$row" ]; then asset="$row"; fi
  if assets | grep -qxF "$asset"; then
    MARKETS=$(conf "asset.$asset" markets); HOME_VENUE=$(conf "asset.$asset" venue)
    FEED_1=$(conf "asset.$asset" feed_1)
    FEED_999=$(conf "asset.$asset" feed_999); POOL_999=$(conf "asset.$asset" pool_999)
    ROW=$asset
  else
    die "unknown asset '$asset': not in $CONF"
  fi
  # A path's scenario moves only the feeds its file lists for the asset.
  if [ -n "${PATH_FILE:-}" ] && path_assets | grep -qxF "$asset"; then
    FEED_1=$(path_asset "$asset" | jq -r '[.feeds[] | select(startswith("1 ")) | .[2:]] | join(", ")')
    FEED_999=$(path_asset "$asset" | jq -r '[.feeds[] | select(startswith("999 ")) | .[4:]] | join(", ")')
  fi
}

# An asset's feeds, one "<chain> <name>" a line, chain 999 first. A row names
# several on one chain separated by commas: one asset may be priced by
# different aggregators (ETH's `(guard)` feed and the one Aave reads).
feeds() {
  local chain name list
  for chain in 999 1; do
    [ "$chain" = 1 ] && list="$FEED_1" || list="$FEED_999"
    while IFS= read -r name; do
      name="${name#"${name%%[! ]*}"}"
      [ -z "$name" ] || printf '%s %s\n' "$chain" "$name"
    done <<< "${list//,/$'\n'}"
  done
}
first_feed() { feeds | awk -v c="$1" '$1 == c { sub(/^[0-9]+ /, ""); print; exit }'; }

# A feed nobody has seeded yet (decimals 0, no round) states no
# price, so it cannot disagree with one, and the engine refuses to script it.
# It leaves the move before anything is moved: refused halfway, the venue was
# already at the new price and the verb died. A feed that merely serves no round
# for a moment (after a reset) keeps its decimals, and stays in the move.
drop_unseeded() {
  local chain name kept_1="" kept_999=""
  while read -r chain name; do
    if [ "$(feed_row "$chain" "$name" | jq -r '.decimals')" = 0 ]; then
      echo "  feed   $chain $name  was never seeded (no decimals, no round): it states no price and is not moved"
    elif [ "$chain" = 1 ]; then kept_1="${kept_1:+$kept_1, }$name"
    else kept_999="${kept_999:+$kept_999, }$name"; fi
  done < <(feeds)
  FEED_1="$kept_1"; FEED_999="$kept_999"
}

# The venue's price for one market: a spot pair's mid, a perp's oracle.
venue_price() { # venue_price <coin> -> "<oracle-or-mid> <mark-or-mid> <owned>"
  local coin="$1" dex=""
  case "$coin" in
    @*|*/*)
      sim_info '{"type":"allMids"}' | jq -r --arg c "$coin" '"\(.[$c] // "?") \(.[$c] // "?") ?"' ;;
    *)
      case "$coin" in *:*) dex=${coin%%:*} ;; esac
      sim_info "$(jq -cn --arg d "$dex" '{type: "metaAndAssetCtxs"} + (if $d == "" then {} else {dex: $d} end)')" \
        | jq -r --arg c "$coin" '[.[0].universe, .[1]] | transpose | map(select(.[0].name == $c)) | .[0][1]
            | if . == null then "? ? ?" else "\(.oraclePx) \(.markPx) \(.controlOwned // false)" end' ;;
  esac
}

is_spot() { case "$1" in @*|*/*) return 0 ;; *) return 1 ;; esac; }
perps() { local coin; for coin in $MARKETS; do is_spot "$coin" || echo "$coin"; done; }

# The venues' scenario records (each venue's GET /control/scenarios), merged:
# every held price with its venue, posture and scope, and the journals. An
# image older than market mode does not serve it: the default move still works
# there, market mode and the basis verb refuse.
SCENARIOS=""
scenarios() {
  local venue out code records=""
  for venue in $(venues); do
    out=$($KUBECTL -n "${venue%/*}" exec "deploy/${venue#*/}" -- curl -sS -m 30 -w '\n%{http_code}' localhost:8091/control/scenarios) \
      || die "${venue#*/} in ${venue%/*} did not answer"
    code=${out##*$'\n'}
    [ "$code" = 200 ] || { SCENARIOS=""; return 0; }
    records="$records$(echo "${out%$'\n'*}" | jq -c --arg v "${venue#*/}" '.held |= map(. + {venue: $v}) | .journal |= map(. + {venue: $v})')"$'\n'
  done
  SCENARIOS=$(printf '%s' "$records" | jq -cs '{held: map(.held[]), journal: map(.journal[]), scripted_books: map(.scripted_books[]), funding: map(.funding[]), stalled_until_ms: (map(.stalled_until_ms) | max // 0), quiet: map(.quiet // [] | .[])}')
}
held_row() { # held_row <coin> -> the scenario record's held entry for it (the row's venue's)
  [ -n "$SCENARIOS" ] || return 0
  echo "$SCENARIOS" | jq -c --arg c "$1" --arg v "$HOME_VENUE" '[.held[] | select(.coin == $c)] | (map(select(.venue == $v)) + .)[0] // empty'
}
need_scenarios() { # need_scenarios <what>
  scenarios
  [ -n "$SCENARIOS" ] || die "$1 needs venues that serve GET /control/scenarios (an image predates it: roll the venue images first)"
}
check_mode() {
  case "$1" in owned|market) ;; *) die "MODE is owned (the default) or market, not '$1'" ;; esac
}

# The reference a move starts from: the first venue market's price, or (an
# asset with no market) its first feed's answer.
reference() {
  local first chain row
  if [ -n "$MARKETS" ]; then
    first=${MARKETS%% *}
    set -- $(venue_price "$first")
    [ "$1" != "?" ] || die "the venue serves no price for $first"
    echo "$1"
  else
    read -r chain first < <(feeds); row=$(feed_row "$chain" "$first")
    echo "$row" | jq -r 'if .confirmed_answer == null then error("the feed serves no round") else . end
      | (.confirmed_answer | tostring) + " " + (.decimals | tostring)' \
      | { read -r answer decimals; py 'import sys; from decimal import Decimal; print(Decimal(sys.argv[1]).scaleb(-int(sys.argv[2])))' "$answer" "$decimals"; }
  fi
}

# ---- the pool -------------------------------------------------------------------
#
# The pool keeper is the one sender of a pool move (its account,
# its declared stock, the pool's own quoter and router). A pool is named to it
# by address, so this checkout's table and the pod's mounted one cannot
# disagree about which pool a name means.

pool_row() { # pool_row <pool> -> the arbitrageur's status row for it
  http "$V_NS" pool-keeper localhost:8097/control/arbitrage \
    | jq -c --arg p "$1" '.pools[] | select((.pool | ascii_downcase) == ($p | ascii_downcase))'
}

# One line: where the pool is against the venue, and who keeps it.
pool_line() { # pool_line <pool>
  local row
  row=$(pool_row "$1"); [ -n "$row" ] || die "the pool keeper does not list pool $1 (its mounted config/scenario.toml differs from this checkout's: make apply INSTANCE=diorama-venue)"
  echo "$row" | jq -r '
    "price \(.price // "unread")"
    + (if .gap == null then "" else "  \((.gap | tonumber) * 100 | . * 1000 | round / 1000) % from the venue (\(.reference_market) \(.reference))" end)
    + "  " + (if .state == "held" then "HELD by \(.hold.reason), \(.hold.seconds_left) s left"
        elif .state == "off" then "not kept (arbitrage = false)"
        elif .state == "silent" then "the venue serves no live \(.reference_market) price: not kept until it does"
        elif .state == "outside" then "outside its own \(.fee_pips / 10000) % fee band"
        elif .state == "inside" then "inside its own \(.fee_pips / 10000) % fee band"
        else .state end)
    + (if .said == null then "" else "  FAULT \(.said)" end)'
}

# The pool step: swap the pool to `price`, or (no price) to the venue's price
# now. The simulator sizes the swap, funds it from the declared stock, sends
# it with the target as the price limit and reads the pool back.
pool_step() { # pool_step <pool> [price] -> what the step did, one line
  local pool="$1" price="${2:-}"
  keeper_control arbitrage/step "$(jq -cn --arg p "$pool" --arg price "$price" '{pool: $p} + (if $price == "" then {} else {price: $price} end)')" \
    | jq -r 'if .swapped then "swapped \(.price_before) -> \(.price_after) (\(.amount_in) of \(.token_in) in)" else "already at \(.price_after)" end'
}

# One pass of the arbitrageur on every chain, now: every pool outside its fee
# band of its venue's reference (this asset's on both forks, and every pool
# quoted in it, WBTC/WETH after an ETH move) is traded back, one line a swap.
pool_pass() {
  keeper_control arbitrage/pass '{}' \
    | jq -r --arg t "$(now)" '.[] | "  \($t)  pool   \(.pool) \(.asset)  swapped \(.price_before) -> \(.price_after) (\(.amount_in) of \(.token_in) in)"'
}
# pools_settled <row...>: every kept pool of the moved rows inside its band
# after the move (the keeper's status names each pool by its row, `.asset`): a
# few more passes when one is still outside (a pass sends a bounded number of
# swaps), then a refusal naming the pools, never a silent half-move. Only the
# moved rows' pools are the move's to settle. A pool of another row outside its
# band is its own market moving under the arbitrageur, which trades it back on
# its own passes; it neither fails nor delays this move. Rejected: every kept
# pool, which lets one row's lag behind its own market fail another row's move.
# Wrong if a move's own price reaches a pool of another row that the move must
# leave settled; then that row is named here with the moved one.
pools_settled() {
  local i outside="" rows
  [ "$#" -gt 0 ] || die "pools_settled: no row named"
  rows=$(printf '%s\n' "$@" | jq -Rsc 'split("\n") | map(select(. != ""))')
  for i in 1 2 3; do
    outside=$(HTTP_TIMEOUT=600 http "$V_NS" pool-keeper localhost:8097/control/arbitrage \
      | jq -r --argjson rows "$rows" '[.pools[] | select(.state == "outside" and (.asset as $a | $rows | any(.[]; . == $a)))
          | "\(.asset) on chain \(.chain)"] | join(", ")')
    [ -n "$outside" ] || return 0
    pool_pass
  done
  die "pools still outside their bands after the move: $outside"
}
# The move checked before any plane moves: every kept pool can follow the
# asset's reference market to <price> whole (quoted in one piece, within what
# funds it), or the move is refused and nothing is moved.
check_move() { # check_move <price>
  [ -n "$MARKETS" ] && [ -n "$HOME_VENUE" ] || return 0
  local out
  out=$(keeper_control arbitrage/check "$(jq -cn --arg v "$HOME_VENUE" --arg m "${MARKETS%% *}" --arg p "$1" \
    '{prices: [{venue: $v, market: $m, price: $p}]}')")
  if [ "$(echo "$out" | jq -r .ok)" != true ]; then
    echo "$out" | jq -r '.pools[] | select(.state == "refused") | "  refused  chain \(.chain) \(.asset) \(.pool): \(.reason)"' >&2
    die "the pools cannot follow ${MARKETS%% *} to $1 whole: the move is refused, nothing was moved"
  fi
  echo "$out" | jq -r '.pools[] | select(.state == "moves") | "  check  chain \(.chain) \(.asset): follows to \(.target) (needs \(.needed), has \(.stock))"'
}

# ---- the verbs ------------------------------------------------------------------

# How a venue market is held, in words: nothing (its source), an owned
# scenario, or a market-mode one (served without controlOwned).
held_line() { # held_line <coin> <served controlOwned>
  local row
  row=$(held_row "$1")
  if [ -z "$row" ]; then
    [ "$2" = true ] && echo 'scenario-owned' || echo ''
    return 0
  fi
  echo "$row" | jq -r --argjson now "$(date -u +%s)" '
    (if .posture == "market" then "SCENARIO, market mode (served WITHOUT controlOwned)" else "scenario-owned" end)
    + (if .scope == "perp" then ", perp only (basis)" else "" end)
    + (if .since_ms > 0 then ", held \($now - (.since_ms / 1000 | floor)) s" else "" end)
    + (if (.reason // "") != "" then " by \(.reason)" else "" end)
    + (if .live_oracle != null then "; live oracle \(.live_oracle)" else "" end)'
}

# The perp's basis against the asset's other planes, in basis points: its
# spot pair's mid and its chain feeds (the planes a basis move leaves).
feed_px() { # feed_px <chain> <name> -> "<answer> <decimals>", or nothing
  [ -n "$2" ] || return 0
  feed_row "$1" "$2" | jq -r 'if .confirmed_answer == null then "" else "\(.confirmed_answer) \(.decimals)" end'
}
basis_line() {
  local perp spot="" coin
  perp=$(perps | head -1); [ -n "$perp" ] || return 0
  for coin in $MARKETS; do if is_spot "$coin"; then spot="$coin"; break; fi; done
  [ -n "$spot$FEED_1$FEED_999" ] || return 0
  set -- $(venue_price "$perp")
  py '
import sys
from decimal import Decimal
perp, spot_name, spot_px, feed_1, feed_999 = sys.argv[1:6]
if perp == "?": sys.exit(0)
p = Decimal(perp); parts = []
if spot_name and spot_px not in ("", "?"):
    parts.append("vs %s %+.1f bp" % (spot_name, (p / Decimal(spot_px) - 1) * 10000))
for chain, feed in (("1", feed_1.split()), ("999", feed_999.split())):
    if len(feed) == 2:
        parts.append("vs feed %s %+.1f bp" % (chain, (p / Decimal(feed[0]).scaleb(-int(feed[1])) - 1) * 10000))
if parts: print("  basis  perp %s oracle " % sys.argv[6] + ", ".join(parts))
' "$1" "$spot" "$( [ -n "$spot" ] && venue_price "$spot" | awk '{print $1}')" "$(feed_px 1 "$(first_feed 1)")" "$(feed_px 999 "$(first_feed 999)")" "$perp"
}

status_asset() { # one line per plane
  local asset="$1" coin row
  resolve "$asset"
  [ -n "$SCENARIOS" ] || scenarios
  for coin in $MARKETS; do
    set -- $(venue_price "$coin")
    printf '  venue  %-22s oracle %-14s mark %-14s %s\n' "$coin" "$1" "$2" "$(held_line "$coin" "$3")"
  done
  basis_line
  while read -r chain name; do
    row=$(feed_row "$chain" "$name"); [ -n "$row" ] || die "chain $chain lists no feed '$name'"
    echo "$row" | jq -r --arg chain "$chain" --argjson now "$(date -u +%s)" '
      "  feed   \($chain) \(.name)  answer \(if .confirmed_answer == null then "none" else .confirmed_answer end)"
      + (if .confirmed_source_stamp == null then "" else "  updatedAt \(.confirmed_source_stamp | todate) (\($now - .confirmed_source_stamp) s old)" end)
      + "  owner \(.owner)" + (if .scripted_answer != null then " (scripted)" elif .owner == "scenario" then " (paused)" else "" end)
      + (if .last_error != null then "  ERROR \(.last_error)" else "" end)'
  done < <(feeds)
  if [ -n "$POOL_999" ]; then
    printf '  pool   999 %s  %s\n' "$POOL_999" "$(pool_line "$POOL_999")"
  fi
}

# Hold one venue market at a price: the plain body on the default (owned,
# asset-wide) path, so an image older than market mode still answers it; the
# posture, scope and reason otherwise.
venue_hold() { # venue_hold <coin> <price> <mode> <scope> <reason>
  local body
  if [ "$3" = owned ] && [ "$4" = asset ] && [ -z "$SCENARIOS" ]; then
    body=$(jq -cn --arg c "$1" --arg p "$2" '{coin: $c, price: $p}')
  else
    body=$(jq -cn --arg c "$1" --arg p "$2" --arg m "$3" --arg s "$4" --arg r "$5" \
      '{coin: $c, price: $p, mode: $m, scope: $s, reason: $r}')
  fi
  local venue answer said=""
  while read -r venue answer; do
    said="${said:+$said; }$venue $(echo "$answer" | jq -r 'if .served_control_owned == false then "held at \(.mark) (market mode: served without controlOwned)"
      elif .mark != null then "owned at \(.mark)" else "owned" end')"
  done < <(venues_price "$4" "$body")
  [ -n "$said" ] || die "no venue lists $1"
  echo "$said"
}

apply_price() { # apply_price <asset> <price> <mode> <reason>: every plane to one number
  local asset="$1" price="$2" mode="${3:-owned}" reason="${4:-}" coin chain name row answer
  for coin in $MARKETS; do
    printf '  %s  venue  %-12s %s\n' "$(now)" "$coin" "$(venue_hold "$coin" "$price" "$mode" asset "$reason")"
  done
  while read -r chain name; do
    row=$(feed_row "$chain" "$name"); [ -n "$row" ] || die "chain $chain lists no feed '$name'"
    answer=$(py 'import sys; from decimal import Decimal; print(int(Decimal(sys.argv[1]).scaleb(int(sys.argv[2])).to_integral_value()))' "$price" "$(echo "$row" | jq -r .decimals)")
    feed_post "$chain" override "$(jq -cn --arg n "$name" --argjson a "$answer" '{name: $n, answer: $a}')"
    printf '  %s  feed   %s %s  held at %s\n' "$(now)" "$chain" "$name" "$answer"
  done < <(feeds)
  if [ -n "$POOL_999" ]; then
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_step "$POOL_999" "$price")"
  fi
  pool_pass
  pools_settled "$ROW"
}

move() { # move <asset> <price> <pct> <steps> <step_secs> <mode>
  local asset="$1" price="$2" pct="$3" steps="${4:-1}" step_secs="${5:-20}" mode="${6:-owned}" ref targets i=0 p reason
  check_mode "$mode"
  resolve "$asset"
  [ -n "$price" ] || [ -n "$pct" ] || die "give PRICE=<usd> or PCT=<signed percent>"
  [ -z "$price" ] || [ -z "$pct" ] || die "give PRICE or PCT, not both"
  if [ "$mode" = market ]; then need_scenarios "MODE=market"; else scenarios; fi
  drop_unseeded
  reason="${RUN:+run $RUN: }make price ASSET=$1${pct:+ PCT=$pct}${price:+ PRICE=$price} STEPS=$steps MODE=$mode"
  ref=$(reference)
  # The steps: equal parts of the way from where the asset is to the target,
  # at the feed's precision (8 decimals).
  targets=$(py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
ref, price, pct, steps = Decimal(sys.argv[1]), sys.argv[2], sys.argv[3], int(sys.argv[4] or 1)
target = Decimal(price) if price else ref * (1 + Decimal(pct) / 100)
if target <= 0 or steps < 1: sys.exit("the target must be a positive price and STEPS at least 1")
for i in range(1, steps + 1):
    print(format((ref + (target - ref) * i / steps).quantize(Decimal("0.00000001")).normalize(), "f"))
' "$ref" "$price" "$pct" "$steps") || die "$targets"
  echo "== $(now)  $asset: from $ref to $(echo "$targets" | tail -1)${pct:+ ($pct %)} in $steps step(s), MODE=$mode"
  check_move "$(echo "$targets" | tail -1)"
  [ "$mode" = owned ] || market_caveat "$asset"
  for p in $targets; do
    i=$((i + 1))
    [ "$i" = 1 ] || sleep "$step_secs"
    apply_price "$asset" "$p" "$mode" "$reason"
  done
  scenarios
  status_asset "$asset"
}

# ---- the path ---------------------------------------------------------------

PATH_FILE="${PATH_FILE:-}"
PATH_PLAN=""
# How long a path's pool holds last: a day, far past any path, the bottom it
# holds and its walk back. The keeper requires an expiry; the end of a hold is
# the reset's explicit release (on its exit 0, its interruption or its own
# error), never this timer. Rejected: a duration from the plan (the path's
# seconds, the ramp's and an hour): the 2026-12-11 01:37Z walk back ran 75 min
# against 30 planned, and WBTC/WETH's hold expired mid-walk at 02:44:13Z.
# Wrong if a path is left held more than a day: the hold then ends by the
# timer, and the keeper's journal says so.
PATH_HOLD_SECS=86400
path_plan() { # the path file's steps and planes, as JSON (read once)
  [ -n "$PATH_PLAN" ] || PATH_PLAN=$(python3 -I scripts/price_path.py "$PATH_FILE" --json) || die "the path file $PATH_FILE: $PATH_PLAN"
  printf '%s\n' "$PATH_PLAN"
}
path_assets() { path_plan | jq -r '.assets[].name'; }
path_asset() { path_plan | jq -c --arg a "$1" '.assets[] | select(.name == $a)'; }

# One step of every asset together, in the order a real market moves: all
# their venue markets first (price discovery leads there), then all their
# stepped pools in ONE transaction (the keeper's joint step: one block of
# chain 1 shows every pool moved), then all their feeds (the oracles follow).
# The pool keeper follows the venues, so it finds them already at the step
# and never pulls a pool back (2026-12-10 23:03Z, venues last: it pushed
# USDC/WETH back a step, 0.27-0.35 %, for about 12 s of every step). No asset
# leads another.
path_step_all() { # path_step_all <mode> <reason> <asset> <price> [<asset> <price>...]
  local mode="$1" reason="$2" j coin chain name row answer body
  shift 2
  local -a pairs=("$@")
  for ((j = 0; j < ${#pairs[@]}; j += 2)); do
    resolve "${pairs[j]}"
    for coin in $MARKETS; do
      printf '  %s  venue  %-12s %s\n' "$(now)" "$coin" "$(venue_hold "$coin" "${pairs[j + 1]}" "$mode" asset "$reason")"
    done
  done
  body=$(for ((j = 0; j < ${#pairs[@]}; j += 2)); do
    path_asset "${pairs[j]}" | jq -c --arg p "${pairs[j + 1]}" '.step_pools[] | {pool: ., price: $p}'
  done | jq -cs '{pools: .}')
  [ "$(echo "$body" | jq '.pools | length')" = 0 ] || pools_step "$body"
  for ((j = 0; j < ${#pairs[@]}; j += 2)); do
    resolve "${pairs[j]}"
    while read -r chain name; do
      row=$(feed_row "$chain" "$name"); [ -n "$row" ] || die "chain $chain lists no feed '$name'"
      answer=$(py 'import sys; from decimal import Decimal; print(int(Decimal(sys.argv[1]).scaleb(int(sys.argv[2])).to_integral_value()))' "${pairs[j + 1]}" "$(echo "$row" | jq -r .decimals)")
      feed_post "$chain" override "$(jq -cn --arg n "$name" --argjson a "$answer" '{name: $n, answer: $a}')"
      printf '  %s  feed   %s %s  held at %s\n' "$(now)" "$chain" "$name" "$answer"
    done < <(feeds)
  done
}
# The joint pool step: every pool of the body to its price, their swaps in one
# transaction (pool-keeper POST /control/arbitrage/steps), one line a pool; a
# pool the bundle left short says how many swaps it took alone.
pools_step() { # pools_step '{"pools": [{"pool": <address>, "price": <price>}...]}'
  keeper_control arbitrage/steps "$1" \
    | jq -r --arg t "$(now)" '.[] | "  \($t)  pool   \(.pool)  " + (if .swapped then "swapped \(.price_before) -> \(.price_after) (\(.amount_in) of \(.token_in) in" + (if .steps > 1 then "; \(.steps) swaps: the bundle left it short" else "" end) + ")" else "already at \(.price_after)" end)'
}
# One asset's step (the walk back of a one-asset path, the tests).
path_step() { path_step_all "$3" "$4" "$1" "$2"; }

# A path may start where an earlier path left an asset held (a jump after a
# jump, L3b after L3a), from the held price, when every pool the earlier path
# held this one holds too: the reset of this path then releases all of it,
# its walk back starting from this path's bottom. Any other hold (a move by
# hand, a scenario not a path's) is refused as before.
continues_path() { # continues_path <the held venue's reason>
  local earlier
  case "$1" in "make price-path FILE="*) ;; *) return 1 ;; esac
  earlier=$(echo "$1" | sed -E 's/^make price-path FILE=([^ ]+).*/\1/')
  [ -f "$earlier" ] || return 1
  python3 -I scripts/price_path.py "$earlier" --json \
    | jq -e --argjson mine "$(path_plan | jq '.hold_pools | map(ascii_downcase)')" '((.hold_pools | map(ascii_downcase)) - $mine) | length == 0' >/dev/null
}

path() { # path <file> <mode> <dry> [<from step>]; a resume reads ORIGIN
  local mode="${2:-market}" dry="${3:-}" from="${4:-0}" asset n total i offset rest last="" pool t0 left col by
  local -a assets refs sources pairs cells
  PATH_FILE="$1"
  [ -n "$PATH_FILE" ] && [ -f "$PATH_FILE" ] || die "give FILE=<a path file> (config/paths/)"
  [[ "$from" =~ ^[0-9]+$ ]] || die "FROM is a step number, not '$from'"
  check_mode "$mode"
  mapfile -t assets < <(path_assets)
  if [ "$mode" = market ]; then need_scenarios "MODE=market"; else scenarios; fi
  for asset in "${assets[@]}"; do
    resolve "$asset"
    [ -n "$MARKETS" ] && [ -n "$HOME_VENUE" ] || die "$asset has no venue market: a path moves the venue first"
    [ "$from" != 0 ] && continue
    by=$(held_row "${MARKETS%% *}" | jq -r '.reason // ""')
    if [ -n "$(held_row "${MARKETS%% *}")" ]; then
      continues_path "$by" || die "${MARKETS%% *} is already held by a scenario (${by:-no reason}): make price-reset ASSET=$asset first"
      echo "  ${MARKETS%% *} is held by $by: this path continues from the held price"
    fi
    refs+=("$(reference)")
    # Where the walk back ends: the live source (a held asset's), not the held price.
    sources+=("$(held_row "${MARKETS%% *}" | jq -r '.live_oracle // empty' | grep . || echo "${refs[-1]}")")
  done
  if [ "$from" != 0 ]; then
    # A resume prices every step from the references the path started from
    # (its first line's `from`), never from where the planes are now.
    read -r -a refs <<< "${ORIGIN:-}"
    [ "${#refs[@]}" = "${#assets[@]}" ] || die "FROM=$from resumes from the path's own start: give ORIGIN=\"<its first line's from price, one per asset: ${assets[*]}>\""
  fi
  local steps
  steps=$(python3 -I scripts/price_path.py "$PATH_FILE" --targets "${refs[@]}") || die "the path's steps: $steps"
  n=$(echo "$steps" | wc -l)
  [ "$from" -lt "$n" ] || die "FROM=$from: the path has steps 0 to $((n - 1))"
  steps=$(echo "$steps" | tail -n +$((from + 1)) | awk -v o="$(echo "$steps" | sed -n "$((from + 1))p" | awk '{print $1}')" '{ $1 = $1 - o; print }')
  total=$(echo "$steps" | tail -1 | awk '{print $1}'); i=$from
  local resumed=""
  [ "$from" = 0 ] || resumed=", resumed at step $from (every step priced from the start's ${refs[*]}); the rest"
  echo "== $(now)  ${assets[*]} along $PATH_FILE in $((n - 1)) steps$resumed over $total s, MODE=$mode"
  for ((col = 0; col < ${#assets[@]}; col++)); do
    asset=${assets[col]}; resolve "$asset"
    echo "  $asset: from ${refs[col]} to $(echo "$steps" | tail -1 | awk -v c=$((col * 2 + 3)) '{print $c}') ($(path_asset "$asset" | jq -r .to_pct) %, $(path_plan | jq -r --argjson m "$(path_asset "$asset" | jq '.max_step')" 'if .jump then "a JUMP: each close one step, the spread-bound step waived; walked back in steps of at most \((.back_step // $m) * 100000 | round / 1000) %" else "steps of at most \($m * 100000 | round / 1000) %" end')); venue ${MARKETS}; feeds: ${FEED_1:+chain 1 $FEED_1}${FEED_999:+ chain 999 $FEED_999}; pools stepped: $(path_asset "$asset" | jq -r '.step_pools | join(", ")')"
    check_move "$(echo "$steps" | awk -v c=$((col * 2 + 3)) '{print $c}' | sort -g | head -1)"
  done
  echo "  held still: $(path_plan | jq -r '.hold_pools | join(", ")')"
  if [ -n "$dry" ]; then
    echo "$steps" | awk -v f="$from" '{ printf "  step %2d  +%4d s", NR - 1 + f, $1; for (c = 2; c <= NF; c += 2) printf "  %8.4f %% %s", $c, $(c + 1); printf "\n" }'
    local back=()
    for ((col = 0; col < ${#assets[@]}; col++)); do back+=("$(echo "$steps" | tail -1 | awk -v c=$((col * 2 + 3)) '{print $c}')" "${sources[col]:-${refs[col]}}"); done
    echo "  back (make price-reset ASSET=${assets[0]}, every asset of the path): $(python3 -I scripts/price_path.py "$PATH_FILE" --back "${RAMP_STEPS:-1}" "${back[@]}") steps of at most $(path_plan | jq -r --argjson m "$(path_asset "${assets[0]}" | jq '.max_step')" '(.back_step // $m) * 100000 | round / 1000') % over ${RAMP_SECS:-0} s, in this order, if the sources are still ${sources[*]:-${refs[*]}}"
    echo "  dry run: nothing was moved"
    return 0
  fi
  [ "$mode" = owned ] || market_caveat "${assets[0]}"
  for pool in $(path_plan | jq -r '.hold_pools[]'); do
    keeper_control arbitrage/hold "$(jq -cn --arg p "$pool" --argjson s "$PATH_HOLD_SECS" \
      --arg r "make price-path FILE=$PATH_FILE" '{pool: $p, seconds: $s, reason: $r}')" >/dev/null
    printf '  %s  pool   %s  held still (the arbitrageur leaves it; the reset releases it)\n' "$(now)" "$pool"
  done
  # Whatever ends the path (its last step, an interrupt, its own error), its
  # holds stand: they are the scenario's, and only the reset releases them.
  trap 'trap - INT TERM HUP EXIT; echo "  $(now)  the path was interrupted after step $i of $n: every plane it moved is held at ${last:-the start}; make price-reset ASSET=${assets[0]} walks them all back" >&2; exit 130' INT TERM HUP
  trap 'rc=$?; trap - INT TERM HUP EXIT; [ "$rc" = 0 ] || echo "  $(now)  the path failed after step $i of $n: every plane it moved is held at ${last:-the start}; make price-reset ASSET=${assets[0]} walks them all back" >&2' EXIT
  t0=$SECONDS
  while read -r offset rest; do
    left=$((offset - (SECONDS - t0)))
    # waited on, not slept in the foreground: an interrupt reaches the trap at once
    [ "$left" -le 0 ] || { sleep "$left" & wait $!; }
    echo "  step $i/$((n - 1))  +$((SECONDS - t0)) s (planned +$offset)  $rest"
    read -r -a cells <<< "$rest"
    pairs=()
    for ((col = 0; col < ${#assets[@]}; col++)); do pairs+=("${assets[col]}" "${cells[col * 2 + 1]}"); done
    path_step_all "$mode" "make price-path FILE=$PATH_FILE step $i/$((n - 1))" "${pairs[@]}"
    last=$rest; i=$((i + 1))
  done <<< "$steps"
  trap - INT TERM HUP EXIT
  local -a rows=()
  for asset in "${assets[@]}"; do resolve "$asset"; rows+=("$ROW"); done
  pools_settled "${rows[@]}"
  scenarios
  for asset in "${assets[@]}"; do status_asset "$asset"; done
}

market_caveat() {
  echo "  market mode: the venue is served WITHOUT controlOwned, so the market data does not mark this move."
  echo "  It is journaled as a scenario (GET /control/scenarios, make price-status, make substrate-attest);"
  echo "  it enters the served price history like a real move and moves measured volatility until it ages out."
  echo "  make price-reset ASSET=$1 releases it."
}

basis() { # basis <asset> <bp> <steps> <step_secs> <mode>: the venue's perp alone
  local asset="$1" bp="$2" steps="${3:-1}" step_secs="${4:-20}" mode="${5:-owned}" list ref targets i=0 p coin reason left
  check_mode "$mode"
  resolve "$asset"
  [ -n "$bp" ] || die "give BP=<signed basis points> (the perp's move from where it is)"
  list=$(perps); [ -n "$list" ] || die "$asset has no venue perp in $CONF (markets = \"$MARKETS\")"
  need_scenarios "make basis"
  reason="make basis ASSET=$1 BP=$bp STEPS=$steps MODE=$mode"
  set -- $(venue_price "$(echo "$list" | head -1)")
  [ "$1" != "?" ] || die "the venue serves no price for $(echo "$list" | head -1)"
  ref=$1
  targets=$(py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
ref, bp, steps = Decimal(sys.argv[1]), Decimal(sys.argv[2]), int(sys.argv[3] or 1)
target = ref * (1 + bp / 10000)
if target <= 0 or steps < 1: sys.exit("the target must be a positive price and STEPS at least 1")
for i in range(1, steps + 1):
    print(format((ref + (target - ref) * i / steps).quantize(Decimal("0.00000001")).normalize(), "f"))
' "$ref" "$bp" "$steps") || die "$targets"
  echo "== $(now)  $asset: the venue perp alone, from $ref to $(echo "$targets" | tail -1) ($bp bp) in $steps step(s), MODE=$mode"
  left="$(for coin in $MARKETS; do if is_spot "$coin"; then printf 'venue %s, ' "$coin"; fi; done)${FEED_1:+feed 1 $FEED_1, }${FEED_999:+feed 999 $FEED_999, }${POOL_999:+pool 999 $POOL_999 (the arbitrageur keeps it on the live market), }"
  echo "  left on their sources: ${left%, }"
  [ "$mode" = owned ] || market_caveat "$asset"
  for p in $targets; do
    i=$((i + 1))
    [ "$i" = 1 ] || sleep "$step_secs"
    for coin in $list; do
      printf '  %s  venue  %-12s %s (perp only)\n' "$(now)" "$coin" "$(venue_hold "$coin" "$p" "$mode" perp "$reason")"
    done
  done
  scenarios
  status_asset "$asset"
}

# The release's ramp (`[release]` of the table): a held price walks back to
# its source in RAMP_STEPS steps over RAMP_SECS, every plane each step.
RAMP_SECS=$(conf_num release ramp_secs); RAMP_STEPS=$(conf_num release ramp_steps)
# Step <i> of <n> from <held> to <source>: one geometric step of the way, so
# every step moves the price by the same factor.
ramp_price() { # ramp_price <held> <source> <i> <n>
  py 'import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
held, source, i, n = Decimal(sys.argv[1]), Decimal(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
print(format((held * (source / held) ** (Decimal(i) / Decimal(n))).quantize(Decimal("0.00000001")).normalize(), "f"))' "$@"
}
# ramp <asset...>: each asset held asset-wide on its row's venue walks back to
# the venue's live price (read again each step: the source keeps moving), in
# the posture it is held in; a perp-only hold is not walked (its release is a
# basis, small). The release itself (`release`) then hands every plane back
# where the market already is. A step that does not hold (its row's pool still
# outside its band, a venue that does not answer) is applied again at the same
# price after the step's share of RAMP_SECS, until it holds, and the walk goes
# on from there (`retried`): a walk back never ends in one jump. Rejected:
# ending the ramp at a failed step and releasing at once, which turns the rest
# of the walk into one move as large as the gap still left. Wrong if a step can
# never hold; then the ramp says so on every try, and an interrupt (the reset's
# trap) is the operator's release at once. Each step's own work counts against its
# share of RAMP_SECS, so the ramp lasts RAMP_SECS when every step holds.
#
# retried <secs> <what> <command...>: the command, in a subshell, until it
# succeeds; each failure said, then <secs> waited (on, not slept in the
# foreground, so an interrupt reaches the reset's trap at once) before the next try.
retried() {
  local secs="$1" what="$2" try=0
  shift 2
  until ("$@"); do
    try=$((try + 1))
    echo "  $what: the step did not hold (try $try); applied again at the same price in $secs s, never released" >&2
    sleep "$secs" & wait $!
  done
}
ramp() {
  local steps="${RAMP_STEPS:-0}" i asset row held live mode p t0 left share
  local -A start=()
  [ "${INSTANT:-}" != 1 ] && [ "$steps" -gt 1 ] || return 0
  scenarios
  for asset in "$@"; do
    resolve "$asset"; row=$(held_row "${MARKETS%% *}")
    [ -n "$row" ] && [ "$(echo "$row" | jq -r '.scope')" = asset ] && [ "$(echo "$row" | jq -r '.live_oracle // ""')" != "" ] \
      && start[$asset]=$(echo "$row" | jq -r .mark)
  done
  [ "${#start[@]}" -gt 0 ] || return 0
  # A path's walk back takes the path's own step (half its spread bound, so
  # more steps than the release's when the gap needs them) and its order.
  if [ -n "${PATH_FILE:-}" ]; then
    local -a back=()
    for asset in $(path_assets); do
      [ -n "${start[$asset]:-}" ] || continue
      resolve "$asset"; row=$(held_row "${MARKETS%% *}")
      back+=("${start[$asset]}" "$(echo "$row" | jq -r .live_oracle)")
    done
    steps=$(python3 -I scripts/price_path.py "$PATH_FILE" --back "$steps" "${back[@]}") || die "the walk back's steps from $PATH_FILE"
    echo "  ramp: in $PATH_FILE's order (venues, pools in one transaction, feeds), every asset of it in each step, each step at most half its spread bound"
  fi
  echo "  ramp: ${!start[*]} back to the source in $steps steps over ${RAMP_SECS} s (INSTANT=1 hands back at once)"
  share=$((RAMP_SECS / steps)); [ "$share" -gt 0 ] || share=1
  for i in $(seq 1 $((steps - 1))); do
    t0=$SECONDS
    scenarios
    local -a pairs=()
    for asset in "${!start[@]}"; do
      resolve "$asset"; row=$(held_row "${MARKETS%% *}")
      [ -n "$row" ] || continue
      live=$(echo "$row" | jq -r .live_oracle); mode=$(echo "$row" | jq -r .posture)
      p=$(ramp_price "${start[$asset]}" "$live" "$i" "$steps")
      echo "  ramp $i/$steps  $asset  ${start[$asset]} -> $p (source $live)"
      if [ -n "${PATH_FILE:-}" ]; then pairs+=("$asset" "$p"); continue; fi
      retried "$share" "ramp $i/$steps  $asset" apply_price "$asset" "$p" "$mode" "make price-reset ramp $i/$steps"
    done
    if [ "${#pairs[@]}" -gt 0 ]; then
      retried "$share" "ramp $i/$steps" path_step_all "$mode" "make price-reset ramp $i/$steps" "${pairs[@]}"
    fi
    left=$((share - (SECONDS - t0)))
    # waited on, not slept in the foreground: an interrupt reaches the reset's trap at once
    [ "$left" -le 0 ] || { sleep "$left" & wait $!; }
  done
}

release() { # release <asset>: back to the sources
  local asset="$1" coin chain name row
  resolve "$asset"
  for coin in $MARKETS; do
    hand_back "$coin"
    printf '  %s  venue  %-12s handed back to the live market\n' "$(now)" "$coin"
  done
  while read -r chain name; do
    row=$(feed_row "$chain" "$name")
    if [ "$(echo "$row" | jq -r .owner)" = scenario ]; then
      feed_post "$chain" resume "$(jq -cn --arg n "$name" '{name: $n}')"
      printf '  %s  feed   %s %s  resumed (its source again)\n' "$(now)" "$chain" "$name"
    fi
  done < <(feeds)
  if [ -n "$POOL_999" ] && [ -n "$MARKETS" ]; then
    # A hold ends with the scenario, and the pool has no source of its own on
    # the fork: its market price is the venue's, so that is where it is put
    # back (and where the arbitrageur keeps it from here on).
    if [ "$(keeper_control arbitrage/release "$(jq -cn --arg p "$POOL_999" '{pool: $p}')" | jq -r .released)" = true ]; then
      printf '  %s  pool   999 %s  hold released\n' "$(now)" "$POOL_999"
    fi
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_step "$POOL_999")"
  fi
}

# A path's hold names its file in its reason: the reset walks back over the
# file's planes only, and releases the pools it held.
path_of_hold() { # path_of_hold [asset]
  local reason
  [ -z "$PATH_FILE" ] || return 0
  scenarios
  [ -n "$SCENARIOS" ] || return 0
  reason=$(echo "$SCENARIOS" | jq -r '[.held[].reason // "" | select(startswith("make price-path FILE="))][0] // ""')
  [ -n "$reason" ] || return 0
  PATH_FILE=$(echo "$reason" | sed -E 's/^make price-path FILE=([^ ]+).*/\1/')
  [ -f "$PATH_FILE" ] || die "the held price came from $PATH_FILE, which this checkout does not have: its planes are unknown"
  echo "  the held price came from $PATH_FILE: its planes only are walked back"
}
release_path_pools() {
  local pool
  [ -n "$PATH_FILE" ] || return 0
  for pool in $(path_plan | jq -r '.hold_pools[]'); do
    if [ "$(keeper_control arbitrage/release "$(jq -cn --arg p "$pool" '{pool: $p}')" | jq -r .released)" = true ]; then
      printf '  %s  pool   %s  hold released\n' "$(now)" "$pool"
    fi
  done
}

# Everything a reset releases, at once: every asset it walks back (a path's
# every asset), then the pools the path held.
reset_handback() { # reset_handback <asset|''>
  local held
  for held in $( [ -n "$PATH_FILE" ] && path_assets || echo "${1:-$(assets)}"); do (release "$held") || true; done
  (release_path_pools) || true
}

reset() { # reset [asset]
  local asset="$1" chain held
  # A reset that is cut short (its caller's timeout, a closed terminal) or
  # fails on its own hands every plane back at once and releases the path's
  # pools before it ends: a hold outlives no reset, and no hold is left to a
  # timer.
  trap 'trap - TERM INT HUP EXIT; echo "  $(now)  the reset was interrupted: handing back at once" >&2
    reset_handback "$asset"; exit 1' TERM INT HUP
  trap 'rc=$?; trap - TERM INT HUP EXIT; [ "$rc" = 0 ] || { echo "  $(now)  the reset failed: handing back at once" >&2; reset_handback "$asset"; }' EXIT
  echo "== $(now)  release ${asset:-every scenario}"
  path_of_hold "$asset"
  if [ -n "$asset" ] && [ -n "$PATH_FILE" ]; then
    # A path moved its assets together: they walk back together.
    local -a all; mapfile -t all < <(path_assets)
    echo "  $PATH_FILE moved ${all[*]}: every one of them is walked back together"
    ramp "${all[@]}"
    for asset in "${all[@]}"; do release "$asset"; done
    release_path_pools
    for asset in "${all[@]}"; do status_asset "$asset"; done
    return 0
  fi
  if [ -n "$asset" ]; then ramp "$asset"; release "$asset"; release_path_pools; status_asset "$asset"; return 0; fi
  ramp $(assets)
  for asset in $(assets); do release "$asset"; done
  release_path_pools
  # Whatever else is held by name (a simulator print, a feed outside the table).
  for chain in 999 1; do
    feed_list "$chain" | jq -r '.[] | select(.owner == "scenario") | .name' | while IFS= read -r held; do
      feed_post "$chain" resume "$(jq -cn --arg n "$held" '{name: $n}')"
      printf '  %s  feed   %s %s  resumed (its source again)\n' "$(now)" "$chain" "$held"
      if [ "$chain" = 999 ]; then
        case "$held" in *:*) hand_back "$held"
          printf '  %s  venue  %-12s handed back to the live market\n' "$(now)" "$held" ;; esac
      fi
    done
  done
  for chain in 1 999; do
    held=$(feed_list "$chain" | jq -r '[.[] | select(.owner == "scenario") | .name] | join(", ")')
    [ -z "$held" ] || die "chain $chain still holds: $held"
  done
  echo "  no feed is held on either chain"
  # Whatever venue price is still held (a market outside the table, a
  # control route called by hand), in either posture.
  scenarios
  if [ -n "$SCENARIOS" ]; then
    echo "$SCENARIOS" | jq -r '[.held[].coin] | unique[]' | while IFS= read -r held; do
      hand_back "$held"
      printf '  %s  venue  %-12s handed back to the live market\n' "$(now)" "$held"
    done
    scenarios
    held=$(echo "$SCENARIOS" | jq -r '[.held[] | "\(.coin) on \(.venue)"] | join(", ")')
    [ -z "$held" ] || die "a venue still holds: $held"
    echo "  no venue price is held"
  fi
}

outage() { # outage <asset>: stop writing its feeds
  local asset="$1" chain name
  resolve "$asset"
  [ -n "$FEED_1$FEED_999" ] || die "$asset has no on-chain feed"
  echo "== $(now)  $asset: feed outage (nothing writes or restates the round; make price-reset ASSET=$asset resumes it)"
  while read -r chain name; do
    feed_post "$chain" pause "$(jq -cn --arg n "$name" '{name: $n}')"
    printf '  %s  feed   %s %s  paused\n' "$(now)" "$chain" "$name"
  done < <(feeds)
  status_asset "$asset"
}

quiet() { # quiet <asset> <secs>: every venue that lists the asset stops answering anything new for it (one coin's outage)
  local asset="$1" secs="$2" coin venue answer took=""
  resolve "$asset"
  [ -n "$MARKETS" ] || die "$asset has no venue market"
  [[ "$secs" =~ ^[1-9][0-9]*$ ]] || die "give SECS=<seconds>: a quiet always expires (make price-reset ASSET=$asset or make run-end ends it sooner)"
  echo "== $(now)  $asset: the venues answer nothing new for $MARKETS for $secs s (their live writes stop landing; the other markets keep following; price-reset or run-end ends it)"
  for coin in $MARKETS; do
    # A held price is served as the scenario's present, never quiet: the
    # coin is handed back to its live source first, then quieted there.
    hand_back "$coin"
    for venue in $(venues); do
      answer=$(venue_control "$venue" quiet "$(jq -cn --arg c "$coin" --argjson s "$secs" --arg r "run $RUN: make venue-quiet ASSET=$1 SECS=$secs" '{coin: $c, seconds: $s, reason: $r}')")
      [ -z "$answer" ] || { took="$took ${venue#*/}"; printf '  %s  venue  %-12s %s quiet until %s\n' "$(now)" "${venue#*/}" "$coin" "$(echo "$answer" | jq -r '.quiet_until_ms / 1000 | floor | todate')"; }
    done
  done
  [ -n "$took" ] || die "no venue lists $MARKETS: nothing was quieted"
  status_asset "$asset"
}

hold() { # hold <asset> <secs> <price> <pct>: keep the pool away from the venue
  local asset="$1" secs="$2" price="$3" pct="$4" ref target
  resolve "$asset"
  [ -n "$POOL_999" ] || die "$asset has no chain-999 pool in $CONF"
  [ -n "$secs" ] || die "give SECS=<seconds>: a hold always expires (make price-reset ASSET=$asset ends it sooner)"
  [ -z "$price" ] || [ -z "$pct" ] || die "give PRICE or PCT, not both"
  echo "== $(now)  $asset: the pool is held away from the venue for $secs s (the arbitrageur leaves it alone; make price-reset ASSET=$asset ends it)"
  keeper_control arbitrage/hold "$(jq -cn --arg p "$POOL_999" --argjson s "$secs" \
    --arg r "make pool-hold ASSET=$asset${pct:+ PCT=$pct}${price:+ PRICE=$price}" '{pool: $p, seconds: $s, reason: $r}')" >/dev/null
  if [ -n "$price$pct" ]; then
    ref=$(reference)
    target=$(py '
import sys
from decimal import Decimal, getcontext
getcontext().prec = 50
ref, price, pct = Decimal(sys.argv[1]), sys.argv[2], sys.argv[3]
target = Decimal(price) if price else ref * (1 + Decimal(pct) / 100)
if target <= 0: sys.exit("the target must be a positive price")
print(format(target.quantize(Decimal("0.00000001")).normalize(), "f"))
' "$ref" "$price" "$pct") || die "$target"
    printf '  %s  pool   999 %s  %s\n' "$(now)" "$POOL_999" "$(pool_step "$POOL_999" "$target")"
  fi
  status_asset "$asset"
}

status() { # status [asset]
  local asset="$1"
  scenarios
  for asset in ${asset:-$(assets)}; do
    echo "== $(now)  $asset"
    status_asset "$asset"
  done
}

# ---- recorded test runs ------------------------------------------------------

# The owner's decision (2026-12-13), replacing the order of 2026-12-11 that
# refused every override: a price moves away from the real market only inside
# a named test run. `run-start` opens the run on every plane the asset names
# (each venue listing its markets, each chain's engine for its feeds, the pool
# keeper for its stepped pool) with the run's id, asset, stated move, steps,
# who started it and its deadline, then moves the asset as `move` does. Each
# plane refuses a move of a name no open run of its own lists (403), records
# every act in the log it serves (`GET …/runs`), and ends the run by itself at
# its deadline, handing its names back to their sources and logging it, so a
# run outlives neither its deadline nor this script. `run-end` ends it now on
# every plane. Outside a run, every verb that moves or holds a price refuses
# here, before it reaches the cluster.

# plane_post <namespace> <deployment> <url> <body> -> the body on 2xx, nothing
# on 404 (the plane does not list the name, or has no such run), death on any
# other refusal with the plane's own words.
plane_post() {
  local out code
  out=$($KUBECTL -n "$1" exec "deploy/$2" -- curl -sS -m 60 -H 'content-type: application/json' \
    -w '\n%{http_code}' -d "$4" "$3") || die "$2 in $1 did not answer"
  code=${out##*$'\n'}
  case "$code" in
    2*) printf '%s\n' "${out%$'\n'*}" ;;
    404) ;;
    *) die "$2 refused (HTTP $code): ${out%$'\n'*}" ;;
  esac
}
# plane_get <namespace> <deployment> <url> -> the body (nothing if it fails).
plane_get() { $KUBECTL -n "$1" exec "deploy/$2" -- curl -sS -m 30 "$3" 2>/dev/null || true; }
# run_body <names, one a line> -> one plane's run start.
run_body() {
  jq -cn --arg id "$RUN" --arg asset "$RUN_ASSET" --arg moves "$RUN_MOVES" --argjson steps "$RUN_STEPS" \
    --arg by "$RUN_BY" --argjson deadline "$RUN_DEADLINE_SECS" --arg names "$1" \
    '{id: $id, asset: $asset, names: ($names | split("\n") | map(select(length > 0))),
      moves: $moves, steps: $steps, by: $by, deadline_secs: $deadline}'
}
feeds_on() { feeds | awk -v c="$1" '$1 == c { sub(/^[0-9]+ /, ""); print }'; }

run_start() { # run_start <id> <asset> <price> <pct> <steps> <step_secs> <mode> <deadline minutes> <by>
  RUN="$1"
  local asset="$2" price="$3" pct="$4" steps="${5:-1}" step_secs="${6:-20}" mode="${7:-owned}" minutes="$8" by="$9"
  local venue chain names opened=""
  [[ "$RUN" =~ ^[A-Za-z0-9._-]{1,64}$ ]] || die "RUN=<id> is required: 1 to 64 of [A-Za-z0-9._-]"
  [ -n "$by" ] || die "BY=<who starts the run> is required"
  { [[ "$minutes" =~ ^[0-9]+$ ]] && [ "$minutes" -ge 1 ] && [ "$minutes" -le 240 ]; } \
    || die "DEADLINE=<minutes, 1 to 240> is required: every plane ends the run by itself then"
  [ -n "$price" ] || [ -n "$pct" ] || die "give PRICE=<usd> or PCT=<signed percent>"
  [[ "$steps" =~ ^[1-9][0-9]*$ ]] || die "STEPS must be a positive count"
  resolve "$asset"
  drop_unseeded
  RUN_ASSET="$asset"; RUN_STEPS="$steps"; RUN_BY="$by"; RUN_DEADLINE_SECS=$((minutes * 60))
  RUN_MOVES="${pct:+PCT=$pct}${price:+PRICE=$price} STEPS=$steps STEP_SECS=$step_secs MODE=$mode"
  names=$(printf '%s\n' $MARKETS)
  for venue in $(venues); do
    [ -z "$(plane_post "${venue%/*}" "${venue#*/}" localhost:8091/control/run/start "$(run_body "$names")")" ] \
      || opened="$opened venue:${venue#*/}"
  done
  for chain in 1 999; do
    names=$(feeds_on "$chain")
    [ -n "$names" ] || continue
    plane_post "$(engine_ns "$chain")" engine localhost:8080/admin/run/start "$(run_body "$names")" >/dev/null
    opened="$opened engine:$chain"
  done
  if [ -n "$POOL_999" ]; then
    plane_post "$V_NS" pool-keeper localhost:8097/control/run/start "$(run_body "$POOL_999")" >/dev/null
    opened="$opened pool-keeper"
  fi
  [[ "$opened" == *venue:* ]] || die "no venue lists $MARKETS: run $RUN moves nothing"
  echo "== $(now)  run $RUN ($asset, $RUN_MOVES, by $by) opened on:$opened; every plane ends it by itself in $minutes min; end it now: make run-end RUN=$RUN"
  move "$asset" "$price" "$pct" "$steps" "$step_secs" "$mode"
}

run_end() { # run_end <id>: end it on every plane, each handing its names back
  local id="$1" body venue chain out ended=""
  [[ "$id" =~ ^[A-Za-z0-9._-]{1,64}$ ]] || die "RUN=<id> is required"
  body=$(jq -cn --arg id "$id" '{id: $id}')
  for venue in $(venues); do
    out=$(plane_post "${venue%/*}" "${venue#*/}" localhost:8091/control/run/end "$body")
    [ -z "$out" ] || { ended="$ended venue:${venue#*/}"; printf '  %s  venue  %-14s handed back: %s\n' "$(now)" "${venue#*/}" "$(echo "$out" | jq -r '.names | join(", ")')"; }
  done
  for chain in 1 999; do
    out=$(plane_post "$(engine_ns "$chain")" engine localhost:8080/admin/run/end "$body")
    [ -z "$out" ] || { ended="$ended engine:$chain"; printf '  %s  feed   %-14s resumed: %s\n' "$(now)" "chain $chain" "$(echo "$out" | jq -r '.names | join(", ")')"; }
  done
  out=$(plane_post "$V_NS" pool-keeper localhost:8097/control/run/end "$body")
  [ -z "$out" ] || { ended="$ended pool-keeper"; printf '  %s  pool   %-14s released and stepped to the venue: %s\n' "$(now)" keeper "$(echo "$out" | jq -r '.names | join(", ")')"; }
  [ -n "$ended" ] || die "no plane has an open run $id (ended already, or at its deadline: make runs)"
  echo "== $(now)  run $id ended on:$ended; every plane logged its restore"
}

runs() { # runs: every plane's open runs and its log's last entries
  local venue chain
  for venue in $(venues); do
    echo "== venue ${venue#*/}"; plane_get "${venue%/*}" "${venue#*/}" localhost:8091/control/runs | jq -c '{open: [.open[].id], log: .log[-8:]}'
  done
  for chain in 1 999; do
    echo "== engine $chain"; plane_get "$(engine_ns "$chain")" engine localhost:8080/admin/runs | jq -c '{open: [.open[].id], log: .log[-8:]}'
  done
  echo "== pool keeper"; plane_get "$V_NS" pool-keeper localhost:8097/control/runs | jq -c '{open: [.open[].id], log: .log[-8:]}'
}

case "${1:-}" in
  run-start) shift; run_start "$@"; exit ;;
  run-end) run_end "${2:-}"; exit ;;
  runs) runs; exit ;;
  move|basis|outage|hold|path|quiet)
    [ -n "${RUN:-}" ] || die "price overrides are taken only inside a recorded test run (the owner's decision, 2026-12-13): make run-start RUN=<id> ASSET=<asset> PCT=<signed %>|PRICE=<usd> STEPS=<n> STEP_SECS=<s> DEADLINE=<minutes> BY=<who>; outside one every plane refuses them" ;;
esac

case "${1:-}" in
  move)   shift; move "$@" ;;
  basis)  shift; basis "$@" ;;
  reset)  reset "${2:-}" ;;
  outage) outage "${2:-}" ;;
  hold)   hold "${2:-}" "${3:-}" "${4:-}" "${5:-}" ;;
  quiet)  quiet "${2:-}" "${3:-}" ;;
  status) status "${2:-}" ;;
  path)   path "${2:-}" "${3:-}" "${4:-}" "${5:-0}" ;;
  *) die "usage: price.sh move <asset> <price|''> <pct|''> [steps] [step_secs] [owned|market] | basis <asset> <bp> [steps] [step_secs] [owned|market] | reset [asset] | outage <asset> | hold <asset> <secs> <price|''> <pct|''> | quiet <asset> <secs> | status [asset] | path <file> [owned|market] [dry]" ;;
esac
