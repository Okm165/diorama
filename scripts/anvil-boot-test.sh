#!/usr/bin/env bash
# Each anvil's boot check on its state dump, run as rendered (`kubectl
# kustomize` of each overlay), against a scratch state directory:
#
#   1. a dump still being written (another writer appending, then closing it
#      with `}`) is waited for, not judged: it is not parked and the boot goes on;
#   2. a dump that stands still and is complete boots at once;
#   3. a dump that stands still and is torn is parked as `.corrupt-…` and the
#      boot refuses;
#   4. a complete dump older than its run's serving marker (the run served and
#      ended without its exit dump: anvil dumps at exit only) is refused, not
#      parked; one newer than the marker boots.
#
# The test substitutes the state directory and shortens the poll (5 s -> 1 s);
# the rule is the rendered script's.
set -euo pipefail
# $1: the tree to render (config-lint passes its generated one, which has the
# anvil start values a fresh checkout lacks); this checkout by default.
cd "${1:-$(dirname "${BASH_SOURCE[0]}")/..}"

fail() { echo "anvil-boot: FAIL: $*" >&2; exit 1; }

check_of() { # check_of <overlay> <deployment>: the boot check, from its first line to its end marker
  kubectl kustomize "k8s/overlays/$1" | python3 -I -c '
import sys, yaml
for d in yaml.safe_load_all(sys.stdin):
    if d and d["kind"] == "Deployment" and d["metadata"]["name"] == sys.argv[1]:
        body = d["spec"]["template"]["spec"]["containers"][0]["args"][0]
        print(body[body.index("# The dump'"'"'s boot check"):body.index("# The boot check ends here.")])
' "$2"
}

run() { # run <check script> <state dir>: the check's output and status, then `booted` if it went on
  local rc=0
  ( PIN=1 sh -c "$(cat "$1"); echo booted" ) > "$2/out" 2>&1 || rc=$?
  echo "rc=$rc" >> "$2/out"
}

for pair in diorama-mainnet:anvil-t diorama-venue:anvil-v; do
  overlay=${pair%:*} deploy=${pair#*:}
  for case in writing complete torn stale; do
    dir=$(mktemp -d)
    check_of "$overlay" "$deploy" | sed -e "s#/state#$dir#g" -e 's/sleep 5; WAITED=$((WAITED + 5))/sleep 1; WAITED=$((WAITED + 1))/' > "$dir/check.sh"
    : > "$dir/.anvil-booted"
    case $case in
      writing)
        printf '{"block":' > "$dir/anvil-state.json"
        ( for i in 1 2 3 4 5 6; do sleep 0.5; printf '"%s",' "$i" >> "$dir/anvil-state.json"; done; printf '"end"}' >> "$dir/anvil-state.json" ) &
        writer=$!
        run "$dir/check.sh" "$dir"; wait "$writer"
        ls "$dir" | grep -q corrupt && fail "$deploy parked a dump that was still being written: $(cat "$dir/out")"
        grep -q '^booted$' "$dir/out" || fail "$deploy did not boot once the dump was complete: $(cat "$dir/out")"
        ;;
      complete)
        : > "$dir/.anvil-serving"; touch -d '-1 hour' "$dir/.anvil-serving"
        printf '{"block":"1"}\n' > "$dir/anvil-state.json"
        run "$dir/check.sh" "$dir"
        grep -q '^booted$' "$dir/out" || fail "$deploy refused a complete dump: $(cat "$dir/out")"
        ;;
      torn)
        printf '{"block":"1",' > "$dir/anvil-state.json"
        run "$dir/check.sh" "$dir"
        ls "$dir" | grep -q 'anvil-state.json.corrupt-' || fail "$deploy did not park a torn dump: $(cat "$dir/out")"
        grep -q '^rc=1$' "$dir/out" || fail "$deploy booted on a torn dump: $(cat "$dir/out")"
        ;;
      stale)
        printf '{"block":"1"}\n' > "$dir/anvil-state.json"; touch -d '-1 hour' "$dir/anvil-state.json"
        : > "$dir/.anvil-serving"
        run "$dir/check.sh" "$dir"
        grep -q '^booted$' "$dir/out" && fail "$deploy booted a dump older than its run's serving marker: $(cat "$dir/out")"
        grep -q '^rc=1$' "$dir/out" || fail "$deploy did not refuse a dump its run outlived: $(cat "$dir/out")"
        ls "$dir" | grep -q corrupt && fail "$deploy parked a complete dump as torn: $(cat "$dir/out")"
        ;;
    esac
    rm -rf "$dir"
  done
done
# 5. Every flag each anvil relies on is stated, and only those: a flag left
#    out falls back to anvil's default, never to "off" (58d25e4 dropped
#    `--state-interval`; anvil then dumped every 60 s, its DEFAULT_DUMP_INTERVAL,
#    and stalled the chain up to 24 s a minute). The interval is a year: no run
#    reaches it, so the only dump is the exit's.
COMMON="--color never|--host 0.0.0.0|--port 8545|--fork-block-number \"\$PIN\"|--chain-id \"\$EVM_CHAIN_ID\"|--code-size-limit 99999|--disable-pool-balance-checks|--order fifo|--auto-impersonate|--state /state/anvil-state.json|--state-interval 31536000|--timeout 20000|--retries 1|--fork-retry-backoff 1000|--no-rate-limit|--no-request-size-limit|--no-fork-node-info"
declare -A FLAGS=(
  # The receipt window: T's 60 h of 12 s blocks (a consumer's 2-day log
  # backfill, with 12 h to spare); V's 100000 one-second blocks.
  [anvil-t]="$COMMON|--fork-url \"\$EVM_URL\"|--hardfork bpo2|--enable-tx-gas-limit|--no-mining|--prune-history 32|--transaction-block-keeper 18000"
  [anvil-v]="$COMMON|--fork-url \"\$EVM_FORK_URL\"|--hardfork cancun|--gas-limit \"\$GAS_LIMIT\"|--slots-in-an-epoch 0|--block-time 1|--prune-history 500|--transaction-block-keeper 100000"
)
for pair in diorama-mainnet:anvil-t diorama-venue:anvil-v; do
  overlay=${pair%:*} deploy=${pair#*:}
  kubectl kustomize "k8s/overlays/$overlay" | python3 -I -c '
import re, sys, yaml
want = set(sys.argv[2].split("|"))
for d in yaml.safe_load_all(sys.stdin):
    if d and d["kind"] == "Deployment" and d["metadata"]["name"] == sys.argv[1]:
        body = d["spec"]["template"]["spec"]["containers"][0]["args"][0]
        cmd = body[body.index("anvil \\\n"):body.index("> \"$LOG_FIFO\"")]
        have = set(f.strip() for f in re.findall(r"--[a-z-]+(?: (?!--)[^\s\\]+)?", cmd))
        missing, extra = sorted(want - have), sorted(have - want)
        if missing or extra:
            sys.exit(f"{sys.argv[1]} flags differ from the stated set: missing {missing} (each falls back to anvil default), unstated {extra}")
        sys.exit(0)
sys.exit(f"{sys.argv[1]}: no Deployment rendered")
' "$deploy" "${FLAGS[$deploy]}" || fail "the flags of $deploy"
done
echo "anvil boot: both anvils wait for a dump being written, boot a complete one, park a torn one, refuse one their run outlived, and state every flag they rely on"
