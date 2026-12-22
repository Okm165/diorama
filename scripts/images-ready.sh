#!/usr/bin/env bash
# images-ready.sh <tag>: every local image the manifests name (k8s/base, k8s/kinds), at <tag>, is in k3s.
# Exit 0 printing the list; exit 1 naming each missing one. Read-only. CTR as the Makefile's (sudo k3s ctr).
# Used by `make epoch NO_BUILD=1` (F33): a recovery deploys images built when their commit landed, and never
# compiles; a missing image stops it before anything is stopped.
set -u
cd "$(dirname "${BASH_SOURCE[0]}")/.."
TAG=${1:?usage: images-ready.sh <tag>}
CTR=${CTR:-sudo k3s ctr}
held=$($CTR images ls -q) || { echo "images-ready: cannot list k3s's images ($CTR images ls -q)" >&2; exit 1; }
missing=0
for image in $(grep -rhoE 'image: localhost/[^ ]+' k8s/base k8s/kinds --include='*.yaml' | awk -v tag="$TAG" '{print $2 ":" tag}' | sort -u); do
  if grep -qxF "$image" <<< "$held"; then echo "ready $image"; else echo "images-ready: $image is not in k3s (build it: make build TAG=$TAG, or postland.sh)" >&2; missing=1; fi
done
exit $missing
