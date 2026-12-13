#!/usr/bin/env bash
# staged.sh — run a kustomize command on an instance's overlay with this
# repo's images at one tag.
#
#   scripts/staged.sh <overlay> <tag> <command...>
#
# The tracked manifests name this repo's images without a tag: a build writes
# nothing into the tree, so the tree never disagrees with the cluster until a
# commit catches up. The tag is the apply's. A stage kustomization in a
# temporary directory takes the overlay as its one resource and sets every
# repo image's tag (`images:` with `newTag`), as daloc's scripts/k8s.sh does.
# The image names are the registry component's `newName`s, the names the
# overlay's own build emits. The command gets the stage directory as its last
# argument (`kubectl apply -k <stage>`); the stage is gone when it ends.
set -euo pipefail
[ $# -ge 3 ] || { echo "usage: scripts/staged.sh <overlay> <tag> <command...>" >&2; exit 2; }
OVERLAY=$1 TAG=$2
shift 2
[ -n "$TAG" ] || { echo "no TAG: name the commit the images were built from (TAG=<commit>)" >&2; exit 1; }
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
{
  echo "resources:"
  # kustomize takes a base by a relative path only
  echo "  - $(realpath --relative-to="$stage" "$root/$OVERLAY")"
  echo "images:"
  awk '/newName: /{print $2}' "$root/k8s/components/registry/kustomization.yaml" \
    | while read -r name; do printf '  - name: %s\n    newTag: "%s"\n' "$name" "$TAG"; done
} > "$stage/kustomization.yaml"
"$@" "$stage"
