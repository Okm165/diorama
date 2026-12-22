# The Diorama mirror's engine: every target, every default. The daily commands are `just` (see justfile), which
# fronts this Makefile; `make help` lists everything.
SHELL := /bin/bash

# INSTANCE selects one deployable unit: its namespace, kustomize overlay,
# instance TOML, images and wiring all follow from it. The three units are
# structurally identical: the two mirrors (diorama-mainnet, diorama-venue) and
# the standalone bridge (diorama-cctp).
#
#   make up INSTANCE=diorama-venue
#
# Every target below that acts on a cluster takes INSTANCE, so a second
# deployment on the same host is `make up INSTANCE=<name>` with its own
# directory (see "Horizontal duplication" in the README).
INSTANCES    := diorama-mainnet diorama-venue diorama-cctp
INSTANCE     ?= diorama-mainnet
NS           := $(INSTANCE)
OVERLAY      := k8s/overlays/$(INSTANCE)

# Machine plumbing, overridable on another box (a fresh clone boots with the
# defaults; only a differently-installed cluster needs these).
#   KUBECTL     the cluster client (pass --context/--kubeconfig through it)
#   RUNTIME     the local container runtime (podman/docker) that builds+saves
#               the images `$(CTR)` imports
#   CTR         the cluster's image importer (k3s' containerd here; a
#               non-k3s cluster overrides this - e.g. `docker` needs no import
#               and `make import` can be a no-op)
#   SUDO        how privileged commands are issued (empty for root)
#   K3S_STORAGE the node's PVC backing dir (the prune-size probe)
#
# The image *registry* is not a Makefile variable: k8s/components/registry is
# the one file that maps this repo's four images to the path a non-k3s host
# pulls from, and `make registry-push` pushes the same tags there. The storage
# *class* is the other one-file cluster fact (k8s/base/shared/storageclass.yaml,
# fanned out to every claim by k8s/components/storage). A move's copy target
# (a k3s node path) is what `K3S_STORAGE` names; the `bind-claims` target
# prints it from the cluster instead, so only the prune-size probe needs it.
KUBECTL      ?= kubectl
SUDO         ?= sudo
RUNTIME      ?= podman
# An image build runs bounded on the shared host (the owner, 2026-12-07: limit
# memory everywhere, slower is fine): the container's memory cap and the
# compile's jobs.
BUILD_MEMORY ?= 6g
BUILD_JOBS   ?= 3
CTR          ?= $(SUDO) k3s ctr
K3S_STORAGE  ?= /var/lib/rancher/k3s/storage
JQ           ?= jq
KUBECTL_NS   := $(KUBECTL) -n $(NS)
IMG_TAR      := target/diorama-img.tar
PATH         := $(HOME)/.cargo/bin:$(PATH)
export PATH

# The image tag: the commit this repo's images are built from, stated by whoever
# builds and applies, never asked of git (a command surface reads no repository
# state, the owner's rule). Build from a tree clean at the commit the tag names:
# the tag's honesty is the caller's. The tracked manifests name this repo's
# images without a tag and a build writes nothing into them; `make apply` and
# `make diff` set the tag in a stage kustomization (`scripts/staged.sh`), so a
# new tag is a changed pod template and rolls the pods, and the tree never
# disagrees with the cluster until a commit catches up. What runs is the
# cluster's to say (`kubectl get deploy -o wide`).
TAG          ?=

# The images a manifest of the selected instance pins (`localhost/…` are this
# repo's builds, one binary per image, `--build-arg BIN=<binary>`).
# The config units the selected overlay deploys (`config/units/<unit>`), read
# from the overlay's own resources: one list, never a second copy here.
INSTANCE_UNITS := $(shell sed -n 's|^ *- \.\./\.\./\.\./config/units/\([a-z0-9-]*\).*|\1|p' $(OVERLAY)/kustomization.yaml 2>/dev/null)
# The kind templates those units instantiate (`k8s/kinds/<kind>`, read from each
# unit's kustomization): their images are the instance's too.
INSTANCE_KINDS := $(sort $(foreach u,$(INSTANCE_UNITS),$(shell sed -n 's|^ *- \.\./\.\./\.\./\(k8s/kinds/[a-z0-9-]*\).*|\1|p' config/units/$(u)/kustomization.yaml 2>/dev/null)))
INSTANCE_MANIFESTS := k8s/base/$(INSTANCE) $(OVERLAY) $(INSTANCE_KINDS) \
  $(patsubst ../../components/%,k8s/components/%,$(shell sed -n 's|^ *- \(\.\./\.\./components/[^ ]*\).*|\1|p' $(OVERLAY)/kustomization.yaml 2>/dev/null))
# The claim binder's image (a move's `bind-claims`): the pinned alpine the anvil
# pods already import, read from the manifest so the digest has one home.
BINDER_IMAGE       := $(shell grep -rhoE 'image: docker.io/library/alpine:[^ ]+' k8s/base --include="*.yaml" | head -1 | awk '{print $$2}')
INSTANCE_IMAGES    := $(shell grep -rhoE 'image: [^ ]+' $(INSTANCE_MANIFESTS) 2>/dev/null | awk '{print $$2}' | sort -u)
LOCAL_IMAGES       := $(filter localhost/%,$(INSTANCE_IMAGES))
PINNED_IMAGES      := $(filter-out localhost/%,$(INSTANCE_IMAGES))

# The selected instance's Namespace manifest: the overlay owns it (instance
# identity, not a service template) - one rule for every unit.
NS_MANIFEST := $(OVERLAY)/namespace.yaml

.DEFAULT_GOAL := help

# The deploy chain (spec present -> images -> secrets -> apply) is
# order-sensitive; never let a parallel make interleave it.
.NOTPARALLEL:

# The one deployment input per unit: its gitignored host file. `make up` does
# not create it (its values are this host's facts, not boilerplate); a missing
# file is named here - with the remedy - before the kustomize build refuses it
# loudly.
spec-present:
	@for u in $(INSTANCE_UNITS); do \
	  if [ ! -f config/units/$$u/host.toml ]; then \
	    echo "config/units/$$u/host.toml is missing." >&2; \
	    echo "  copy the tracked host.example.toml beside it and state this host's facts" >&2; \
	    echo "  (its endpoints, keys; \`make epoch\` writes the pin). It may carry no key" >&2; \
	    echo "  unit.toml or config/defaults.toml already sets, and no \$${VAR} reference." >&2; \
	    exit 1; \
	  fi; \
	done

# The host harness surface: the gitignored copy of harness.example.env. It is
# not configuration (no pod reads it; the operator's loopback forwards do), so
# a fresh clone bootstraps it silently.
harness-env:
	@for f in k8s/overlays/*/harness.example.env; do \
	  d=$${f%/*}; \
	  if [ ! -f "$$d/harness.env" ]; then cp "$$f" "$$d/harness.env"; echo "created $$d/harness.env from template"; fi; \
	done

##@ Deploy (any instance)

# The one command from a fresh clone: host files (the operator's one
# file) -> images (built + imported) -> the namespace -> apply. `build` runs
# `deps` itself, so the pinned third-party set is imported without a second
# pull. No chain state is imported: each anvil forks its source at the pin.
up: spec-present build secrets apply ## Build, create the namespace, apply
	@echo "== $(INSTANCE) applied"
	@echo "   watch:      make status INSTANCE=$(INSTANCE)"
	@echo "   host reach: make port-forward INSTANCE=$(INSTANCE)"
	@echo "   endpoints:  make endpoints INSTANCE=$(INSTANCE)"

# `apply` compiles nothing: everything it needs is a file, a built image or
# the cluster (2026-12-10: its old last step, `make endpoints`, ran cargo in a
# fresh export for 25 minutes and failed on a full disk, mid-roll). The harness
# env is `make endpoints`, run on its own.
# The tag the apply rolls to: an apply names what it runs.
tag-present:
	@[ -n "$(TAG)" ] || { echo "no TAG: name the commit the images were built from (make $(MAKECMDGOALS) TAG=<commit>)" >&2; exit 1; }

apply: spec-present tag-present secrets anvil-env ## Apply the selected instance's stack, its images at TAG (compiles nothing)
	./scripts/staged.sh $(OVERLAY) "$(TAG)" $(KUBECTL) apply -k

diff: spec-present tag-present anvil-env ## Show what `make apply TAG=<commit>` would change
	./scripts/staged.sh $(OVERLAY) "$(TAG)" $(KUBECTL) diff -k || true

# The anvil pod's start values for each chain unit of the instance
# (config/units/<chain>/anvil.env, gitignored: it carries the host's pin), by
# the chain's own loader - the `anvil-env` of the engine image the manifests
# run, so nothing compiles and the values are the deployed code's. The unit's
# kustomization makes them a hash-named ConfigMap, the only unit input of the
# anvil pod.
ANVIL_ENV_IMAGE = $(shell grep -m1 -oE 'localhost/diorama-chain-engine' k8s/kinds/chain/engine.yaml):$(TAG)
anvil-env: spec-present tag-present ## Render each chain unit's anvil start values from the engine image at TAG (compiles nothing)
	@for u in $(INSTANCE_UNITS); do \
	  grep -q '^\[chain\]' config/units/$$u/unit.toml || continue; \
	  $(RUNTIME) image exists "$(ANVIL_ENV_IMAGE)" \
	    || { echo "$(ANVIL_ENV_IMAGE) is not in $(RUNTIME)'s store: make images (or load it) first" >&2; exit 1; }; \
	  tar -C config -cf - . | $(RUNTIME) run --rm -i --network none --entrypoint /bin/sh "$(ANVIL_ENV_IMAGE)" -c \
	    'mkdir -p /tmp/c && tar -xf - -C /tmp/c && /usr/local/bin/entrypoint anvil-env --config /tmp/c/units/'"$$u"'/unit.toml --out /tmp/anvil.env >&2 && cat /tmp/anvil.env' \
	    > config/units/$$u/anvil.env.new || { rm -f config/units/$$u/anvil.env.new; exit 1; }; \
	  mv config/units/$$u/anvil.env.new config/units/$$u/anvil.env; \
	  echo "  config/units/$$u/anvil.env: $$(tr '\n' ' ' < config/units/$$u/anvil.env)"; \
	done

delete: ## Delete the namespace (data survives: the StorageClass is Retain)
	$(KUBECTL) delete namespace $(NS) --ignore-not-found

##@ Move (a stack to another cluster)

# The target-side first step: the namespace and the instance's claims only (no
# workload starts), bound through a throwaway pod - with WaitForFirstConsumer a
# claim only binds when a pod consumes it, and only then does a node-local
# provisioner create the volume's path. The pod is left holding every claim so
# a pod-mediated copy (a CSI cluster: no node path to rsync into) has a writer;
# `unbind-claims` releases them before `make apply`.
#
# The printed `claim -> PV -> path` line is the copy destination: on a
# node-local provisioner it is a directory on the node, on a CSI provisioner
# the volume handle (copy through the binder pod instead).
bind-claims: spec-present ## Create + bind the instance's claims, print each claim's volume path (a move's target step)
	@$(KUBECTL) apply -f $(NS_MANIFEST) >/dev/null
	@$(KUBECTL) kustomize $(OVERLAY) \
	  | awk 'BEGIN{RS="---\n"; ORS=""} /(^|\n)kind: PersistentVolumeClaim\n/{print "---\n" $$0}' \
	  | $(KUBECTL) -n $(NS) apply -f - >/dev/null
	@claims=$$($(KUBECTL) -n $(NS) get pvc -o json | $(JQ) -c '[.items[].metadata.name]'); \
	 [ "$$claims" != "[]" ] || { echo "no claims in $(NS)" >&2; exit 1; }; \
	 $(KUBECTL) -n $(NS) delete pod claim-binder --ignore-not-found >/dev/null; \
	 $(JQ) -n --argjson c "$$claims" '
	   {apiVersion:"v1", kind:"Pod", metadata:{name:"claim-binder"},
	    spec:{restartPolicy:"Never",
	      containers:[{name:"hold", image:"$(BINDER_IMAGE)", command:["sh","-c","sleep 3600"],
	        volumeMounts:[$$c[] | {name:., mountPath:("/mnt/" + .)}]}],
	      volumes:[$$c[] | {name:., persistentVolumeClaim:{claimName:.}}]}}' \
	   | $(KUBECTL) -n $(NS) apply -f - >/dev/null
	@$(KUBECTL) -n $(NS) wait --for=jsonpath='{.status.phase}'=Bound pvc --all --timeout=300s
	@$(KUBECTL) -n $(NS) get pvc
	@echo "--- volume paths (copy destinations)"
	@for p in $$($(KUBECTL) -n $(NS) get pvc -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}'); do \
	  v=$$($(KUBECTL) -n $(NS) get pvc "$$p" -o jsonpath='{.spec.volumeName}'); \
	  path=$$($(KUBECTL) get pv "$$v" -o jsonpath='{.spec.local.path}{.spec.hostPath.path}{.spec.csi.volumeHandle}' 2>/dev/null); \
	  printf "  %-16s %-45s %s\n" "$$p" "$$v" "$${path:-<no node path: copy through the claim-binder pod>}"; \
	done

unbind-claims: ## Release the claims (delete the binder pod) before starting the stack
	@$(KUBECTL) -n $(NS) delete pod claim-binder --ignore-not-found

##@ Images (a machine cannot clone these: they are built here)

# Every image is pinned by full version tag (see k8s/base/**/*.yaml). Pre-pulling
# them into the k3s containerd store keeps pod start-up independent of registry
# DNS at deploy time (a pull at pod start once turned a deploy into ImagePullBackOff).
# They are pulled by containerd itself, by `name:tag@digest`, the exact reference
# the pods and check-pins name; an image already present is not pulled again.
# Images nothing is running are removed by kubelet's image GC whenever the image
# filesystem is above its high threshold (85%): measured 2026-11-26 at 86% disk,
# the pins and the freshly built engine were imported and then GC'd within five
# minutes, before apply. Keep the disk under the threshold before an epoch.
# Single source of truth: the manifests. LOCAL_IMAGES are the images this repo
# builds (one binary per image, `--build-arg BIN`); PINNED_IMAGES are the
# third-party references, pinned by tag *and* digest. Bumping a version means
# editing the manifest once.
deps: ## Pull the selected instance's pinned third-party images into k3s (no build)
	@for img in $(PINNED_IMAGES); do \
	  if $(CTR) images ls -q 2>/dev/null | grep -qxF "$$img"; then printf "== %s present\n" "$$img"; continue; fi; \
	  printf "== %s\n" "$$img"; \
	  $(CTR) images pull "$$img" >/dev/null || exit 1; \
	done
	@echo "third-party images in k3s: $(PINNED_IMAGES)"

# --no-cache is deliberate: a cached layer once survived a source change and
# the old binary shipped under the pinned tag (measured 2026-11-12 - two
# builds of the same tag printed one digest while crates/anvil differed). A
# deploy image must be reproducible from the tree, never "probably the tree";
# the dependency layer costs ~30 s uncached.
#
# The tag is `TAG`, stated by whoever builds (a tree clean at the commit it
# names), so an unnamed build is refused, and an image already in the cluster
# store under this tag is this build (REBUILD=1 builds it again anyway). The
# build writes nothing into the tree: `make apply TAG=<commit>` sets the tag.
build: ## Build + import the instance's images, tagged with `TAG` (the tree is not written)
	@[ -n "$(TAG)" ] || { echo "no TAG: name the commit the image is built from (make build TAG=<commit>)" >&2; exit 1; }
	@for ref in $(LOCAL_IMAGES); do \
	  name=$${ref%:*}; bin=$${name##*/}; want="$$name:$(TAG)"; \
	  if [ ! -f "bins/$$bin/src/main.rs" ]; then \
	    printf "  %-62s manifest only (bins/%s has no source yet)\n" "$$ref" "$$bin"; continue; \
	  fi; \
	  if [ -z "$(REBUILD)" ] && $(CTR) images ls -q 2>/dev/null | grep -qxF "$$want"; then \
	    printf "== %s (already built from this commit)\n" "$$want"; \
	  else \
	    printf "== %s (build)\n" "$$want"; \
	    $(RUNTIME) build --no-cache -q --memory=$(BUILD_MEMORY) -f Dockerfile --build-arg BIN=$$bin --build-arg CARGO_BUILD_JOBS=$(BUILD_JOBS) -t "$$want" . || exit 1; \
	    rm -f "$(IMG_TAR)"; \
	    $(RUNTIME) save -o "$(IMG_TAR)" "$$want" || exit 1; \
	    $(CTR) images import "$(IMG_TAR)" >/dev/null || exit 1; \
	  fi; \
	done
	@rm -f "$(IMG_TAR)"
	@echo "local images at $(TAG): $(foreach ref,$(LOCAL_IMAGES),$(firstword $(subst :, ,$(ref))))"
	@$(MAKE) --no-print-directory deps INSTANCE=$(INSTANCE)
	@$(MAKE) --no-print-directory check-pins INSTANCE=$(INSTANCE)

import: build ## Alias of `build` (kept for the documented pipeline: build + import)

# The one registry point: k8s/components/registry maps each of this repo's four
# images from its local build name (`localhost/…`, the k3s store prefix) to the
# name the cluster pulls. Nothing else names a registry or a path.
REGISTRY_COMPONENT := k8s/components/registry/kustomization.yaml

registry-push: tag-present ## Tag + push this instance's images at TAG to the registry the component names (registry hosts)
	@set -u; pushed=0; \
	for ref in $(addsuffix :$(TAG),$(LOCAL_IMAGES)); do \
	  want=$$(awk -v old="$$ref" '\
	    /^  - name: /{n=$$3} \
	    /newName: /{ if (n != "" && index(old, n ":") == 1) print $$2 ":" substr(old, length(n) + 2); n="" }' \
	    $(REGISTRY_COMPONENT)); \
	  [ -n "$$want" ] || { echo "  $$ref: no mapping in $(REGISTRY_COMPONENT)" >&2; exit 1; }; \
	  if [ "$$ref" = "$$want" ]; then printf "  %-58s local build (no registry configured)\n" "$$ref"; continue; fi; \
	  printf "  %-58s -> %s\n" "$$ref" "$$want"; \
	  $(RUNTIME) tag "$$ref" "$$want" || exit 1; \
	  $(RUNTIME) push -q "$$want" || exit 1; \
	  pushed=1; \
	done; \
	if [ $$pushed -eq 1 ]; then echo "pushed: $(LOCAL_IMAGES)"; \
	else echo "nothing pushed: $(REGISTRY_COMPONENT) still names the local builds (the k3s import path)"; fi

check-pins: ## Verify every image reference is pinned by tag+digest and present locally
	@fail=0; \
	for ref in $(INSTANCE_IMAGES); do \
	  case "$$ref" in \
	    localhost/*) \
	      printf "  %-62s local build, its tag set at apply (TAG)\n" "$$ref" ;; \
	    *@sha256:*) \
	      if $(CTR) images ls -q 2>/dev/null | grep -qF "$${ref%%@*}@$${ref##*@}" \
	         || $(CTR) images ls -q 2>/dev/null | grep -qF "$${ref##*@}"; then \
	        printf "  %-62s pinned + present locally\n" "$${ref%%@*}"; \
	      else \
	        printf "  %-62s PINNED BUT MISSING locally\n" "$${ref%%@*}"; fail=1; \
	      fi ;; \
	    *) \
	      printf "  %-62s NOT PINNED (no digest)\n" "$$ref"; fail=1 ;; \
	  esac; \
	done; \
	if grep -rqE 'image: [^ ]*:latest' k8s/; then echo "  'latest' tag found in k8s/"; fail=1; fi; \
	if [ $$fail -eq 0 ]; then echo "all images pinned by tag+digest and present"; \
	else echo "pin check FAILED"; exit 1; fi

deploy-engine: build apply ## Build at the sources' commit, apply (the new tag rolls the pods), wait for the engine
	@# Bound the wait by the Deployment's own progressDeadlineSeconds (the
	@# Kubernetes default is 600s when unset), not a second hardcoded timeout.
	@deadline=$$($(KUBECTL) -n $(NS) get deploy/engine -o jsonpath='{.spec.progressDeadlineSeconds}' 2>/dev/null); \
	 $(KUBECTL_NS) rollout status deploy/engine --timeout="$${deadline:-600}s"

##@ Namespace

# No k8s-native credential is generated: every configuration value - keyed
# endpoints, the relay wallet - lives in a unit's gitignored host file, which
# is mounted into the pods as a file. This creates the namespace the unit
# Secrets land in.
secrets: ## Create the namespace (idempotent)
	@$(KUBECTL) apply -f $(NS_MANIFEST) >/dev/null

# The one reset. A chain rewrite on either chain is a full reset of the
# harness: all three instances stop, every piece of the old epoch's state is
# cleared (anvil dumps, pins and boot markers; engine cursors, shadow registries
# and journals; both simulators' and the bridge's state), both anvils fork again
# at the given pins, and the run ends with assertions - it exits 0 only when
# they all hold. No prompt: the pins are the confirmation. See scripts/epoch.sh.
epoch: ## Fresh epoch on BOTH chains (DESTRUCTIVE): make epoch TAG=<commit> T_PIN=<chain-1 block> [V_PIN=<chain-999 block>] [NO_BUILD=1]
	@KUBECTL="$(KUBECTL)" MAKE="$(MAKE)" TAG="$(TAG)" NO_BUILD="$(NO_BUILD)" ./scripts/epoch.sh "$(T_PIN)" "$(V_PIN)"

prewarm-v: ## Replay daloc's HyperEVM reads on anvil-v so its next start reads warm state: make prewarm-v PLACE=<daloc chains/hyperevm.toml>
	@KUBECTL="$(KUBECTL)" ./scripts/prewarm-v.sh "$(PLACE)"

##@ Host access (loopback only: the services bind ClusterIP by design)

# Exactly the forwards `harness.env` names, in the background. The file is read,
# not sourced: kustomize takes its values literally, so one naming two ports
# carries a space unquoted, and a shell ran the second port as a command. The anvil
# cheatcode set and /admin/* must never be a NodePort (they bind every host
# interface); a ClusterIP + a loopback forward is the only reachable shape.
port-forward: harness-env ## Open the instance's loopback port-forwards (FORWARD_* in harness.env)
	@pids=""; \
	while IFS='=' read -r var spec; do \
	  svc=$$(echo "$$var" | sed -E 's/^FORWARD_//; s/_/-/g' | tr 'A-Z' 'a-z'); \
	  echo "  $$svc: $$spec"; \
	  $(KUBECTL_NS) port-forward --address 127.0.0.1 "svc/$$svc" $$spec & pids="$$pids $$!"; \
	done < <(grep -E '^FORWARD_[A-Z0-9_]+=' $(OVERLAY)/harness.env | sort); \
	trap 'kill'$$pids' 2>/dev/null' EXIT INT TERM; wait

endpoints: spec-present harness-env ## Render the consumer harness env for the selected instance (in-cluster DNS)
	@# The block `make port-forward` complements: every chain id and service
	@# name derived from the merged instance config, never repeated in a
	@# manifest. The unit files are self-sustained - every value resolves
	@# from the files alone, with no pod environment at all.
	@for u in $(INSTANCE_UNITS); do \
	  cargo run -q -p diorama-config -- export-env config/units/$$u/unit.toml --section client || exit 1; \
	done

##@ Operate (any instance)

status: ## Pods, PVCs, engine status
	@$(KUBECTL_NS) get pods -o wide
	@$(KUBECTL_NS) get pvc
	@echo "--- engine status ---"
	@$(KUBECTL_NS) exec deploy/engine -- curl -sf http://localhost:8080/status | jq . 2>/dev/null || echo "(no engine in $(NS), or not ready)"

logs: ## Tail logs of all pods of the selected instance (follow)
	$(KUBECTL_NS) logs -f -l app.kubernetes.io/part-of=$(NS) --max-log-requests=10 --prefix

logs-%: ## Tail logs of one component, e.g. make logs-engine / logs-anvil-v
	$(KUBECTL_NS) logs -f deploy/$* --tail=100

smoke: ## End-to-end smoke test of the selected mirror (mainnet, venue)
	@case $(INSTANCE) in \
	  diorama-mainnet) ./scripts/smoke.sh --side mainnet ;; \
	  diorama-venue) ./scripts/smoke.sh --side venue ;; \
	  *) echo "$(INSTANCE) has no smoke suite (TESTING.md: one row per reason)" ;; \
	esac

##@ Forensics (read-only)

mirror-freshness: ## One view of the execution, market-data, venue and relay planes
	./scripts/mirror-freshness.sh

substrate-attest: ## Read-only substrate invariants: cursors, pins, the chain-999 pools, bridge, host
	./scripts/substrate-attest.sh

logs-check: ## Deep log scan: warnings/errors per component (last 30 min, normalized)
	@for c in $$($(KUBECTL_NS) get deploy -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null); do \
	  printf "== %s\n" "$$c"; \
	  $(KUBECTL) -n $(NS) logs deploy/$$c --since=30m 2>/dev/null \
	    | grep -aE "WARN|ERROR|\"level\":\"(WARN|ERROR)\"" \
	    | sed -E 's/\"timestamp\":\"[^\"]*\"/TS/; s/[0-9a-fx]{8,}/HEX/g; s/[0-9]{4,}/N/g' \
	    | sort | uniq -c | sort -rn | head -6; \
	done

##@ Scenarios (one verb for the venue, the feeds and the pool)

# A price scenario moves an asset on every plane together - the simulator's
# market, the asset's feed on each chain, the pool it is sold into - because a
# consumer refuses a scenario whose planes disagree. The simulator holds the
# market and each engine its feed as state; `price-reset` releases all of it.
# `config/scenario.toml` names the planes per asset; scripts/price.sh is the
# whole implementation and says what it cannot move (chain 1's pools).
#
# The chain-999 pools have one sender, the simulator's arbitrageur (declared in
# the same table): between scenarios it trades a pool back to the venue's price
# whenever the pool leaves its own fee band, and the scenario verb's pool step
# is a call to it. So a scenario that moves the venue is followed by the pool,
# a liquidation's sale is traded back, and a scenario that wants the pool away
# from the venue holds it (`pool-hold`, always with an expiry).
#
# MODE=market is the controlled-test posture: the venue is served without
# `controlOwned`, so the consumer reads the move as a market (it is still a
# journaled scenario; see the README's "Market mode"). `basis` moves the venue's
# perp alone and leaves the spot pair, the feeds and the pool on their sources.
run-start: ## Open a recorded test run on every plane the asset names, then move it (the only door to a price move): make run-start RUN=<id> ASSET=WETH PCT=-18 | PRICE=<usd> STEPS=2 STEP_SECS=30 DEADLINE=<minutes> BY=<who> [MODE=owned|market]
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh run-start "$(RUN)" "$(ASSET)" "$(PRICE)" "$(PCT)" "$(or $(STEPS),1)" "$(or $(STEP_SECS),20)" "$(or $(MODE),owned)" "$(DEADLINE)" "$(BY)"

run-end: ## End a test run on every plane now; each hands its names back to the real market and logs it: make run-end RUN=<id>
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh run-end "$(RUN)"

runs: ## Every plane's open test runs and the last entries of its audit log
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh runs

price: ## Move an asset's price everywhere: make price ASSET=WHYPE PCT=-10 | PRICE=52 [STEPS=3 STEP_SECS=20] [MODE=owned|market]
	@KUBECTL="$(KUBECTL)" RUN="$(RUN)" ./scripts/price.sh move "$(ASSET)" "$(PRICE)" "$(PCT)" "$(or $(STEPS),1)" "$(or $(STEP_SECS),20)" "$(or $(MODE),owned)"

basis: ## Move an asset's venue perp alone (basis widening): make basis ASSET=WHYPE BP=+80 [STEPS=1 STEP_SECS=20] [MODE=owned|market]
	@KUBECTL="$(KUBECTL)" RUN="$(RUN)" ./scripts/price.sh basis "$(ASSET)" "$(BP)" "$(or $(STEPS),1)" "$(or $(STEP_SECS),20)" "$(or $(MODE),owned)"

price-path: ## Walk an asset along a real fall's steps, only the planes its file names: make price-path FILE=config/paths/eth-crash-19.toml [DRY=1] [MODE=owned|market] [FROM=<step> ORIGIN="<start price per asset>"]
	@KUBECTL="$(KUBECTL)" RUN="$(RUN)" ORIGIN="$(ORIGIN)" ./scripts/price.sh path "$(FILE)" "$(or $(MODE),market)" "$(DRY)" "$(or $(FROM),0)"

price-reset: ## Release scenarios to their sources, walked back over [release] of config/scenario.toml: make price-reset [ASSET=WHYPE] [INSTANT=1]
	@KUBECTL="$(KUBECTL)" INSTANT="$(INSTANT)" ./scripts/price.sh reset "$(ASSET)"

price-status: ## Every plane's price for an asset, read-only: make price-status [ASSET=WHYPE]
	@KUBECTL="$(KUBECTL)" ./scripts/price.sh status "$(ASSET)"

feed-outage: ## Stop writing an asset's feeds so they age (price-reset resumes): make feed-outage ASSET=WHYPE
	@KUBECTL="$(KUBECTL)" RUN="$(RUN)" ./scripts/price.sh outage "$(ASSET)"

venue-quiet: ## One coin's outage: every venue listing the asset answers nothing new for it for SECS (price-reset or run-end ends it): make venue-quiet RUN=<id> ASSET=WETH SECS=480
	@KUBECTL="$(KUBECTL)" RUN="$(RUN)" ./scripts/price.sh quiet "$(ASSET)" "$(SECS)"

pool-hold: ## Keep a pool away from the venue's price for SECS (price-reset ends it): make pool-hold ASSET=WHYPE SECS=600 [PCT=-5 | PRICE=58]
	@KUBECTL="$(KUBECTL)" RUN="$(RUN)" ./scripts/price.sh hold "$(ASSET)" "$(SECS)" "$(PRICE)" "$(PCT)"

# The selected instance's anvils (one per mirror; the bridge has none), read
# lazily: the recipes that need them query the cluster when they run, never at
# parse time (an offline `make help` must not hit the cluster).
ANVILS = $(shell $(KUBECTL_NS) get deploy -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null | grep -- '-v$$\|-t$$')

##@ Drills (a mirror's own levers)

pin-show: ## Show the resolved fork pins of the instance's anvils
	@for c in $(ANVILS); do \
		printf "%s pin: " $$c; $(KUBECTL_NS) exec deploy/$$c -- cat /state/pin 2>/dev/null || echo "(not resolved yet)"; \
	done

##@ Develop

test-engine: ## Run workspace unit tests on the host (cargo)
	cargo test --workspace

config-check: ## Validate every unit through the layered loader (its live host file, or the tracked template on a fresh clone), every kind's one shape, and the scenario table
	@for f in config/units/*/unit.toml; do \
	  cargo run -q -p diorama-config -- check "$$f" || exit 1; \
	done
	@cargo run -q -p diorama-config -- shape config/units/*/unit.toml
	@cargo run -q -p diorama-config -- scenario config/scenario.toml

config-lint: ## Structural gates over the tracked tree (wiring keys, templates, image pins)
	@./scripts/config-lint.sh

fitness: toolchain-check lint design-assertions config-check ast-scope config-lint ## Run the structural gates: toolchain, lint, design assertions, config check, AST scope, config lint

ci: ## Run the exact CI gates locally: workspace tests, then fitness
	cargo test --workspace --locked
	$(MAKE) fitness

toolchain-check: ## The pinned toolchain, the CI pin and Cargo's rust-version agree
	@pin=$$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml); \
	[ -n "$$pin" ] || { echo "FAIL: rust-toolchain.toml names no channel (a host would build with its own default)" >&2; exit 1; }; \
	ci=$$(sed -n 's/^ *toolchain: *\(.*\)/\1/p' .github/workflows/ci.yml | head -1); \
	[ "$$pin" = "$$ci" ] || { echo "FAIL: rust-toolchain.toml pins $$pin but CI builds with $${ci:-<no toolchain: line>}" >&2; exit 1; }; \
	msrv=$$(sed -n 's/^rust-version *= *"\(.*\)"/\1/p' Cargo.toml | head -1); \
	[ -n "$$msrv" ] || { echo "FAIL: Cargo.toml names no rust-version" >&2; exit 1; }; \
	[ "$$(echo "$$pin" | cut -d. -f1,2)" = "$$msrv" ] || { echo "FAIL: toolchain $$pin and rust-version $$msrv disagree" >&2; exit 1; }; \
	echo "toolchain ok: $$pin (Cargo rust-version $${msrv}, CI pin $$ci)"

lint: ## lint-gate: clippy, all targets, warnings are errors
	cargo clippy --workspace --all-targets -- -D warnings

design-assertions: ## Public types keep Send + Sync (rule 11)
	cargo test --workspace design_assertions

ast-scope: ## AST scope analysis: fn/struct size and nesting depth (syn, the compiler's parser)
	cargo run -q -p diorama-ast-scope -- crates bins

##@ Help

# The instance list, spelled for the usage line.
space := $(subst ,, )
INSTANCE_LIST := $(subst $(space),|,$(strip $(INSTANCES)))

help: ## Show this help
	@awk 'BEGIN {FS = ":.*##"; printf "\nUsage: make \033[36m<target>\033[0m INSTANCE={$(INSTANCE_LIST)}\n"} \
		/^[a-zA-Z0-9_-]+:.*?##/ { printf "  \033[36m%-22s\033[0m %s\n", $$1, $$2 } \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) }' $(MAKEFILE_LIST)
	@echo

.PHONY: up spec-present tag-present harness-env apply diff delete bind-claims unbind-claims deps build import registry-push check-pins deploy-engine \
	secrets epoch prewarm-v port-forward endpoints status logs logs-check smoke \
	mirror-freshness substrate-attest pin-show \
	price basis price-reset price-status feed-outage pool-hold \
	test-engine config-check config-lint fitness ci lint design-assertions ast-scope help
