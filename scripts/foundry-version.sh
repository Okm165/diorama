#!/usr/bin/env bash
# scripts/foundry-version.sh [--check]: the Foundry version the mirror's anvils run, read from the one place it is
# pinned: the anvil containers' image (`ghcr.io/foundry-rs/foundry:<version>@sha256:...` in k8s/base). Every such
# image must name the same version; the script prints it (e.g. `v1.8.6`).
#
# The gates' anvil (scripts/anvil-chain-test.sh runs `anvil` and `cast`) is that version too: CI installs it with
# foundry-rs/foundry-toolchain, passing this script's output (.github/workflows/ci.yml), never a typed version.
# Decided: the image is the one source, because the image is what the mirror runs. Rejected: a version typed in
# the workflow (two homes that drift), and skipping the test where no anvil is installed (a skipped gate passes
# without judging). Wrong if a gate needs a Foundry build that no image runs; that build is then named here.
#
# --check: also refuse a workflow that installs Foundry without this script's output, or types a version.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
mapfile -t versions < <(grep -rhoE 'image: ghcr\.io/foundry-rs/foundry:v[0-9]+\.[0-9]+\.[0-9]+@sha256:[0-9a-f]{64}' k8s/base \
  --include='*.yaml' | sed -E 's#.*foundry:(v[^@]+)@.*#\1#' | sort -u)
[ "${#versions[@]}" = 1 ] || { echo "foundry-version: FAIL: the anvil images pin ${#versions[@]} Foundry versions (${versions[*]:-none}); they must pin one" >&2; exit 1; }
if [ "${1:-}" = --check ]; then
  wf=.github/workflows/ci.yml
  grep -qE 'run: echo "version=\$\(bash scripts/foundry-version\.sh\)" >> "\$GITHUB_OUTPUT"' "$wf" \
    || { echo "foundry-version: FAIL: $wf does not read the version from scripts/foundry-version.sh" >&2; exit 1; }
  grep -qE 'uses: foundry-rs/foundry-toolchain@' "$wf" \
    || { echo "foundry-version: FAIL: $wf does not install Foundry (foundry-rs/foundry-toolchain)" >&2; exit 1; }
  grep -qE '^\s+version: \$\{\{ steps\.foundry\.outputs\.version \}\}$' "$wf" \
    || { echo "foundry-version: FAIL: $wf's foundry-toolchain step does not take steps.foundry.outputs.version" >&2; exit 1; }
  if grep -nE '^\s+version: ["'"'"']?v?[0-9]' "$wf" >&2; then
    echo "foundry-version: FAIL: $wf types a version; the anvil image is its one source" >&2; exit 1
  fi
  echo "foundry: the anvil images pin ${versions[0]}, and CI installs that version from them (no version typed)"
else
  echo "${versions[0]}"
fi
