# The Diorama mirror's daily commands. The Makefile is the engine (every
# target, every default); these name the ones used day to day, each taking the
# instance: `just up diorama-venue <tag>`. `TAG` is stated by whoever builds —
# a tree clean at the commit the tag names; no command here asks git anything.

set shell := ["bash", "-euo", "pipefail", "-c"]

[private]
default:
    @just --list --unsorted

# The instance's images built at `tag` and imported (the tree is not written).
build instance tag:
    @make build INSTANCE={{ instance }} TAG={{ tag }}

# Build at `tag`, then apply: the new tag rolls the pods. SKIP_SNAPSHOT=1 skips
# the snapshot step (a deployment whose chain state is already in place).
up instance tag:
    @make up INSTANCE={{ instance }} TAG={{ tag }}

# Apply what the manifests hold, this repo's images at `tag` (compiles nothing).
apply instance tag:
    @make apply INSTANCE={{ instance }} TAG={{ tag }}

# What `just apply` would change.
diff instance tag:
    @make diff INSTANCE={{ instance }} TAG={{ tag }}

# Every image pinned by tag+digest and present.
check-pins instance:
    @make check-pins INSTANCE={{ instance }}

# The instance's stack applied and the engine answering, waited for.
deploy-engine instance tag:
    @make deploy-engine INSTANCE={{ instance }} TAG={{ tag }}

# The namespace deleted; its data survives (the StorageClass retains).
delete instance:
    @make delete INSTANCE={{ instance }}

# The instance's loopback port-forwards.
forward instance:
    @make port-forward INSTANCE={{ instance }}

# The consumer harness env, in-cluster DNS.
endpoints instance:
    @make endpoints INSTANCE={{ instance }}

# The instance's pods and their recent lines.
status instance:
    @make status INSTANCE={{ instance }}

# The instance's logs judged (warnings, errors, restarts, pace).
logs instance:
    @make logs-check INSTANCE={{ instance }}

# The end-to-end smoke test of the instance.
smoke instance:
    @make smoke INSTANCE={{ instance }}

# The structural gates over the tracked tree's configuration.
config-lint:
    @make config-lint

[private]
_clean:
    rm -rf target
    podman system prune -af
