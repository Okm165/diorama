#!/usr/bin/env bash
# prewarm-v.sh <daloc place file>: replay daloc's HyperEVM reads on anvil-v (scripts/prewarm-v.py says
# which and why), twice, inside the anvil-v container; prints one line per pass:
#   prewarm-v pass <n>: <reads> reads in <ms> ms
# Pass 1 fetches what the fork has not read yet (anvil-v mines nothing while it does: run it before
# daloc starts); pass 2 measures the same reads warm. V_NS (diorama-venue) and KUBECTL as epoch.sh's.
set -euo pipefail
PLACE=${1:?usage: prewarm-v.sh <daloc chains/hyperevm.toml>}
[ -f "$PLACE" ] || { echo "prewarm-v: $PLACE is missing" >&2; exit 1; }
NS=${V_NS:-diorama-venue}
KUBECTL=${KUBECTL:-kubectl}
reads=$(python3 -I "$(dirname "$0")/prewarm-v.py" "$PLACE")
count=$(grep -c '^cast ' <<<"$reads")
for pass in 1 2; do
  started=$(date +%s%N)
  printf 'export ETH_RPC_URL=http://127.0.0.1:8545\n%s\n' "$reads" | $KUBECTL -n "$NS" exec -i deploy/anvil-v -c anvil -- sh
  echo "prewarm-v pass $pass: $count reads in $(( ($(date +%s%N) - started) / 1000000 )) ms"
done
