# Runbook: one pod per venue (the venue split, Phase B)

Rolls the live mirror from the `e7276ff` layout (`venue-sim` serving Hyperliquid and Lighter in one pod) to
this branch's: `hyperliquid` in `diorama-venue` beside HyperEVM, `lighter` in `diorama-mainnet` beside
Ethereum, `pool-keeper` its own pod, one chain-engine image for both chains, every unit's files mounted as
`<unit>-unit`. The whole layout rolls together: the units' config model and the chain engine changed with it.
Nothing here runs while a scenario suite is using the mirror. `$V`, `$T` and `$C` are `diorama-venue`,
`diorama-mainnet` and `diorama-cctp`.

What restarts: in all three namespaces, every pod whose template changed (both chains' anvil, engine and
fork-source; cctp-bridge). The pins do not change: `anvil-env` writes the units' pins (`FORK_PIN` 26534106 on
chain 1, 52722956 on chain 999, checked against the live pods), and each anvil restores its state file.

**Restart an anvil only through its Deployment** (`kubectl -n <ns> rollout restart deploy/anvil-t`):
its strategy is Recreate, so the old pod finishes its state dump and exits before the new one starts. Never
delete the pod: the ReplicaSet starts the replacement at once on the same volume, and its boot check reads
the dump while the old pod is still writing it (2026-12-07: a complete dump was judged torn and set aside
as `.corrupt-…`, recovered by hand).

**Memory:** every pod names its limit and each namespace has a `memory-ceiling` quota (`k8s/base/*/limits.yaml`:
12Gi, 8Gi, 1Gi); the rendered totals leave room for one Recreate's new pod and a claim-copy helper.

## 0. Before

```sh
git -C <roll worktree> log -1 --oneline                  # the branch tip being rolled
for u in ethereum hyperevm hyperliquid lighter pools cctp; do  # host files are gitignored: copy them over
  cp <main checkout>/config/units/$u/host.toml <roll worktree>/config/units/$u/host.toml; done
make config-check                                        # 6 units ok
B=backup-$(date -u +%m%dT%H%M); mkdir -p $B
for ns in $V $T $C; do kubectl -n $ns get deploy,svc,pvc,secret -o yaml > $B/$ns.yaml; done
PV=$(kubectl -n $V get pvc venue-sim-state -o jsonpath='{.spec.volumeName}'); echo $PV   # pvc-a17c2422-…
ALPINE=$(grep -rhoE 'docker.io/library/alpine:[^ ]+' k8s/base --include='*.yaml' | head -1)
state_pod() { # state_pod <namespace> <claim> <pod>: a shell on the claim at /state
  kubectl -n "$1" apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata: { name: $3 }
spec:
  restartPolicy: Never
  containers: [{ name: c, image: $ALPINE, command: [sleep, "3600"], volumeMounts: [{ name: s, mountPath: /state }] }]
  volumes: [{ name: s, persistentVolumeClaim: { claimName: $2 } }]
EOF
  kubectl -n "$1" wait --for=condition=Ready "pod/$3" --timeout=180s; }
# the reads compared after the roll (any Hyperliquid account the sim holds; Lighter's LLP always exists)
kubectl -n $V exec deploy/venue-sim -- curl -s localhost:8090/info -H 'content-type: application/json' \
  -d '{"type":"clearinghouseState","user":"<address>"}' > $B/hl-balance.json
kubectl -n $V exec deploy/venue-sim -- curl -s 'localhost:8092/api/v1/account?by=index&value=281474976710654' > $B/lighter-balance.json
# a dump set aside as `.corrupt-…` stays until its anvil is verified at its head; then it goes
kubectl -n $T exec deploy/anvil-t -c anvil -- ls -la /state
```

## 1. Images

```sh
make build INSTANCE=diorama-venue && make build INSTANCE=diorama-mainnet && make build INSTANCE=diorama-cctp
git status --short k8s                                   # the manifests now name the built tag: commit that edit
```

## 2. Stop venue-sim, keep its files

```sh
kubectl -n $V scale deploy/venue-sim --replicas=0 && kubectl -n $V wait --for=delete pod -l app.kubernetes.io/name=venue-sim --timeout=120s
state_pod $V venue-sim-state state-copy
kubectl -n $V exec state-copy -- tar cf - -C /state . > $B/venue-sim-state.tar         # the whole volume
kubectl -n $V exec state-copy -- tar cf - -C /state lighter.json lighter-sim.json lighter-feed.json > $B/lighter.tar
kubectl -n $V delete pod state-copy
```

## 3. Hand the volume to Hyperliquid, give Lighter its files

```sh
# From here until the consumer's URLs change (after step 4), its readers cannot reach either venue.
kubectl -n $V delete deploy/venue-sim svc/venue-sim svc/venue-sim-nodeport   # frees NodePort 31090
kubectl -n $V delete pvc venue-sim-state                                      # the PV is Retain: it stays
kubectl patch pv $PV --type json -p '[{"op":"replace","path":"/spec/claimRef","value":{"namespace":"diorama-venue","name":"hyperliquid-state"}}]'
kubectl kustomize k8s/overlays/diorama-mainnet \
  | awk 'BEGIN{RS="---\n"; ORS=""} /kind: PersistentVolumeClaim\n/ && /name: lighter-state\n/ {print "---\n" $0}' \
  | kubectl -n $T apply -f -
state_pod $T lighter-state state-load
kubectl -n $T exec -i state-load -- tar xf - -C /state < $B/lighter.tar
kubectl -n $T exec state-load -- sh -c 'chmod 0666 /state/lighter*.json && ls -la /state'
kubectl -n $T delete pod state-load
```

## 4. Apply

```sh
make apply INSTANCE=diorama-mainnet && make apply INSTANCE=diorama-venue && make apply INSTANCE=diorama-cctp
kubectl -n $V get pvc hyperliquid-state -o jsonpath='{.spec.volumeName}'     # = $PV
for d in anvil-t engine fork-source lighter; do kubectl -n $T rollout status deploy/$d --timeout=20m; done
for d in anvil-v engine fork-source hyperliquid pool-keeper; do kubectl -n $V rollout status deploy/$d --timeout=20m; done
kubectl -n $C rollout status deploy/cctp-bridge
```

Then the consumer's in-cluster configuration takes the new names (Hyperliquid
`http://hyperliquid.diorama-venue.svc.cluster.local:8090/info`, Lighter
`http://lighter.diorama-mainnet.svc.cluster.local:8090`) and its processes roll: its owner does that.

## 5. Verify

| what | command | expect |
|---|---|---|
| probes | `kubectl -n $V exec deploy/hyperliquid -- curl -s localhost:8091/healthz localhost:8091/readyz`; the same in `$T` for `lighter` | `ok` `ready` |
| Lighter's root | `make port-forward INSTANCE=diorama-mainnet` then `curl -s 127.0.0.1:31092/` | `{"status":200,"network_id":1,"timestamp":…}` |
| Hyperliquid's API | `curl -s <node>:31090/info -d '{"type":"meta"}'`; `make port-forward INSTANCE=diorama-venue`, `curl -s 127.0.0.1:31091/control/scenarios` | the universe; the scenario record |
| balances | the two reads of step 0, against `hyperliquid` (8090) and `lighter` (8090) | equal to `$B/hl-balance.json`, `$B/lighter-balance.json` |
| chains | `make status INSTANCE=diorama-mainnet`, `INSTANCE=diorama-venue`; each anvil's log line `pin=… chain-id=…` | the pins and ids above; the engines following |
| pools | `kubectl -n $V exec deploy/pool-keeper -- curl -s localhost:8097/control/arbitrage \| jq -r '.pools[] \| "\(.asset) \(.state)"'` | `inside` (or `outside` for one pass) |
| one service per pod | `kubectl get pods -n $V -n $T` | one container each |

## 6. Roll back

The old images stay in k3s (`diorama-venue-sim:595b613`, `diorama-venue-engine:595b613`,
`diorama-mainnet-engine:776d8ca`, `diorama-cctp-bridge:3bd2cde`); a worktree at `595b613` (branch
`fix/lighter-status`) with its old host files (`specialization.toml`, backed up beside this branch's migration)
re-applies them.

```sh
# Lighter's files as they are now, back onto the old volume (they carry every deposit since the roll)
kubectl -n $T scale deploy/lighter --replicas=0
state_pod $T lighter-state state-copy && kubectl -n $T exec state-copy -- tar cf - -C /state . > $B/lighter-after.tar
kubectl -n $T delete pod state-copy
kubectl -n $V delete deploy/hyperliquid deploy/pool-keeper svc/hyperliquid svc/hyperliquid-nodeport svc/pool-keeper
kubectl -n $T delete deploy/lighter svc/lighter
kubectl -n $V delete pvc hyperliquid-state
kubectl patch pv $PV --type json -p '[{"op":"replace","path":"/spec/claimRef","value":{"namespace":"diorama-venue","name":"venue-sim-state"}}]'
cd <595b613 worktree> && make apply INSTANCE=diorama-mainnet && make apply INSTANCE=diorama-venue && make apply INSTANCE=diorama-cctp
kubectl -n $V exec -i deploy/venue-sim -- tar xf - -C /state < $B/lighter-after.tar && kubectl -n $V rollout restart deploy/venue-sim
```

The consumer's URLs go back to `venue-sim.diorama-venue…:8090` / `:8092`. The `lighter-state` claim and its
volume stay (Retain) until deleted by hand.
