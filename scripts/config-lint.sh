#!/usr/bin/env bash
# scripts/config-lint.sh — the trackable tree's deployment gates, no cluster.
#
# The configuration model: a unit (config/units/<unit>) is loaded from three
# files — config/defaults.toml (the kinds' shared values), its tracked
# unit.toml, and this host's gitignored host.toml (the tracked
# host.example.toml standing in on a fresh clone) — every key with one home
# (the loader refuses a key in two), every unit of a kind with one shape
# (`diorama-config shape`, run by `make config-check`). Mounted into the pods
# as files: no `${VAR}`, no config env, no config Secret. The gates:
#
#   1. no `${VAR}` reference survives in any TOML layer;
#   2. no config-bearing env or Secret in the manifests: no `envFrom`, no
#      `configMapKeyRef`, no `secretKeyRef`; the only Secret volumes are each
#      unit's `<unit>-unit` (its host file carries keys);
#   3. every overlay builds from its units' files, and a build fails loudly
#      when a unit's host.toml is absent (the no-silent-gap behavior);
#   4. the units are one shape on disk (the same tracked files each), the two
#      chain overlays carry the same files, and the Makefile keeps its
#      instance-parameterized surface;
#   5. no machine-specific literal in a tracked manifest (a PV `volumeName`,
#      a `latest` tag, an unpinned third-party image); every template has its
#      bootstrap rule (harness) or its remedy (host file), and no live file is
#      tracked;
#   6. the live audit: `scripts/cluster-config-audit.txt` names every key the
#      live pods resolve, as a dotted path into a unit's merged config, and a
#      journal outside the engine's state root is refused;
#   7. the two cluster facts a move changes are single-valued: the
#      StorageClass name and the repo images' registry path;
#   8. a host file (live or template) carries host facts only: endpoints, the
#      epoch pin, the relay key — a product fact in it is one a fresh clone
#      would silently lose;
#   9. a consumer asks only what is served and kept (`scripts/surface-check.py`;
#      `make epoch` runs it on DALOC_VENUES);
#  10. no component names a concrete chain or venue in code outside the adapter
#      that speaks its wire (`scripts/code-names.py`).
#
# Exit: 0 clean, 1 with one line per violation; a stop names its line
# (scripts/loud.sh).
# shellcheck source=scripts/loud.sh
source "$(dirname "${BASH_SOURCE[0]}")/loud.sh"

ROOT="${REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
cd "$ROOT"
fail=0
bad() { echo "FAIL: $*" >&2; fail=1; }

# Discovered, not listed: an overlay or a unit added under its directory is
# built and checked without editing this script.
mapfile -t instances < <(cd k8s/overlays && printf '%s\n' */ | tr -d / | sort)
mapfile -t units < <(cd config/units && printf '%s\n' */ | tr -d / | sort)

# 1. No `${VAR}` reference in any TOML layer (comments excluded: the rule
#    itself is documented inside the files).
if grep -rn '^\s*[^#].*\${' config/defaults.toml config/units/*/*.toml | grep -q .; then
    grep -rn '^\s*[^#].*\${' config/defaults.toml config/units/*/*.toml >&2
    bad "a \${VAR} reference survives in a TOML layer (the unit files are self-sustained: values are hardcoded)"
fi

# 2. No config-bearing env or Secret in the manifests.
if grep -rn "envFrom:" k8s/ --include="*.yaml" | grep -q .; then
    grep -rn "envFrom:" k8s/ --include="*.yaml" >&2
    bad "envFrom in a manifest (configuration is the mounted unit files, never pod env)"
fi
if grep -rn "configMapKeyRef\|secretKeyRef" k8s/ --include="*.yaml" | grep -q .; then
    grep -rn "configMapKeyRef\|secretKeyRef" k8s/ --include="*.yaml" >&2
    bad "a keyRef in a manifest (configuration is file-mounted, never injected as env)"
fi
while read -r ref; do
    [ -n "$ref" ] || continue
    case "$ref" in *secretName:\ *-unit) continue ;; esac
    bad "a Secret volume other than a unit's <unit>-unit: $ref"
done < <(grep -rhoE 'secretName: [a-z0-9-]+' k8s/ --include="*.yaml" | sort -u)

# 2b. Each chain unit's anvil start values (config/units/<chain>/anvil.env,
#     gitignored): `make anvil-env` renders them from the engine image at apply
#     time; a checkout that has none gets them here from the same loader, so the
#     overlays below build.
for d in config/units/*/; do
    grep -q '^\[chain\]' "$d/unit.toml" 2>/dev/null || continue
    [ -f "$d/anvil.env" ] && continue
    [ -f "$d/host.toml" ] || continue
    cargo run -q -p diorama-config -- export-env "$d/unit.toml" --section anvil > "$d/anvil.env.new" \
        && mv "$d/anvil.env.new" "$d/anvil.env" || { rm -f "$d/anvil.env.new"; bad "$d: no anvil start values (export-env --section anvil)"; }
done

# 3. Every overlay builds from its units' files; a missing host file fails.
#    `$tmpdir` is the one generated tree: the tracked files, the templates
#    where a host's own files are absent, and each chain unit's anvil start
#    values. Every later step that renders an overlay reads it (11, 12, 12b
#    and 14 below; without kubectl, 3 has already failed).
tmpdir=""
command -v "${KUBECTL:-kubectl}" >/dev/null 2>&1 || bad "no kubectl on PATH; the build gates cannot run"
if command -v "${KUBECTL:-kubectl}" >/dev/null 2>&1; then
    tmpdir=$(mktemp -d)
    trap 'rm -rf "$tmpdir"' EXIT
    cp -a k8s config "$tmpdir/"
    # The harness surface and the host files are the operator's: a fresh-clone
    # build uses the tracked templates (the same copies the Makefile names).
    for template in "$tmpdir"/k8s/overlays/*/harness.example.env; do
        [ -f "$template" ] || continue
        f="${template%.example.env}.env"
        [ -f "$f" ] || cp "$template" "$f"
    done
    for d in "$tmpdir"/config/units/*/; do
        [ -f "$d/host.toml" ] || cp "$d/host.example.toml" "$d/host.toml"
        if grep -q '^\[chain\]' "$d/unit.toml" && [ ! -f "$d/anvil.env" ]; then
            cargo run -q -p diorama-config -- export-env "$d/unit.toml" --section anvil > "$d/anvil.env" \
                || bad "$d: no anvil start values from the template host file"
        fi
    done
    for inst in "${instances[@]}"; do
        if "${KUBECTL:-kubectl}" kustomize "$tmpdir/k8s/overlays/$inst" > "$tmpdir/$inst.yaml" 2>"$tmpdir/$inst.err"; then
            echo "  build ok: $inst ($(grep -c '^kind:' "$tmpdir/$inst.yaml") objects)"
        else
            bad "kustomize build for $inst failed: $(head -c 200 "$tmpdir/$inst.err")"
        fi
    done
    # 7a. Storage: exactly one class object, and every claim names it.
    sc_name=$(awk '/^metadata:/{m=1;next} m && /^  name:/{print $2; exit}' k8s/base/shared/storageclass.yaml)
    [ -n "$sc_name" ] || bad "no StorageClass name in k8s/base/shared/storageclass.yaml"
    for inst in "${instances[@]}"; do
        f="$tmpdir/$inst.yaml"
        [ -s "$f" ] || continue
        classes=$(grep -c '^kind: StorageClass' "$f")
        [ "$classes" = "1" ] || bad "$inst renders $classes StorageClass objects (one class per cluster)"
        claims=$(grep -c '^  storageClassName:' "$f")
        on_class=$(grep -c "^  storageClassName: $sc_name\$" "$f")
        [ "$claims" = "$on_class" ] || bad "$inst: $((claims - on_class)) of $claims claims do not name the rendered class '$sc_name'"
    done
    # 7b. The only k3s-specific literal left is the class's own provisioner.
    while read -r hit; do
        case "$hit" in k8s/base/shared/storageclass.yaml:*provisioner:*) continue ;; esac
        bad "a k3s/local-path literal in a tracked manifest line: $hit"
    done < <(grep -rnE '^[^#]*(local-path|k3s|/var/lib/ra[n]cher)' k8s/ --include="*.yaml")
    # 7c. Every repo image is mapped in the one registry component, every
    #     mapping names an image a manifest actually uses, and no manifest
    #     tags a repo image: the tag is the apply's (`scripts/staged.sh`), so a
    #     build never writes the tree.
    while read -r hit; do
        bad "a repo image carries a tag in a tracked manifest (the tag is set at apply: make apply TAG=<commit>): $hit"
    done < <(grep -rnE 'image: localhost/[^ :]+:' k8s/base k8s/kinds --include="*.yaml")
    for ref in $(grep -rhoE 'image: localhost/[^ ]+' k8s/base k8s/kinds --include="*.yaml" | awk '{print $2}' | sed 's/:.*//' | sort -u); do
        grep -qE "^  - name: $ref\$" k8s/components/registry/kustomization.yaml \
            || bad "image $ref is used by a manifest but not mapped in k8s/components/registry/kustomization.yaml"
    done
    while read -r mapped; do
        grep -rqE "image: $mapped(:|\$)" k8s/base k8s/kinds --include="*.yaml" \
            || bad "k8s/components/registry maps $mapped but no manifest uses it"
    done < <(awk '/^  - name: /{print $3}' k8s/components/registry/kustomization.yaml)
    # 7d. The namespace is instance-parameterized: the overlay's transform
    #     names the Namespace it ships, no base pins one, and every namespaced
    #     object of the build lands in it.
    for inst in "${instances[@]}"; do
        ns=$(awk '/^metadata:/{m=1;next} m && /^  name:/{print $2; exit}' "k8s/overlays/$inst/namespace.yaml")
        transform=$(awk '/^namespace:/{print $2}' "k8s/overlays/$inst/kustomization.yaml")
        [ "$ns" = "$transform" ] \
            || bad "$inst: namespace.yaml ships '$ns' but the overlay transforms to '$transform'"
        grep -q 'components/storage' "k8s/overlays/$inst/kustomization.yaml" \
            || bad "$inst: overlay does not include the storage component (its claims would keep a second literal)"
        grep -q 'components/registry' "k8s/overlays/$inst/kustomization.yaml" \
            || bad "$inst: overlay does not include the registry component (its images would keep the local-build prefix)"
        f="$tmpdir/$inst.yaml"
        [ -s "$f" ] || continue
        stray=$(grep -E '^  namespace: ' "$f" | grep -vc "namespace: $ns\$" || true)
        [ "$stray" = "0" ] || bad "$inst: $stray rendered object(s) carry a namespace other than '$ns'"
    done
    if grep -rn '^  namespace:' k8s/base k8s/kinds --include="*.yaml" | grep -q .; then
        grep -rn '^  namespace:' k8s/base k8s/kinds --include="*.yaml" >&2
        bad "a base manifest pins a namespace (the overlay's transform is the one place)"
    fi
    # The negative: a missing host.toml must FAIL the build, never silently skip
    # the generator entry. The file is set aside and put back: the generated
    # tree stays whole for every later step that renders it.
    mv "$tmpdir/config/units/cctp/host.toml" "$tmpdir/cctp-host.toml"
    if "${KUBECTL:-kubectl}" kustomize "$tmpdir/k8s/overlays/diorama-cctp" >/dev/null 2>&1; then
        bad "the build SUCCEEDED without config/units/cctp/host.toml (a missing source file must fail loudly)"
    fi
    mv "$tmpdir/cctp-host.toml" "$tmpdir/config/units/cctp/host.toml"
fi

# 4. One shape on disk: every unit carries the same tracked files; the two chain
#    overlays carry the same files; the Makefile keeps its instance surface.
for u in "${units[@]}"; do
    for f in kustomization.yaml unit.toml host.example.toml; do
        [ -f "config/units/$u/$f" ] || bad "config/units/$u/$f missing (the units are one shape)"
    done
done
a=$(cd k8s/overlays/diorama-mainnet && ls -1 | sort)
b=$(cd k8s/overlays/diorama-venue && ls -1 | sort)
[ "$a" = "$b" ] || bad "overlays differ (only in one: $(comm -3 <(echo "$a") <(echo "$b") | tr -d ' \t' | tr '\n' ' '))"
for f in kustomization.yaml pvcs.yaml limits.yaml; do
    [ -f "k8s/base/diorama-mainnet/$f" ] && [ -f "k8s/base/diorama-venue/$f" ] || bad "base $f exists in only one chain base"
done
for tgt in up apply diff delete secrets deps build status logs smoke port-forward endpoints; do
    grep -qE "^$tgt[^:]*:" Makefile || bad "Makefile has no instance-parameterized target: $tgt"
done
# 4b. `make apply` and `make diff` compile nothing (their recipes, as `make -n`
#     prints them with every prerequisite's): an apply is files, built images
#     and the cluster. 2026-12-10: its old last step ran cargo in a fresh export
#     for 25 minutes and failed on a full disk mid-roll.
for inst in "${instances[@]}"; do
    for tgt in apply diff; do
        if make -n --no-print-directory "$tgt" INSTANCE="$inst" 2>/dev/null | grep -qE '(^|[^-[:alnum:]])cargo '; then
            bad "make $tgt INSTANCE=$inst compiles (cargo in its recipe)"
        fi
    done
done

# 5. No machine-specific literal in a tracked manifest; templates bootstrap
#    (harness) or name their remedy (host file); no live file tracked.
if grep -rn "volumeName:" k8s/ --include="*.yaml" | grep -q .; then
    bad "a tracked PVC pins a volumeName (a volume that exists on one machine only)"
fi
if grep -rnE 'image: [^ ]*:latest' k8s/ --include="*.yaml" | grep -q .; then
    bad "a tracked manifest carries a floating ':latest' tag"
fi
while read -r ref; do
    case "$ref" in
        localhost/*|'') continue ;;
        *@sha256:*) continue ;;
        *) bad "third-party image not pinned by digest: $ref" ;;
    esac
done <<< "$(grep -rhoE 'image: [^ ]+' k8s/base k8s/kinds --include="*.yaml" | awk '{print $2}' | sort -u)"
# 5b. Deployment data never enters the tree, by two laws that need no
#     repository state. Everywhere: every host-data path is matched by an
#     ignore rule. On CI's fresh checkout — which IS the tracked tree, so
#     presence means tracked — no host-data file is present, and no file names
#     a consumer. A working tree whose ignored host files are legitimate
#     cannot judge the second law, so CI judges it (ci.yml).
ignore_laws() {
    grep -qE '^config/units/\*/host\.toml$' .gitignore \
        || bad ".gitignore does not ignore config/units/*/host.toml (keyed endpoints and wallet keys)"
    grep -qF 'config/faucet.local.toml' .gitignore \
        || bad ".gitignore does not ignore config/faucet.local.toml (the host's kube-proxy base)"
    grep -qE '^k8s/overlays/\*/harness\.env$' .gitignore \
        || bad ".gitignore does not ignore k8s/overlays/*/harness.env (deployment data)"
}
ignore_laws
tracked_tree_laws() {
    local u f
    # `if`, never `[ -f ] && bad`: a law's verdict is `bad`, and its
    # function returns 0 whether a file is present or not.
    for u in "${units[@]}"; do
        if [ -f "config/units/$u/host.toml" ]; then
            bad "config/units/$u/host.toml is in the tree; it is deployment data - keyed endpoints and wallet keys never enter it"
        fi
    done
    if [ -f config/faucet.local.toml ]; then
        bad "config/faucet.local.toml is in the tree; it carries the host's kube-proxy base, not the repo's"
    fi
    for f in k8s/overlays/*/harness.env; do
        if [ -f "$f" ]; then
            bad "$f is in the tree; it is deployment data (only its .example template belongs in it)"
        fi
    done
}
if [ "${CI:-}" = "true" ]; then
    tracked_tree_laws
else
    echo "  tracked-tree laws (host data): CI's fresh checkout judges them"
fi
# 9. A consumer asks only what is served and kept (scripts/surface-check.py);
#    the epoch's call on the consumer's venue files is pinned here.
step python3 -I scripts/surface-check.py --self-test "$ROOT"
grep -qF 'surface-check.py --consumer "$DALOC_VENUES"' scripts/epoch.sh \
    || bad "epoch.sh no longer checks the consumer's venue files (scripts/surface-check.py, DIO-I99)"
[ -f config/faucet.toml ] || bad "config/faucet.toml missing (the topology owner)"
for f in config/faucet.local.example.toml; do
    [ -f "$f" ] || bad "$f missing (the tracked template is the copy source)"
done
for f in k8s/overlays/*/harness.example.env; do
    [ -f "$f" ] || continue
    grep -qF "harness.example.env" Makefile || bad "no harness bootstrap rule covers $(basename "$f")"
done

# 6 and 8. The live audit and the host-facts rule, over each unit's merged
#    layers (defaults <- unit.toml <- host.toml, else host.example.toml).
[ -f scripts/cluster-config-audit.txt ] || bad "scripts/cluster-config-audit.txt missing (the live audit is the porting gate)"
python3 -I - scripts/cluster-config-audit.txt "${units[@]}" <<'PYEOF' || bad "the live audit (scripts/cluster-config-audit.txt) exited $?"
import sys, tomllib
from pathlib import Path

audit_path, units = sys.argv[1], sys.argv[2:]
# The keys a host file may set: its endpoints, the epoch pin, the relay key.
HOST = ("endpoints.", "chain.fork_pin", "bridge.relay_key")

def load(p):
    with open(p, "rb") as f:
        return tomllib.load(f)

def merge(base, over):
    for k, v in over.items():
        if isinstance(v, dict) and isinstance(base.get(k), dict):
            merge(base[k], v)
        else:
            base[k] = v

def flat(d, p=""):
    out = {}
    for k, v in d.items():
        key = f"{p}.{k}" if p else k
        if isinstance(v, dict):
            out.update(flat(v, key))
        elif isinstance(v, list):
            # Array items are leaves, but one level of tables inside an array of tables (host
            # `[[endpoints.evm.entries]]`) still states host facts by dotted path.
            out[key] = v
            for i, item in enumerate(v):
                if isinstance(item, dict):
                    out.update(flat(item, f"{key}[{i}]"))
        else:
            out[key] = v
    return out

def lookup(merged, path):
    cur = merged
    for seg in path.split("."):
        if seg.endswith("]"):
            name, idx = seg[:-1].split("[")
            cur = cur.get(name) if isinstance(cur, dict) else None
            i = int(idx)
            cur = cur[i] if isinstance(cur, list) and i < len(cur) else None
        else:
            cur = cur.get(seg) if isinstance(cur, dict) else None
        if cur is None:
            return None
    return cur

status = 0
merged_of = {}
for unit in units:
    d = Path("config/units") / unit
    merged = load("config/defaults.toml")
    merge(merged, load(d / "unit.toml"))
    for host in [d / "host.example.toml", d / "host.toml"]:
        if not host.exists():
            continue
        foreign = [k for k in flat(load(host)) if not k.startswith(HOST)]
        for key in foreign:
            print(f"FAIL: {host}: '{key}' is not a host fact (endpoints, chain.fork_pin, bridge.relay_key); a product fact belongs in {d / 'unit.toml'}", file=sys.stderr)
            status = 1
    live = d / "host.toml"
    merge(merged, load(live if live.exists() else d / "host.example.toml"))
    merged_of[unit] = merged
    state, journal = lookup(merged, "engine.state_dir"), lookup(merged, "engine.journal.dir")
    if state and journal and not (str(journal) == str(state).rstrip("/") or str(journal).startswith(str(state).rstrip("/") + "/")):
        print(f"FAIL: {unit} engine.journal.dir={journal} is outside engine.state_dir={state} (the journal is a ring on the state PVC)", file=sys.stderr)
        status = 1

for line in open(audit_path):
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    unit, key, cls = (part.strip() for part in line.split("|"))
    if unit not in merged_of:
        print(f"FAIL: {audit_path}: unit '{unit}' has no config/units/{unit}", file=sys.stderr)
        status = 1
        continue
    present = lookup(merged_of[unit], key) is not None
    if cls == "live-read" and not present:
        print(f"FAIL: {unit} lost a live-read key: {key} (a fresh clone loses a live fact)", file=sys.stderr)
        status = 1
    elif cls == "live-dead" and present:
        print(f"FAIL: {unit} grew a live-dead key back: {key} (the audit cut it: no reader)", file=sys.stderr)
        status = 1
    elif cls not in ("live-read", "live-dead", "host-fact"):
        print(f"FAIL: {audit_path}: unknown class '{cls}' for {unit}/{key}", file=sys.stderr)
        status = 1
sys.exit(status)
PYEOF

# The image's dependency layer copies each workspace member's manifest by name (Dockerfile): a member it does
# not name fails the image build only when an image is built (measured 2026-12-05: crates/lighter and
# crates/market). Every member is named in both its COPY and its stub loop.
for member in crates/* bins/*; do
  grep -qxF "COPY $member/Cargo.toml $member/" Dockerfile || bad "Dockerfile does not copy $member/Cargo.toml"
  grep -E '^RUN for d in|^    && for d in' Dockerfile | grep -qw "$member" || bad "Dockerfile does not stub $member"
done

# 9. No consumer named anywhere in the tracked tree. The name is
#    a pattern, so this file does not name it either; the check runs in
#    `tracked_tree_laws` above, where a fresh CI checkout is the tracked tree.

# 10. No concrete chain or venue named in code outside its adapter.
step python3 -I scripts/code-names.py "$ROOT"

# 11. Each anvil's memory watch, as rendered: over its unit's share it stops
#     anvil cleanly (the dump is written first); under it, the pod's SIGTERM
#     still reaches anvil.
step bash scripts/anvil-watch-test.sh "${tmpdir:-$ROOT}"

# 12. Each anvil's boot check: a dump still being written is waited for, a
#     complete one boots, a torn one is parked and refused, one older than its
#     run's serving marker (the run ended undumped) is refused.
step bash scripts/anvil-boot-test.sh "${tmpdir:-$ROOT}"

# 12b. HyperEVM's anvil as rendered: its block gas limit is the chain's own,
#      read at the pin (the big blocks'), kept through an unreadable source;
#      `safe` and `finalized` are its head.
step bash scripts/anvil-chain-test.sh "${tmpdir:-$ROOT}"

# 13. The release's ramp: equal geometric steps from a held price back to its
#     source, the last one the source (price-reset's walk back).
step bash scripts/price-ramp-test.sh

# 13a. A recovery's epoch deploys, never compiles: with NO_BUILD=1 every local
#      image at TAG must be in k3s, else it stops naming the missing one (F33).
step bash scripts/images-ready-test.sh

# 13b. The path verb: every tracked path keeps its real fall's shape in steps
#      under its cap, and a step writes only its file's feeds, then waits for
#      chain 1's next block, then moves the venues.
step bash scripts/price-path-test.sh

# 13c. The census (RC1 row 9): no tracked text names a private deployment or a
#      machine path (the shared patterns, verbatim), and the census itself
#      catches every form it names.
step bash scripts/loud-test.sh
# 9c. The gates' Foundry is the mirror's: CI installs the version the anvil
#     images pin (scripts/foundry-version.sh), so the anvil tests run, never skip.
step bash scripts/foundry-version.sh --check
# 9d. `make build` on a fresh clone (no target/) makes its own output
#     directory (dry tools; nothing is built).
step bash scripts/build-output-test.sh
step bash scripts/census-test.sh
step bash scripts/census.sh

# 14. One kind, one shape: the chain units render one engine and fork-source
#     (k8s/kinds/chain), the startup budget covers every boot wait, every
#     chain's Service publishes its fork, every process keeps the probes'
#     convention.
#     It renders the generated tree of 3, never the checkout: on a fresh
#     clone the checkout has no anvil.env or host file, so no overlay builds
#     there. Decided: one tree that every rendering step reads. Rejected: the
#     check generating its own (a second copy of 3's rules, which drifts).
#     Wrong if a step must judge the operator's own files as they are; that
#     step reads "$ROOT", named as such.
step python3 -I scripts/kinds-check.py "${tmpdir:-$ROOT}"

[ "$fail" -eq 0 ] && echo "config lint clean: no \${VAR} in any TOML, no config env/Secret in the manifests, every unit builds and fails loudly without its host file, host files carry host facts only, no machine literals, the live audit gates the merged shape, every consumed route served, no chain or venue named outside its adapter, the anvils' memory watch, boot check and flags hold, apply compiles nothing, the release ramps, every kind one shape"
exit "$fail"
