# Diorama

Two blockchain **mirrors** on one Kubernetes cluster, the shared crates they
run on, and the CCTP bridge between them:

- **diorama-mainnet** — an Ethereum mirror: reth + a local Lighthouse, a
  fork-mode anvil (`anvil-t`), and the engine that follows the chain;
- **diorama-venue** — a HyperEVM mirror: a fork-mode anvil (`anvil-v`), the
  venue engine (follow + bridge + shadow registry), the venues - one pod per
  venue (`hyperliquid`, `lighter`), each the market/account plane the test
  harness drives - and the pool keeper;
- **diorama-cctp** — the standalone bridge that relays burns between the two
  mirrors.

What a consumer may rely on, and every place the mirror differs from the real
chains, venues and bridge: `docs/INTEGRATION.md`, "What a consumer may rely on".

Configuration is a set of units (`config/units/<unit>`: `ethereum`,
`hyperevm`, `venues`, `cctp`), each of one kind (a chain, the venues, a
bridge) and loaded from three files: `config/defaults.toml`, its tracked
`unit.toml`, and this host's gitignored `host.toml` (endpoints, keys, the
epoch pin). Every key has one home, every unit of a kind has one shape, and
everything tracked boots unchanged on another machine, with two cluster facts
named in one file each (the StorageClass and the image registry — see
"Porting to another host"). A second deployment on another host is a clone
plus its host files; **moving this stack**, data and all, is the runbook under
"Moving the stack to another cluster".

## Boot a stack (from a fresh clone)

The daily commands are `just` (each takes the instance); the Makefile is the
engine and names every target. `TAG` names the commit an image is built from —
build from a tree clean at it; no command reads git.

```sh
just up diorama-venue <tag>     # the venue mirror (engine, anvil-v, one pod per venue, pool-keeper)
just up diorama-mainnet <tag>   # the Ethereum mirror (reth, lighthouse, anvil-t, engine)
just up diorama-cctp <tag>      # the bridge (its relay key goes in config/units/cctp/host.toml first)
just apply diorama-venue <tag>  # what the manifests hold, images at <tag>, applied (compiles nothing)
just diff diorama-venue <tag>   # what `just apply` would change
just check-pins diorama-venue   # every image pinned by tag+digest and present
```

`just up` requires exactly one deployment input per unit — its host file
(it names the remedy if it is missing: copy the tracked `host.example.toml`,
state this host's values) — then images (`build`: the repo's binaries are built fresh, the
pinned third-party set imported) → secrets (the reth↔lighthouse JWT) → chain
state (`snapshot`: the venue re-forks from its source; the mainnet's reth
downloads its snapshot — the one step measured in hours, resumable) →
`apply`. Prerequisites:

- a single-node **k3s** cluster reachable by `kubectl`
  (`KUBECTL`, `CTR`, `SUDO`, `RUNTIME`, `K3S_STORAGE` in the `Makefile`
  override the plumbing if your box differs — they default to
  `kubectl`, `sudo k3s ctr`, `podman`, `/var/lib/rancher/k3s/storage`);
- `podman` (or `docker`) and a Rust toolchain for `cargo`-based gates.

Then watch it come up:

```sh
just status diorama-venue   # pods, PVCs, engine status
just logs diorama-venue     # the instance's logs judged (warnings, errors, restarts, pace)
just smoke diorama-venue    # the venue's end-to-end smoke test
```

## Reach the stack from the host

The services are ClusterIP by design (one exception: each venue's API, a
NodePort from the `venue` kind's template: Hyperliquid's 31090, Lighter's
31092, below): the anvil cheatcode set and the `/admin`+`/control` APIs
must never bind a host interface (a NodePort exposes them to the LAN). The host
uses loopback port-forwards, and the harness's env is derived, never
hand-written:

```sh
just forward diorama-venue &   # the forwards chosen in harness.env
just endpoints diorama-venue   # CHAIN_999_* / VENUE_<NAME>_API_URL / VENUE_<NAME>_CONTROL_URL (in-cluster DNS)
just endpoints diorama-mainnet # CHAIN_1_*
```

`just endpoints` renders `diorama-config export-env --section client` for each
of the overlay's units: a chain's `CHAIN_<id>_*` keys from its `[chains]` row,
each venue's API by its row's name, the bridge's Iris base. The loopback ports live in `harness.env`
(see "Deployment data"); a port collision on another machine is a harness
edit, not a manifest one.

### Place orders in the simulated venue (testers)

The `hyperliquid` venue is the trading surface. The `hyperliquid-nodeport` Service
publishes its **API** (`/info`, `/exchange`, `/ws`) on node port
**31090**, so a tester does not need a port-forward. From another machine the
same API is published on the tailnet Funnel:

```sh
# this host (NodePort)
export VENUE_INFO_URL=http://<node-ip>:31090
# another machine on the tailnet
export VENUE_INFO_URL=https://venue.<tailnet>.ts.net
```

Lighter's API is published the same way (`lighter-nodeport`, node port
**31092**, the template every venue shares); only Hyperliquid's is on the
Funnel.

Orders are signed Hyperliquid actions posted to `$VENUE_INFO_URL/exchange`:
the account is the one the signature names (its own key, or an API wallet
it approved), as on the venue. A deployment that sets
`verify_signatures = false` in the venue unit's `[venue]` also takes the keyless
envelope below, `user` named and nothing verified; nothing a real client
does may depend on it. Spot is served symmetrically: `spotMeta` /
`spotMetaAndAssetCtxs` / `l2Book` for a pair name, `allMids` carries `@N` and
`PURR/USDC`, and a spot order's asset id is `10000 + pair.index` (for example
`PURR/USDC` = `10000`, `@142` = `10142`). Spot fills settle tokens in
`spotClearinghouseState` — no funding, no leverage.

The in-cluster name (`http://hyperliquid.diorama-venue.svc.cluster.local:8090`)
and a loopback forward (`kubectl -n diorama-venue port-forward svc/hyperliquid
18100:8090`) still work.

```sh
# the market list (the asset index `a` in an order comes from here)
curl -s -X POST localhost:18100/info -d '{"type":"meta"}'

# the account the venue credits: the margin agent's EVM address, spot USDC
curl -s -X POST localhost:18100/info \
  -d '{"type":"spotClearinghouseState","user":"0x<margin-agent>"}'

# a market order (IOC) in the venue's own exchange envelope
curl -s -X POST localhost:18100/exchange -d '{
  "action":{"type":"order","orders":[
    {"a":<asset-index>,"b":true,"p":"<limit-price>","s":"<size>","r":false,
     "t":{"limit":{"tif":"Ioc"}}}]},
  "user":"0x<margin-agent>","nonce":<unix-ms>
}'
```

- **The acting account is the signer's** (an API wallet acts for the account
  that approved it); the order book, fills, fees and funding all land on that
  account. The keyless envelope above (`user` named, no signature) is
  accepted only where `verify_signatures = false`; with signatures verified
  (the default) it is the venue's 422. `nonce` is milliseconds and is
  consumed per signer, so a retry needs a fresh nonce.
- **`clearinghouseState` is the perp view**; the USDC a unified book deposited
  is spot — read `spotClearinghouseState` for it.
- **Every HIP-3 dex is orderable.** An order's `a` resolves in the venue's own
  namespace: `a < 10000` is the default dex's universe index and
  `a >= 100000` is `100000 + perpDexIndex * 10000 + indexInThatDexUniverse`,
  with `perpDexIndex` the position in the upstream `perpDexs` list (`[0]` is
  `null`, so `xyz` is `1` → `110000` is `xyz` universe index 0). `meta?dex=xyz`
  returns that dex's universe. Every dex the upstream `perpDexs` names is
  served and followed alike, configured or not: every live coin's context
  streams on the socket, every builder dex's `allMids` is read every poll
  (the venue's own answer for that dex, `xyz:COIN` keys; the default dex's
  carries none), and the registry, each dex's meta and contexts and each
  dex's cap list are read in a rotation of two heavy reads a poll (each at
  most about 90 s old at 8 s polls), a dex whose context stream went silent
  first. At the unit's 8 s cadence that is 450 of the 600 weight a minute
  the follower reserves.
  Modeled per dex: one clearinghouse per (user, dex) in the dex's own
  collateral token, with its own funding stamp and its own liquidation;
  `sendAsset` between the spot wallet and a dex (the token must be the dex's
  collateral); the deployer's fee scale and growth mode; the margin mode
  (`strictIsolated`, `noCross`, `onlyIsolated`) and the dex's margin tables;
  the venue's at-cap list (an order that would increase open interest on a
  listed coin is refused in the venue's words); a delisted coin's settlement
  at the served oracle. Relayed in `perpDexs` and not applied: the funding
  multiplier, clamp and interest rate (the venue's published rate is taken as
  final) and the numeric open-interest caps. Not modeled: a deployer's halt
  and resume, a settlement at any price but the served oracle, and a perp
  dex's `sendAsset` to a system address (refused).
- The simulator models `order`, `cancel`, `cancelByCloid`, `modify`,
  `batchModify`, `updateLeverage`, `updateIsolatedMargin`, `scheduleCancel`
  and `noop`. An unmodeled tag is refused by name in the venue's own error
  envelope (HTTP 200, the shape their clients parse); TP/SL orders must be
  reduce-only.

## Deployment data (the files that are never committed)

| file | what it carries |
| --- | --- |
| `config/units/<unit>/host.toml` | this host's facts for one unit, mounted at `/etc/mirror` beside `unit.toml`: its endpoint groups (keyed ones included), the epoch pin, the relay key — and nothing a unit or the defaults already set |
| `k8s/overlays/<instance>/harness.env` | the host harness surface: the loopback port-forwards (no pod reads it; `just forward` bootstraps it from the template) |

A host file carries no `${VAR}` references — env indirection would make it
specific to one cluster's wiring — and it is gitignored, which is what makes
it a safe home for credentials (a keyed ZAN URL, the bridge's relay wallet):
the values never enter git. The pods read it as a file (the unit's Secret,
generated from the two files). `make secrets` generates only the
reth↔lighthouse JWT.

## The config layering

`config/defaults.toml` → `config/units/<unit>/unit.toml` → `host.toml` (tables
merge, arrays replace, unknown keys are errors at every level, and a key set in
two of the three files is refused). `defaults.toml` carries each kind's shared
values — the service ports, the journal's home, the endpoint-pool policy and
cadences — and the `[chains]` table every unit reaches a chain through (its
real id, the id its fork answers on the wire, its fork's and its engine's
in-cluster addresses). `unit.toml` is the unit's specialization: a chain's
follow and fork choices, watch-list, fixtures, feeds and probes; each venue's
row (`protocol`, `gateway` chain, upstream, markets, its protocol's
`adapter` parameters); the bridge's chains and lanes. Every unit of a kind
carries the same keys (`diorama-config shape`): the two chains differ in
values, never in keys or sections. Validate without a cluster:

```sh
make config-check      # the merged shape, without a cluster
just config-lint       # the structural gates over the tracked tree
```

`scripts/config-lint.sh` also gates the model: no `${VAR}` reference in any
TOML layer, no config env or Secret in the manifests (configuration is the
mounted files; the only Secrets are the generated `reth-jwt` and each unit's
own), every overlay builds and fails loudly when a unit's host file is absent,
a host file carries host facts only, no machine literal survives in a tracked
manifest, the audit (`scripts/cluster-config-audit.txt`) records every key the
live pods resolve, the two facts a move changes are single-valued, and no code
names a concrete chain or venue outside the adapter that speaks its wire
(`scripts/code-names.py`, its allow file shrinking as the restructure lands).

## Porting to another host (a new deployment)

```sh
git clone <this repo> && cd Diorama
for u in config/units/*/; do cp "$u/host.example.toml" "$u/host.toml"; done
# state this host's values in each host.toml, then:
just up diorama-venue <tag>
```

The values a porting operator replaces are all in the host files (each
documented in its template):

- `endpoints.*` — each unit's sources: the chains' read pools and fork sources
  (`[endpoints.evm]`, `[endpoints.fork]`), the venues' market planes (keyed URLs
  go straight into the file; it is gitignored);
- `chain.fork_pin` — **the epoch's identity, written by `make epoch`.** The
  template leaves it commented out: a pin is only valid while it is final on
  the source and inside the source's state window (past that, every unwritten
  read fails with `pruned history unavailable`) and inside the engine's replay
  bound (10 064 blocks; past that the engine pauses for good). A host starts
  its epoch with `make epoch TAG=<commit> T_PIN=<a finalized source block>`.
  **Measured 2026-11-19:** the pin was 12 045 blocks old — 1 981 past the
  10 064-block window; the applier stalled and the mirror head fell five hours
  behind wall time. A pin outside the state window needs a re-pin plus the full
  protocol redeploy, not a public archive on the read path;
- the bridge's `relay_key` (rotated per `docs/relayer-key-rotation.md`).

Two cluster facts are deliberately NOT in the host files — they are
Kubernetes objects, and both are create-time facts on an empty cluster:

- **the storage class** — `k8s/base/shared/storageclass.yaml`'s
  `metadata.name` + `provisioner`. Every claim of every instance takes that
  name through `k8s/components/storage`, so renaming the class in that one file
  re-points all eight claims (no claim carries a second literal; the rendered
  build names one class object and nothing else). The default is
  `mirror-retain` on `rancher.io/local-path` (k3s' node-local provisioner). A
  cluster with its own storage edits the two lines: `ebs.csi.aws.com`,
  `local.csi.azure.com`, `standard` (kind), or Rancher's local-path chart on
  any distro (which keeps the default). A bound claim's class never rebinds and
  a StorageClass's provisioner cannot be changed, so this is an empty-cluster
  edit — on a host that already has the class, rename it (both fields).
- **the repo images' registry path** — `k8s/components/registry`, four
  `newName`s, one per image this repo builds (the build *tag* stays in the
  manifest beside the image; the component carries no version). The default
  `localhost/…` is k3s' node-store prefix: the images `make build` imports, no
  registry contacted. A registry host edits the four names and runs
  `make registry-push`, which tags and pushes exactly those refs.

The lighthouse checkpoint-sync URL is the one remaining third-party literal in
a manifest (a provider choice, not a cluster fact; the known-good alternative
is in `OPERATIONS`, "sync stuck"). The Makefile's machine plumbing
(`KUBECTL`, `CTR`, `SUDO`, `RUNTIME`, `K3S_STORAGE`, all documented at the top
of the Makefile) overrides the k3s defaults. What a clone cannot carry, and
where the Makefile owns it instead: images (`make build`), chain state
(`make snapshot`), keys (`make secrets` — the JWT is generated; the relay
wallet is the bridge unit's host file's).

## Moving the stack to another cluster

This is the audited runbook (measured 2026-11-17: three instances, eight
claims). The source host is a single-node k3s; the target may be anything. Two
facts decide everything: which volume content is irreproducible, and which
cluster facts are create-time only.

### The eight claims: re-derive or copy

`request` is the manifest's claim size; `data` is what the live volume holds.
The whole **must-copy set is ~300 MiB** — the two big claims are public chain
data that any host can re-download.

| claim | request | data | written by | its content | move = |
| --- | --- | --- | --- | --- | --- |
| `diorama-mainnet/reth-data` | 400Gi | 293Gi | `reth` Deployment, `reth-snapshot` Job | public mainnet execution data, pruned to the mirror's window (`reth.toml`: 10k state, 20k bodies/receipts) | **re-derive**: `make snapshot INSTANCE=diorama-mainnet` — 165 GB compressed, `.part`-resumable, measured in hours |
| `diorama-mainnet/lighthouse-data` | 1500Gi | 329Gi | `lighthouse` Deployment, `lighthouse-prune-blobs` Job | public consensus data: beacon DB, the 18-day column window, retained payloads | **re-derive**: checkpoint sync reaches head in minutes, the backfill takes hours and peaks ~900 Gi before the first prune. Copy 329Gi only to skip the backfill |
| `diorama-mainnet/anvil-t-state` | 40Gi | 663Mi | `anvil-t` (init resolves the pin, anvil dumps `--state` as it stops) | `/state/pin`, `anvil-state.json` (27 Mi), `.foundry` fork cache (69 Mi), five pre-epoch backups | **copy** (~100 Mi w/o backups): the pin-epoch's deployed contracts + T's writes. Re-derive = a fresh pin + the full protocol re-deploy (proven path, today's bootstrap) |
| `diorama-mainnet/engine-state` | 10Gi | 7.5Mi | mainnet engine | `cursor.json`, `journal/` (rewind), `shadow.json` (the COW record of T's writes), `drift.jsonl` | **copy** (7.5 Mi): exactness for ~0 cost. Re-derive = re-follow from the pin + re-scan T's own blocks into the shadow registry (the rewind window is lost) |
| `diorama-venue/anvil-v-state` | 20Gi | 1.4Gi | `anvil-v` | `/state/pin` (51273700), `anvil-state.json` (257 Mi), fork cache, seven pre-epoch backups | **copy** (~260 Mi w/o backups): V's epoch state. Re-derive = a fresh pin; the venue's writes are gone |
| `diorama-venue/engine-state` | 10Gi | 5.8Mi | venue engine | `cursor.json`, `shadow.json` (5.8 Mi — the venue's write record), `drift.jsonl`; the journal is empty | **copy** (5.8 Mi): without it a same-pin re-fork cannot restore the venue's writes (ADR 0003) and the write-backs are only recoverable from a re-scan |
| `diorama-venue/hyperliquid-state` (was `venue-sim-state`) | 5Gi | 120Ki | `hyperliquid` | `sim.json` (the market/account scenario), `feed.json` (held prices and their provenance), `scenario-journal.json` (every price hold and release), dated backups | **copy** (120Ki). Re-derive = `/control/reset` blanks the account plane and the sim re-seeds from its config |
| `diorama-mainnet/lighter-state` | 5Gi | (new) | `lighter` | `lighter.json` (accounts, nonces, keys, orders, withdrawals, credited deposits), `lighter-sim.json` (the engine and the gateway's cursor), `lighter-feed.json` (held prices and their journal); until the split these lived on `venue-sim-state` | **copy** the three `lighter*` files from `venue-sim-state` (they are what the deposits on the fork credited). Without them the venue starts with no account |
| `diorama-cctp/cctp-state` | 5Gi | 760Ki | `cctp-bridge` | `cctp.json` (watcher cursors + in-flight ledger), `retired/` | **copy** (760Ki). Re-derive = the watcher re-scans both chains; a burn in flight at the cut needs re-attesting |

Total claimed: 1990 GiB. Total live data: ~624 GiB. `k3s`' local-path
provisioner does not enforce claim sizes (the live lighthouse PV is 500Gi under
a 1500Gi request, and the resize never happened) — on a CSI provisioner they
are real reservations, so lower the two mirror claims to the disk you actually
plan (400Gi + 400Gi is honest for a copy-only move; 1500Gi is the CL backfill
peak).

A deployment on top of the mirror (its contracts, its records, its own
database) is not this environment's state and is not in the copy set: it is
carried or redeployed by its own procedure (step 9).

### Ordered steps

0. **Preflight the target.** The pod requests sum to 18.9 GiB (~0.55 CPU),
   so ≥32 GiB allocatable covers the steady state — but the measured peaks are
   higher (reth's 24 GiB limit, the venue anvil's 40 GiB fork-materialization
   ceiling; the source host has 94 GiB), so a 64 GiB node keeps today's
   headroom. ≥2 TB of volume space for the requested claims (or the lowered
   sizes above), ports 9000/tcp and 9000/udp free (lighthouse's P2P
   `hostPort` — a busy port keeps the pod from starting; the CL dials out, so
   dropping the `hostPort` lines is a legitimate one-line edit on a busy host),
   and the deploy host needs `kubectl`, `make`, `bash`, `jq`, `openssl`, a
   container runtime and the Rust toolchain (`make endpoints`/`config-check`
   run `cargo run`). Permissions: there is no RBAC object in this tree (no
   ServiceAccount, Role, ClusterRole or binding — every workload runs as the
   namespace default), so a namespace-scoped installer needs only the three
   namespaces, the objects in them, and permission to create the one
   cluster-scoped StorageClass. On a cluster that forbids creating a class,
   point `k8s/components/storage` at the operator's existing class (it is one
   value in one file) instead of shipping one.
1. **Read the source's deployment data.** The units'
   `config/units/*/host.toml` and the three `harness.env` are gitignored:
   copy them by hand (they carry the keyed endpoints, the relay key, the fork
   sources). Verify the pins now — the anvil state and the host file must
   agree, or the copied dump is loaded onto a different base:
   `kubectl -n <ns> exec deploy/anvil-t -c anvil -- cat /state/pin`. If the
   target renames a namespace or uses a non-`cluster.local` DNS domain, the
   edit is the `[chains]` table in `config/defaults.toml` (every unit reaches a
   chain through its row) and the harness's loopback ports — never the
   manifests.
2. **Gate the target's tree before touching anything:**
   `make config-check` (all three `ok`, empty environment), `make config-lint`
   (builds every overlay; the single class and single registry point, the
   namespace transform, the audit), and the rendered proof:
   ```sh
   for i in diorama-mainnet diorama-venue diorama-cctp; do
     kubectl kustomize k8s/overlays/$i > /tmp/$i.yaml
     printf '%s: %s class, %s claims on it, %s k3s literals\n' "$i" \
       "$(grep -c '^kind: StorageClass' /tmp/$i.yaml)" \
       "$(grep -c '^  storageClassName: mirror-retain$' /tmp/$i.yaml)" \
       "$(grep -vE '^provisioner:' /tmp/$i.yaml | grep -cE 'local-path|k3s|/var/lib/rancher')"
   done   # expect: 1 class, every claim on it, 0 k3s literals
   ```
   then the server dry-run — `kubectl apply -k k8s/overlays/<i> --server-side
   --dry-run=server` — which on an empty target reports nothing Invalid (a
   fresh host binds its own volumes; the two pre-bound claims only exist on the
   source — see "the source host's one-time reconciles").
3. **Quiesce the source.** `kubectl -n <ns> scale deploy --all --replicas=0`
   for all three instances, then wait for the pods to be gone. The anvil
   dumps its state on SIGTERM (the dump is what you copy); the engine persists
   per pass; the bridge's ledger is written per message. Copying a live
   datadir is how you get a half-written `anvil-state.json`.
4. **Stage the copy set.** The source node's directories are
   `/var/lib/rancher/k3s/storage/<pvc-uid>_<namespace>_<claim>/`. The trailing
   pair is frozen at creation and can predate a rename — the live reth and
   lighthouse directories still say `mainnet-mirror` — so read the mapping from
   the cluster, never from the name: `kubectl get pv -o
   custom-columns=PATH:.spec.hostPath.path` (or join it with
   `kubectl get pvc -o jsonpath` per claim). Example:
   ```sh
   sudo rsync -aHAX --numeric-ids --info=progress2 \
     /var/lib/rancher/k3s/storage/pvc-<uid>_diorama-mainnet_anvil-t-state/ \
     /srv/move/mainnet/anvil-t-state/
   ```
   Copy the live files only (`pin`, `anvil-state.json`, `.foundry/`), not the
   pre-epoch backups. Ownership: the anvil's files are uid 1000 (`foundry`),
   the engines' and the PVC root are root — `--numeric-ids` keeps them, the
   PVC root is 0777 (k3s' local-path mode) so the unprivileged processes can
   rewrite their state.
5. **Bind the target's claims** (the namespace and the claims only — no
   workload starts):
   ```sh
   make bind-claims INSTANCE=diorama-mainnet
   ```
   `WaitForFirstConsumer` only binds a claim when a pod consumes it, so the
   target creates them plus one `claim-binder` pod that mounts every claim;
   the target prints each claim's PV path. The pod stays so a pod-mediated
   copy has a writer; `make unbind-claims INSTANCE=…` releases the claims.
6. **Copy in.** Node-local provisioner: `rsync -aHAX --numeric-ids --delete
   /srv/move/mainnet/anvil-t-state/ <target path>/` (delete is safe — the
   target volume is empty by construction). Any provisioner, no node access:
   stream through the binder pod, `tar -C <dir> -cf - . | kubectl -n <ns> exec
   -i claim-binder -- tar -C /mnt/<claim> -xf -` (rsync over `kubectl
   exec` works the same way). Do **not** copy `reth-data`/`lighthouse-data`
   this way unless the link beats the snapshot source: 622 GiB.
7. **Start each instance.** `make unbind-claims INSTANCE=…` releases the
   claims, then: for a stack whose chain state was copied,
   `SKIP_SNAPSHOT=1 make up INSTANCE=diorama-mainnet` — plain `make up` would
   find reth down and re-download 165 GB over the datadir just copied;
   `SKIP_SNAPSHOT=1` is exactly `build secrets apply`. Re-derived state needs
   nothing special (`make up` sources it).
8. **Gate the move.** Per instance: `make status` (every pod Ready, every
   claim Bound to a *new* PV), `make pin-show` (the pins are the ones copied),
   `make logs-check` (no new WARN/ERROR classes), `make smoke INSTANCE=…` (the
   venue and the mainnet suites), `make mirror-freshness` (all four planes lag
   in seconds), `make substrate-attest` (read-only invariants: cursors, pins,
   the chain-999 pools, bridge, host).
9. **A deployment on top of the mirror** comes last, and only onto the
   instances once they are up **with their pins set**: a re-fork at a live
   head is a new epoch and clears the shadow registry, so never deploy onto an
   unpinned anvil. Nothing here points at it; it reaches the mirror through the
   endpoints a consumer may rely on (`docs/INTEGRATION.md`). If the anvil state
   was copied, its contracts are already deployed at the pin.

### The source host's one-time reconciles (not needed on the target)

A fresh host creates its claims and binds its own volumes, so none of this
applies there. It is the *source* host's cleanup if it keeps running:

1. **The mainnet's two pre-bound claims** (`reth-data`, `lighthouse-data`).
   Their `volumeName` left the tracked manifests long ago; the live claims were
   created when it was still there, so a server-side apply tries to unset a
   field the old manager owns and refuses an immutable change. Measured with
   `kubectl apply -k k8s/overlays/diorama-mainnet --server-side
   --dry-run=server`: the only two Invalid objects are those claims; the other
   twelve apply, and the venue's three claims (never pre-bound) apply clean. A
   host that has them reconciles once by rewriting the claims' stored
   definitions (delete the claim objects — the PVs are `Retain` — and re-apply;
   WaitForFirstConsumer rebinds the retained volumes).
2. **The bridge's claim class** (`diorama-cctp/cctp-state`). It was created
   when the tree's class was still named `diorama-retain`; the mirrors were
   renamed to `mirror-retain` (162bd86) and the bridge's claim was left on the
   old name, which no tracked object creates any more — so a fresh host would
   have left that one claim Pending forever. The tree now ships the one class
   and every claim names it (measured: server dry-run's only new Invalid object
   on the source host is `cctp-state`, `StorageClassName: diorama-retain ->
   mirror-retain`). On the source host a bound claim's class is immutable:
   scale the bridge to 0, delete the claim (760Ki of cursors; the volume stays
   `Retain`), re-apply — or leave it bound and accept one Invalid object on the
   next `make apply INSTANCE=diorama-cctp TAG=<commit>`.
3. **NodePorts.** Each venue's API is the one intentional NodePort, from the
   `venue` kind's template (`k8s/kinds/venue`; the unit names the port:
   `hyperliquid-nodeport` 31090, `lighter-nodeport` 31092): a trading surface
   has to be reachable without a port-forward. A venue's control API and the
   rest of the services are ClusterIP by design (the harness uses loopback
   forwards: each venue's API and control, Hyperliquid's 31090/31091,
   Lighter's 31092/31093). The old generic `-nodeport` twins (`anvil-t-nodeport`,
   `engine-nodeport`, …) are not in the manifests; they may still exist on an
   older host as ClusterIP objects and are not carried by a move — delete them
   once or let `make delete` take the namespace.

## Development gates

```sh
make ci          # cargo test --workspace, then the structural gates
make lint        # clippy, all targets, warnings are errors
make ast-scope   # fn/struct size and nesting analysis
```

`scripts/config-lint.sh` (part of `make fitness`) keeps the model honest: no
`${VAR}` reference in any TOML, no config env or Secret in the manifests, the
build fails loudly when a host file is absent, host files carry host facts
only, no machine-specific literal survives in a tracked manifest, the live audit gates the merged shape, the move's two cluster
facts stay single-valued (one StorageClass object fanned out to every claim,
one registry component for the four repo images), and the tracked tree names
no consumer outside `docs/archive/`.

**The gates run on a fresh clone.** `make config-check` and `make config-lint`
both fall back to the tracked `*.example` templates for the files a host owns
(`host.toml`, `harness.env`) and warn when they do; a checkout that
has them validates the live files instead. That is what makes `make fitness`
usable in CI, where the gitignored deployment data does not exist — and it is
the property to keep: a gate that needs a file the repository deliberately does
not ship is a gate nobody else can run.

## Ops (read-only first)

```sh
make status INSTANCE=diorama-venue   # pods, PVCs, engine status
make mirror-freshness                # every plane's lag in one view
make substrate-attest                # read-only substrate invariants
make logs-check                      # warnings/errors per component, normalized
```

**A price scenario is one verb, for every plane at once:**

```sh
make price ASSET=WHYPE PCT=-10        # or PRICE=52; STEPS=3 STEP_SECS=20 walks it in steps
make price-reset [ASSET=WHYPE]        # back to the sources (everything, without ASSET)
make feed-outage ASSET=WHYPE          # stop writing the asset's feeds: they age
make pool-hold ASSET=WHYPE SECS=600 PCT=-5   # keep the pool away from the venue's price (or PRICE=58)
make price-status [ASSET=WHYPE]       # every plane's price, read-only
```

The real market keeps a venue, its feeds and its pools together by arbitrage,
so `make price` moves an
asset's venue markets (each venue pod's `POST /control/price`), its feed on every
chain that has one, and every pool `config/scenario.toml` names on either
chain to one number, seconds apart: the chain-999 pool by its step, then one
arbitrageur pass on every chain (`POST /control/arbitrage/pass`), which also
moves every pool quoted in the asset (WBTC/WETH after an ETH move). The
simulator owns the market, and each engine holds the feed and restates the
scripted answer every 300 s (`scripted_feed_heartbeat_secs`). Chain 1's pools
are kept like chain 999's: the follow does not mirror them (measured
2026-12-06: USDC/WETH at 1,709 while every other price of ETH read 1,396).

**Market mode and the basis move (the controlled-test posture).** By default a
held venue price is served with the mirror's `controlOwned` bit, a field the
real venue does not serve (`docs/INTEGRATION.md`, divergences) that marks the
price as a scenario's. A real move carries no such mark, so two verbs serve a
held price as the venue serves a move:

```sh
make price ASSET=WHYPE PCT=-12 STEPS=3 STEP_SECS=60 MODE=market   # ASSET=HYPE names the same row
make basis ASSET=WHYPE BP=+80 [STEPS=1 STEP_SECS=20] [MODE=market]
make price-status ASSET=WHYPE     # names the hold, its posture and the live price under it
make price-reset ASSET=WHYPE      # releases it (or everything, without ASSET)
```

- `MODE=market` moves every plane exactly as the default does (venue mark,
  oracle and book; the chain feeds; the pool, through the arbitrageur), and
  serves the venue context **without** `controlOwned`: an ordinary market, as
  the real venue serves it. `MODE=owned` is the default and is unchanged.
- `make basis` moves the venue's **perp** alone — mark, oracle and the perp's
  book, by `BP` basis points of where the perp is — and leaves the venue's spot
  pair, the chain feeds and the pool on their sources: the arbitrageur keeps the
  pool on the live market underneath a perp-only hold, and the print loop keeps
  the chain print there. The status line prints the perp's basis against the
  spot pair and each feed. It takes `MODE` the same way.
- **Funding is never held by either verb.** The served rate stays the live
  venue's and `fundingOwned` stays unset — correct, because nothing scripted
  it. A real premium move would also move funding; a stress that needs that
  holds funding with `/control/set_funding`, which is served `fundingOwned`.
- **A held price is never overwritten by the live feed.** The live context keeps
  landing underneath (so the account plane's `time` stays an honest stamp) and
  is not served for the coin until `price-reset`, in either posture.
- **It is still a scenario, and the record says so.** The simulator keeps each
  hold's posture, scope, start and the command that set it, and an append-only
  journal of every hold and release (`GET /control/scenarios` on 8091, persisted
  in `scenario-journal.json` beside `feed.json`, kept through a reset, cleared
  only by `make epoch`). `make price-status` prints it per market;
  `make substrate-attest` warns on every hold in force and lists every
  market-mode window of the last 24 h, released ones included.

**The evidence caveat.** A market-mode move is indistinguishable from a real
one in the market data. It enters the served price history like a real move,
so it moves any volatility measured from that history (and anything derived
from it) until it ages out of the window. Evidence gathered
during or after one must name it: take the window from the attestation or the
journal, and treat anything measured over it as a scenario's, not organic.

Each venue is its own pod (`config/units/<venue>`, the `venue` kind's template
`k8s/kinds/venue`), and each serves its own control API on 8091 (its Service,
ClusterIP): the routes below act on that venue's book alone. A scenario that
moves an asset everywhere asks every venue (`make price` does: an asset-wide
move goes to each venue pod, and one that does not list the asset answers
404; a perp-only move goes to the row's `venue`).

| route (each venue, 8091) | body | effect |
|---|---|---|
| `POST /control/price` | `{"coin": "HYPE", "price": "54.5", "mode": "market", "scope": "perp", "reason": "…"}` | hold the coin's mark, oracle and book at `price`; `mode` `owned` (default) or `market`, `scope` `asset` (default) or `perp`; no `price` hands the coin back |
| `GET /control/scenarios` | | every held price (posture, scope, since, reason, the live price under it, whether it is served `controlOwned`), scripted books, held funding, the stall, the journal |
| `POST /control/crash`, `/control/rally` | `{"coin": "HYPE", "pct": "10"}` | hold the coin `pct` below / above its mark; no `pct` hands it back |
| `POST /control/stall` | `{"seconds": 30}` | the staleness drill: the live plane drops its writes until then (0 clears) |
| `GET /control/references?markets=ETH,@166` | | each market's reference price, its oracle and whether the oracle is live (what the pool keeper holds pools and prints to) |
| `POST /control/deal` | the venue's own deal shape | credit an account (a venue whose accounts hold only its gateway's deposits, Lighter, refuses: 409) |
| `POST /control/reset`, `/control/epoch_new` | `{"confirm": "reset"}` (`"epoch_new"`), `"dry_run": true` | blank every account (and, `epoch_new`, re-pin the venue's gateway chain first); refused (409) where the deal is |
| `GET /healthz`, `/readyz`, `/metrics` | | the probes and the venue's metrics: `/healthz` (the venue's state can serve) is readiness and liveness, so the pod stays in its Service while the process serves; `/readyz` (its market plane serves) is the startup gate and the operator's freshness read. A stale feed is said in the data (each answer's own time; an order on a stale book refused in the venue's shape) |

A venue's own control routes ride the same port: Hyperliquid's are hl_mock's
(`/control/order`, `cancel`, `advance`, `clock`, `set_book`, `set_funding`,
`set_account`, `agent`, `clear_account`, `clear_fixture`, `state`).

**Every chain's pools have an arbitrageur** (one per chain the table declares
pools on: `[chain.1]`, `[chain.999]`; each chain reached through its
`[chains]` row). A v3 pool on V or T is the fork pin's
state plus the devnet's own swaps — the follow does not mirror a pool's storage —
while the venue's price follows the live venue. With nobody trading the
difference a pool walks out of its own fee band, which a real pool's
arbitrageurs never let it do (measured 2026-11-25: WHYPE/USDC 1.27 % from the
venue's oracle within an hour of a manual reset). The pool keeper
(`config/units/pools`, the `pool-keeper` Deployment) runs the trader a real
chain has, reading each pool's reference from the venue its row names (that
venue's `GET /control/references`), declared per pool in `config/scenario.toml`
(`arbitrage = true`, the venue and market it is held to, the account and the
stock it trades with), and it is the **one sender** of a pool move — the scenario
verb's pool step is a call to it:

- **when it trades:** only while the pool is outside its own fee band around
  the venue's price, `|pool / venue − 1| > fee tier / 1e6` — the test
  `make substrate-attest` applies. The fee tier is read from the pool; there is
  no other threshold. Inside the band it is silent;
- **where it stops:** at the venue's price, not at the band's edge. A real
  arbitrageur stops at the edge because the last unit there earns nothing, and
  the rest of a real pool's flow carries the price inward. Here it is the
  pool's only standing flow, it runs every `interval_ms` while the venue ticks
  in between, and the upper edge (`venue / (1 − fee)`) is already outside the
  symmetric band `|pool / venue − 1| ≤ fee`. Stopping at the venue's price
  leaves the whole fee tier as margin on both sides;
- **the reference:** WHYPE/USDC 0.30 % is held to the venue's `HYPE` oracle;
  USDT0/USDC 0.01 % to the venue's USDT0/USDC pair (`@166`) — not to parity:
  the real pool trades at the market's USDT/USDC rate, which follows the live
  USDT/USD and USDC/USD marks (0.99879 and 0.99988 on 2026-11-25), not 1.0;
- **scenarios:** what moves the *venue* is followed (`make price`, the
  venues' `/control/crash|rally|price`, `make price-reset`); what moves
  only a *feed* leaves the pool with the venue (`make feed-outage`, a feed-only
  asset); a swap that pushes the *pool* away — a liquidation's sale — is traded
  back, which is what lets a liquidation drill sell at a price the oracle
  agrees with. A scenario that wants the pool away from the venue holds it:
  `make pool-hold` stops the arbitrageur on that pool until the expiry (and
  swaps the pool to the dislocated price first); the hold ends at its expiry,
  at `make price-reset`, or with the simulator process. A stalled venue plane
  is no reference: nothing is traded against it;
- **inventory:** the account's stock per token is a row of the table. A move
  that needs more of a token than the account holds has the engine's faucet
  set the balance to the row (one log line); a move that needs more than the
  row is refused with the amount it needed, and nothing is sent;
- **what it says:** one line per swap (`arbitrageur: pool swapped to the
  venue's price` — pool, price before, reference, price after, amount in),
  nothing when idle, an error for a fault.

The keeper's control API (8097, the `pool-keeper` Service) serves it; the
reference prices it holds pools to are the control API's of each pool's venue
(`GET /control/references?markets=ETH,@166`: each market's reference, its
oracle, whether the oracle is live):

| route | body | effect |
|---|---|---|
| `GET /control/arbitrage` | | every declared pool against its reference, its state (`inside`, `outside`, `held`, `off`, `silent`), the holds, the inventory |
| `POST /control/arbitrage/step` | `{"pool": "WHYPE", "price": "52"}` | swap the pool to `price`; without `price`, to the venue's price now (the scenario verb's pool step) |
| `POST /control/arbitrage/hold` | `{"pool": "WHYPE", "seconds": 600, "reason": "…"}` | the arbitrageur leaves the pool alone until the expiry |
| `POST /control/arbitrage/release` | `{"pool": "WHYPE"}` | end the hold now |

Both engines serve one feed contract on port 8080 (`diorama_devnet::named_feeds`),
so a caller only changes the URL between chains:

| route | body | effect |
|---|---|---|
| `GET /admin/feed` | | every feed: `name`, `owner` (`bridge` or `scenario`), the served answer and stamp, `scripted_answer` |
| `POST /admin/feed/override` | `{"name": "...", "answer": <raw, the feed's decimals>}` | a scenario holds the feed at the answer; the engine restates it at the scripted heartbeat |
| `POST /admin/feed/pause` | `{"name": "..."}` | the outage: the feed's writer stops and the round ages |
| `POST /admin/feed/resume` | `{"name": "..."}` | the feed returns to its source's value |

Chain 1's feeds are the bridge's five; chain 999's are the three adapter words
the follow mirrors and the simulator's prints. A hold lives with the engine
process: a restarted engine puts every feed back on its source.

**The reset is one command, for both chains at once:**

```sh
make epoch TAG=<commit> T_PIN=<chain-1 block> [V_PIN=<chain-999 block>]
```

A chain rewrite on either chain is a full reset of the harness, so there is no
per-instance re-pin: `make epoch` stops all three instances, clears every piece
of the old epoch's state (anvil dumps, pins and boot markers; engine cursors,
shadow registries and journals; both simulators' and the bridge's state), writes
the pins, builds the images at `TAG`, applies them, and ends with
assertions and a five-minute soak. It exits 0 only when every assertion holds
(`scripts/epoch.sh` lists them). `T_PIN` must be final on the source; without
`V_PIN` the fork source's head minus 20 is resolved once, printed and written
like an explicit pin. The consumer's own deployment is redeployed afterwards.

Between epochs both anvils keep their chain in a state file on their volume,
written as anvil stops (there is no periodic dump), and refuse to boot from
the pin once the volume has a history, or from a dump older than their last
run: a missing or torn state file is a hard failure to look at, never a silent
rewind.

anvil answers its RPC while it writes that dump, so a restarted fork can come
back a little behind what its engine recorded: the last blocks it mined and
the last source state put on it are not in the dump. Each engine resumes where
the fork itself proves it is, and counts it. On chain 1 the proof is the slot
the head block was mined in (it carries its parent block's `prevRandao`): the
applier resumes at that slot, and nothing is replayed from the pin
(`diorama_t_restores_total`). On chain 999 it is the follow stamp the engine
leaves in the fork's own state after every window: the follow resumes after
the last window the fork carries, and the heights mined again are scanned
again (`venue_restores_total`). On both, the devnet's recorded writes of the
lost blocks are applied again; their transactions and receipts are gone with
the blocks.

Images carry the commit they are built from as the tag (`TAG`). The tracked
manifests name this repo's images without one and a build writes nothing into
the tree: `make apply TAG=<commit>` sets the tag in a stage kustomization
(`scripts/staged.sh`, kustomize `images:`), so a new tag rolls the pods and
`make diff TAG=<commit>` shows what it would change. What runs is the
cluster's to say (`kubectl -n <instance> get deploy -o wide`).

Snapshots and blob pruning for the optional local reth are the `snapshot` and
`prune-blobs` targets in `make help`.
