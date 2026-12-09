#!/usr/bin/env python3
"""One kind, one shape: the units of a kind render the same objects, and every
process keeps the probes' convention.

Renders every instance overlay (`kubectl kustomize`, the files as they are
here) and refuses:

  * two chain units whose engine or fork-source differ in anything but their
    names, namespace and unit Secret (`k8s/kinds/chain` is the one template;
    a per-chain value belongs in the unit file, or in the anvil's flags);
  * an engine startup budget (failureThreshold x periodSeconds) shorter than
    any chain unit's `[engine] boot_timeout_secs` plus five minutes;
  * a chain's anvil with other than one Service, or one that drops the fork
    while it is not Ready (`publishNotReadyAddresses`: every chain alike);
  * two venue units whose Deployment differs in anything but names, a venue
    without exactly one NodePort Service publishing its API (8090) alone on a
    fixed node port, or a venue whose API and control (8090, 8091) the
    tracked harness does not both forward (`k8s/kinds/venue` is the one
    template);
  * a process of ours (a `localhost/diorama-*` image) without a startup,
    readiness and liveness probe, or probing a path outside /livez, /healthz,
    /readyz.

Usage: scripts/kinds-check.py [repo root]. Exit 1 with one line per fault.
"""
import copy
import os
import subprocess
import sys
import tomllib

import yaml

ROOT = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KUBECTL = os.environ.get("KUBECTL", "kubectl")
SLACK_SECS = 300
PATHS = {"/livez", "/healthz", "/readyz"}
faults = []


def render(instance):
    out = subprocess.run([KUBECTL, "kustomize", os.path.join(ROOT, "k8s/overlays", instance)],
                         capture_output=True, text=True, check=False)
    if out.returncode != 0:
        faults.append(f"{instance}: the overlay does not build: {out.stderr.strip()[:200]}")
        return []
    return [d for d in yaml.safe_load_all(out.stdout) if d]


def units(kind):
    found = []
    for name in sorted(os.listdir(os.path.join(ROOT, "config/units"))):
        path = os.path.join(ROOT, "config/units", name, "unit.toml")
        if os.path.isfile(path):
            with open(path, "rb") as f:
                unit = tomllib.load(f)
            if unit.get("unit", {}).get("kind") == kind:
                found.append((name, unit))
    return found


def normal(obj, unit):
    """The object without what a unit names: its namespace, its part-of label,
    its unit Secret."""
    obj = copy.deepcopy(obj)
    obj["metadata"].pop("namespace", None)
    for meta in (obj["metadata"], obj.get("spec", {}).get("template", {}).get("metadata", {})):
        meta.get("labels", {}).pop("app.kubernetes.io/part-of", None)
    for vol in obj.get("spec", {}).get("template", {}).get("spec", {}).get("volumes", []):
        if "secret" in vol and vol["secret"]["secretName"].startswith(f"{unit}-unit"):
            vol["secret"]["secretName"] = "<unit>"
    return obj


def check_chains(rendered):
    chains = units("chain")
    shapes = {}
    for name, unit in chains:
        docs = rendered.get(unit["unit"]["namespace"], [])
        for workload in ("engine", "fork-source"):
            found = [d for d in docs if d["kind"] == "Deployment" and d["metadata"]["name"] == workload]
            if len(found) != 1:
                faults.append(f"chain {name}: {len(found)} {workload} Deployments (the chain kind has one)")
                continue
            shapes.setdefault(workload, []).append((name, normal(found[0], name)))
        boot = unit.get("engine", {}).get("boot_timeout_secs")
        if boot is None:
            faults.append(f"chain {name}: no [engine] boot_timeout_secs (the startup budget is held to it)")
            continue
        for d in docs:
            if d["kind"] == "Deployment" and d["metadata"]["name"] == "engine":
                probe = d["spec"]["template"]["spec"]["containers"][0].get("startupProbe", {})
                budget = probe.get("failureThreshold", 3) * probe.get("periodSeconds", 10)
                if budget < boot + SLACK_SECS:
                    faults.append(f"chain {name}: the engine's startup budget {budget} s is under its boot wait "
                                  f"{boot} s plus {SLACK_SECS} s")
        anvils = [d for d in docs if d["kind"] == "Deployment" and d["metadata"]["name"].startswith("anvil")]
        for anvil in anvils:
            label = anvil["spec"]["selector"]["matchLabels"]
            services = [d for d in docs if d["kind"] == "Service" and d["spec"].get("selector") == label]
            if len(services) != 1:
                faults.append(f"chain {name}: {len(services)} Services for {anvil['metadata']['name']} (one per chain)")
            for svc in services:
                if not svc["spec"].get("publishNotReadyAddresses"):
                    faults.append(f"chain {name}: Service {svc['metadata']['name']} drops the fork while it is not "
                                  "Ready (every chain's Service publishes it)")
    for workload, rows in shapes.items():
        first_name, first = rows[0]
        for other_name, other in rows[1:]:
            if other != first:
                faults.append(f"chain kind: {workload} of {other_name} differs from {first_name}'s beyond names "
                              "(one template, k8s/kinds/chain)")


def harness_forwards(namespace):
    """The tracked harness's forwards for a namespace: service -> its remote
    ports."""
    path = os.path.join(ROOT, "k8s/overlays", namespace, "harness.example.env")
    forwards = {}
    if os.path.isfile(path):
        with open(path, encoding="utf-8") as f:
            for line in f:
                if line.startswith("FORWARD_") and "=" in line:
                    var, spec = line.strip().split("=", 1)
                    service = var[len("FORWARD_"):].lower().replace("_", "-")
                    forwards[service] = sorted(int(pair.split(":")[1]) for pair in spec.split())
    return forwards


def check_venues(rendered):
    """Every venue alike: one Deployment shape, its API (and only its API) on a
    fixed node port, its API and control forwarded to the host."""
    venues = units("venue")
    shapes = []
    for name, unit in venues:
        namespace = unit["unit"]["namespace"]
        docs = rendered.get(namespace, [])
        selector = {"app.kubernetes.io/name": name}
        deploys = [d for d in docs if d["kind"] == "Deployment" and d["metadata"]["name"] == name]
        if len(deploys) != 1:
            faults.append(f"venue {name}: {len(deploys)} Deployments named after it (the venue kind has one)")
            continue
        shape = normal(deploys[0], name)
        shape["metadata"]["name"] = "<venue>"
        for meta in (shape["metadata"], shape["spec"]["template"]["metadata"]):
            meta["labels"]["app.kubernetes.io/name"] = "<venue>"
        shape["spec"]["selector"]["matchLabels"]["app.kubernetes.io/name"] = "<venue>"
        for vol in shape["spec"]["template"]["spec"]["volumes"]:
            if "persistentVolumeClaim" in vol:
                vol["persistentVolumeClaim"]["claimName"] = "<venue>-state"
        shapes.append((name, shape))
        nodeports = [d for d in docs if d["kind"] == "Service" and d["spec"].get("type") == "NodePort"
                     and d["spec"].get("selector") == selector]
        if len(nodeports) != 1:
            faults.append(f"venue {name}: {len(nodeports)} NodePort Services (every venue publishes its API on one)")
        for svc in nodeports:
            ports = svc["spec"]["ports"]
            if [p.get("targetPort") for p in ports] != [8090] or not ports[0].get("nodePort"):
                faults.append(f"venue {name}: {svc['metadata']['name']} must publish the API (8090) alone, on a "
                              f"fixed node port: {ports}")
        forwarded = harness_forwards(namespace).get(name)
        if forwarded != [8090, 8091]:
            faults.append(f"venue {name}: the harness forwards {forwarded} of it, not its API and control "
                          "(8090, 8091)")
    for other_name, other in shapes[1:]:
        if other != shapes[0][1]:
            faults.append(f"venue kind: {other_name} differs from {shapes[0][0]} beyond names (one template, "
                          "k8s/kinds/venue)")
    return len(venues)


def check_probes(rendered):
    for namespace, docs in rendered.items():
        for d in docs:
            if d["kind"] != "Deployment":
                continue
            for c in d["spec"]["template"]["spec"]["containers"]:
                if not c["image"].startswith("localhost/diorama-"):
                    continue
                where = f"{namespace}/{d['metadata']['name']}/{c['name']}"
                for kind in ("startupProbe", "readinessProbe", "livenessProbe"):
                    probe = c.get(kind)
                    if probe is None:
                        faults.append(f"{where}: no {kind}")
                    elif "httpGet" in probe and probe["httpGet"]["path"] not in PATHS:
                        faults.append(f"{where}: {kind} probes {probe['httpGet']['path']} "
                                      f"(the convention: {', '.join(sorted(PATHS))})")


# Every process of Diorama's own logs its crates at debug and their dependencies at info; a chain's anvil keeps
# its own level (at debug a chain floods its log: one line per RPC method).
LOGS = "info,diorama=debug"
ANVIL_LOGS = {None, "warn"}


def check_logs(rendered):
    count = 0
    for namespace, docs in rendered.items():
        for d in docs:
            if d["kind"] != "Deployment":
                continue
            for c in d["spec"]["template"]["spec"]["containers"]:
                if not c["image"].startswith("localhost/diorama-"):
                    continue
                where = f"{namespace}/{d['metadata']['name']}/{c['name']}"
                level = next((e.get("value") for e in c.get("env", []) if e["name"] == "RUST_LOG"), None)
                if c["name"] == "anvil-env":
                    if level not in ANVIL_LOGS:
                        faults.append(f"{where}: an anvil logs at RUST_LOG={level} (it keeps its own level)")
                elif level != LOGS:
                    faults.append(f"{where}: RUST_LOG={level}, not {LOGS}")
                else:
                    count += 1
    return count


def main():
    instances = sorted(os.listdir(os.path.join(ROOT, "k8s/overlays")))
    rendered = {}
    for instance in instances:
        for d in render(instance):
            rendered.setdefault(d["metadata"].get("namespace", instance), []).append(d)
    check_chains(rendered)
    venues = check_venues(rendered)
    check_probes(rendered)
    logs = check_logs(rendered)
    for fault in faults:
        print(f"kinds: {fault}", file=sys.stderr)
    if faults:
        return 1
    print(f"kinds: {len(units('chain'))} chain units one shape, their startup budget covers each boot wait, "
          f"every chain's Service publishes its fork, {venues} venue units one shape and one exposure, "
          f"every process keeps the probes' convention, {logs} processes log Diorama's crates at debug, the anvils "
          "their own level")
    return 0


if __name__ == "__main__":
    sys.exit(main())
