#!/usr/bin/env bash
# census-test: scripts/census.sh against a scratch repo whose tracked text a test writes. Every planted name is
# assembled from parts, so this file itself never carries one.
#   1. generic text (a pod's /mnt/<claim>, a <placeholder> host, a hash, "the k8s API") passes;
#   2. every deployment form fails, named file:line under deployment_name: two digits, ONE digit, with a dash,
#      UPPER case, a consumer's prefix;
#   3. every host form fails under host_path: a home directory, k3s's node directory, the /tmp work tree;
#   4. a hit is reported as file:line only, never the line's text;
#   5. untracked text and .env files are not read.
set -u
cd "$(dirname "${BASH_SOURCE[0]}")/.."
fail() { echo "census-test: FAIL: $*" >&2; exit 1; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp" "$tmp.out"' EXIT
git -C "$tmp" init -q
census() { bash scripts/census.sh "$tmp" > "$tmp.out" 2>&1; }
track() { printf '%s\n' "$2" > "$tmp/$1"; git -C "$tmp" add -f -- "$1"; }
untrack() { git -C "$tmp" rm -q --cached -- "$1"; rm -f "$tmp/$1"; }
k=k8s K=K8S
track generic.md 'tar -C /mnt/<claim>; https://mainnet-1.<tailnet>.ts.net; 0x7c517b82; the k8s API'
census || fail "generic text refused: $(cat "$tmp.out")"
for name in "${k}39" "${k}7" "${k}-7" "${K}33" "acme-${k}35"; do
  track deploy.md "seen on $name at 16:35Z (secret-marker)"
  census && fail "the deployment name $name passed"
  grep -qF 'deployment_name' "$tmp.out" || fail "$name refused under another rule: $(cat "$tmp.out")"
  grep -qF 'deploy.md:1' "$tmp.out" || fail "$name's hit is not named file:line: $(cat "$tmp.out")"
  grep -qF 'secret-marker' "$tmp.out" && fail "the census echoed the line's text"
  untrack deploy.md
done
for path in "/ho""me/alice/notes.md" "/var/lib/ran""cher/k3s/storage" "/tmp/open""code/lane/data.jsonl"; do
  track host.rs "/// measured ($path)"
  census && fail "the host path $path passed"
  grep -qF 'host_path' "$tmp.out" || fail "$path refused under another rule: $(cat "$tmp.out")"
  untrack host.rs
done
printf 'seen on %s39\n' "$k" > "$tmp/stray.md"
track .env.local "SEEN=${k}39"
census || fail "an untracked file or a .env file was read: $(cat "$tmp.out")"
echo "census: generic text passes; every deployment form (incl. one digit, dash, upper case) and host path fails as file:line only; untracked and .env text not read"
