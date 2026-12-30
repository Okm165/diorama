#!/usr/bin/env bash
# build-output-test: `make build` on a fresh tree (no target/) makes its own output directory. Run on a scratch copy
# of what the recipe reads, with podman and ctr fakes that record their call; the fake `save -o F` writes F as the
# real one does, so a missing directory fails here as it would on a fresh clone. Nothing reaches an image store.
set -u
cd "$(dirname "${BASH_SOURCE[0]}")/.."
fail() { echo "build-output: FAIL: $*" >&2; exit 1; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/repo" "$tmp/bin"
cp -a Makefile k8s config bins "$tmp/repo/"
cat > "$tmp/bin/podman" <<'P'
#!/bin/sh
echo "podman $*" >> "${0%/bin/podman}/calls"
if [ "$1" = save ]; then shift; while [ $# -gt 0 ]; do if [ "$1" = -o ]; then : > "$2" || exit 125; fi; shift; done; fi
exit 0
P
# The fake image store holds every pinned third-party image the manifests name (a host that pulled them), so
# `check-pins`, which `make build` ends with, judges the pins and not this scratch store.
grep -rhoE 'image: [^ ]+@sha256:[0-9a-f]{64}' k8s --include='*.yaml' | awk '{print $2}' | sort -u > "$tmp/store"
printf '#!/bin/sh\necho "ctr $*" >> "%s/calls"\n[ "$1 $2" = "images ls" ] && cat "%s/store"\nexit 0\n' "$tmp" "$tmp" > "$tmp/bin/ctr"
chmod +x "$tmp/bin/podman" "$tmp/bin/ctr"
[ ! -e "$tmp/repo/target" ] || fail "the scratch tree has a target/ (the test is blind)"
out=$(cd "$tmp/repo" && make --no-print-directory build INSTANCE=diorama-mainnet TAG=probe \
  RUNTIME="$tmp/bin/podman" CTR="$tmp/bin/ctr" SUDO= 2>&1) || fail "make build on a tree with no target/ failed: $(tail -c 300 <<< "$out")"
grep -q '^podman save -o target/' "$tmp/calls" || fail "make build saved no image tar under target/ (calls: $(tr '\n' ';' < "$tmp/calls"))"
grep -q '^ctr images import target/' "$tmp/calls" || fail "make build imported no image tar from target/"
echo "build-output: make build on a tree with no target/ makes it, saves the image tar there and imports it"
