#!/usr/bin/env bash
# images-ready: the local images the manifests name, at a tag, each present in k3s (F33, 22 Dec 2026: a
# recovery's make epoch compiled its images one at a time under load ~45 for ~18 min; with NO_BUILD=1 it only
# deploys, and a missing image stops it before anything is stopped, naming the image).
#   1. every image present: exit 0, nothing said but the list;
#   2. one missing: exit 1, naming it;
#   3. the list is the manifests' own (k8s/base, k8s/kinds): no image name is written here.
# CTR is substituted by a stand-in that lists what a test says k3s holds.
set -u
cd "$(dirname "${BASH_SOURCE[0]}")/.."
fail() { echo "images-ready: FAIL: $*" >&2; exit 1; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
want=$(grep -rhoE 'image: localhost/[^ ]+' k8s/base k8s/kinds --include='*.yaml' | awk '{print $2 ":t1"}' | sort -u)
[ -n "$want" ] || fail "the manifests name no local image"
printf '#!/usr/bin/env bash\ncat %s/held\n' "$tmp" > "$tmp/ctr"; chmod +x "$tmp/ctr"
echo "$want" > "$tmp/held"
CTR="$tmp/ctr" bash scripts/images-ready.sh t1 > "$tmp/out" 2>&1 || fail "every image held, yet refused: $(cat "$tmp/out")"
gone=$(echo "$want" | head -n1)
echo "$want" | grep -vxF "$gone" > "$tmp/held"
CTR="$tmp/ctr" bash scripts/images-ready.sh t1 > "$tmp/out" 2>&1 && fail "$gone missing, yet ready"
grep -qF "$gone" "$tmp/out" || fail "the refusal does not name $gone: $(cat "$tmp/out")"
echo "$want" | sed 's/:t1$/:t0/' > "$tmp/held"
CTR="$tmp/ctr" bash scripts/images-ready.sh t1 > "$tmp/out" 2>&1 && fail "only another tag held, yet ready"
echo "images ready: the manifests' $(echo "$want" | wc -l) local images, each at the tag, or the missing one named"
