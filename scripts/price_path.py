#!/usr/bin/env python3
"""A price path file (config/paths/*.toml) as the steps `price.sh path`
applies: several assets falling together along one real fall's minute
closes, each scaled to its own `to_pct`.

Pure: reads the file, writes the steps. Each minute's close is kept for every
asset; within a minute every asset's move is cut into the same number of
equal relative steps, as many as the most demanding asset needs so that none
moves more than its own `max_step`, at least `min_step_secs` apart (a minute
needing more steps than fit is stretched). `max_step` is derived, never
stated: half the asset's `spread_bound` (the sources a reader confirms its
price across stand one step apart for up to a fork block; the other half is
their calm offset). The walk back takes the same rule (`back_steps`).

A file may state `back_step`, the walk back's largest relative step, with its
reason beside it: the walk back only restores the tape, and a larger step there
shortens it (L3b's 1 %, 2026-12-11). Without it the walk back takes each asset's
`max_step`.

A file with `jump = true` is a gap, not a fall: each close is ONE step,
`minute_secs` apart, whatever its size, and `max_step` binds only its walk
back. For the block between the venues' move and the feeds' the reader sees
the sources a whole jump apart: that is the scenario.

Usage: price_path.py <file>                    the steps: `<offset> <pct>...` (assets in file order)
       price_path.py <file> --json             and the planes
       price_path.py <file> --targets <ref>... each step's prices from each asset's reference:
                                               `<offset> <pct> <price> ...`
       price_path.py <file> --back <at least> <from> <to> [<from> <to>...]
                                               the walk back's step count"""
import json, math, sys, tomllib
from decimal import Decimal, getcontext

ASSET_KEYS = ("name", "to_pct", "spread_bound", "feeds", "step_pools")


def max_step(asset):
    """The largest relative step of one asset: half its spread bound. Pure."""
    return asset["spread_bound"] / 2


def load(path):
    with open(path, "rb") as f:
        spec = tomllib.load(f)
    for key in ("min_step_secs", "minute_secs", "path", "hold_pools", "asset"):
        if key not in spec:
            sys.exit(f"{path}: no `{key}`")
    if not spec["asset"]:
        sys.exit(f"{path}: no [[asset]]")
    if len(spec["path"]) < 2 or spec["path"][0] != 0 or spec["path"][-1] == 0:
        sys.exit(f"{path}: `path` starts at 0 and ends away from it")
    if spec["min_step_secs"] < 1 or spec["minute_secs"] < spec["min_step_secs"]:
        sys.exit(f"{path}: min_step_secs >= 1, minute_secs >= min_step_secs")
    if not isinstance(spec.get("jump", False), bool):
        sys.exit(f"{path}: `jump` is true or false")
    if "back_step" in spec and not 0 < spec["back_step"] <= 0.02:
        sys.exit(f"{path}: `back_step` in (0, 2 %]")
    held = set(map(str.lower, spec["hold_pools"]))
    names = set()
    for asset in spec["asset"]:
        check_asset(path, asset, held, names)
    return spec


def check_asset(path, asset, held, names):
    if "max_step" in asset:
        sys.exit(f"{path}: `max_step` is derived (half `spread_bound`), never stated")
    for key in ASSET_KEYS:
        if key not in asset:
            sys.exit(f"{path}: an [[asset]] has no `{key}`")
    if asset["name"] in names:
        sys.exit(f"{path}: {asset['name']} is listed twice")
    names.add(asset["name"])
    if not 0 < asset["spread_bound"] < 0.1:
        sys.exit(f"{path}: {asset['name']}: spread_bound in (0, 10 %)")
    if asset["to_pct"] == 0:
        sys.exit(f"{path}: {asset['name']}: to_pct is a move, not 0")
    if set(map(str.lower, asset["step_pools"])) & held:
        sys.exit(f"{path}: {asset['name']}: a pool is both stepped and held")
    for feed in asset["feeds"]:
        if feed.split(" ", 1)[0] not in ("1", "999") or " " not in feed:
            sys.exit(f"{path}: a feed is `<chain 1|999> <name>`, not `{feed}`")
    asset["max_step"] = max_step(asset)


def back_steps(spec, pairs, at_least):
    """How many steps the walk back takes: at least `at_least` (the release's
    own ramp), and enough that no asset's step (from `from` to `to`, in file
    order) exceeds its `max_step`. Pure."""
    need = at_least
    for asset, (start, live) in zip(spec["asset"], pairs):
        step = spec.get("back_step", asset["max_step"])
        need = max(need, math.ceil(abs(math.log(live / start)) / math.log1p(step) - 1e-12))
    return need


def steps(spec):
    """The steps: `(offset, [pct per asset])`, the first all 0. Pure."""
    assets = spec["asset"]
    levels = []
    for asset in assets:
        scale = asset["to_pct"] / spec["path"][-1]
        row = [p * scale for p in spec["path"]]
        row[-1] = asset["to_pct"]
        levels.append(row)
    out, t = [(0, [0.0] * len(assets))], 0.0
    if spec.get("jump", False):
        for m in range(1, len(spec["path"])):
            out.append((m * spec["minute_secs"], [round(row[m], 4) for row in levels]))
        out[-1] = (out[-1][0], [a["to_pct"] for a in assets])
        return out
    for m in range(len(spec["path"]) - 1):
        moves = [math.log1p(row[m + 1] / 100) - math.log1p(row[m] / 100) for row in levels]
        k = max(1, max(math.ceil(abs(mv) / math.log1p(a["max_step"]) - 1e-12) for mv, a in zip(moves, assets)))
        span = max(spec["minute_secs"], k * spec["min_step_secs"])
        for j in range(1, k + 1):
            pcts = [round((math.exp(math.log1p(row[m] / 100) + mv * j / k) - 1) * 100, 4) for row, mv in zip(levels, moves)]
            out.append((round(t + span * j / k), pcts))
        t += span
    out[-1] = (out[-1][0], [a["to_pct"] for a in assets])
    return out


def targets(spec, refs):
    """Each step's prices from each asset's reference, 8 decimals. Pure."""
    getcontext().prec = 50
    rows = []
    for offset, pcts in steps(spec):
        cells = []
        for pct, ref in zip(pcts, refs):
            price = (Decimal(ref) * (1 + Decimal(str(pct)) / 100)).quantize(Decimal("0.00000001")).normalize()
            cells += [str(pct), format(price, "f")]
        rows.append(f"{offset} " + " ".join(cells))
    return rows


def plan_json(spec):
    return {
        "assets": [{key: a[key] for key in ASSET_KEYS + ("max_step",)} for a in spec["asset"]],
        "jump": spec.get("jump", False),
        "back_step": spec.get("back_step"),
        "hold_pools": spec["hold_pools"],
        "steps": steps(spec),
    }


if __name__ == "__main__":
    spec = load(sys.argv[1])
    args = sys.argv[2:]
    if args[:1] == ["--back"]:
        values = [float(v) for v in args[2:]]
        print(back_steps(spec, list(zip(values[::2], values[1::2])), int(args[1])))
    elif args[:1] == ["--targets"]:
        if len(args) - 1 != len(spec["asset"]):
            sys.exit(f"--targets takes one reference per asset ({len(spec['asset'])})")
        print("\n".join(targets(spec, args[1:])))
    elif args[:1] == ["--json"]:
        print(json.dumps(plan_json(spec)))
    else:
        for offset, pcts in steps(spec):
            print(offset, *pcts)
