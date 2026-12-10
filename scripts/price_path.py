#!/usr/bin/env python3
"""A price path file (config/paths/*.toml) as the steps `price.sh path`
applies: one `<offset seconds> <percent from the start>` per line, the first
step `0 0` (every plane put on the reference before anything moves).

Pure: reads the file, writes the steps. Each minute's close is kept, scaled
so the path ends at `to_pct` exactly; within a minute the move is cut into
equal relative steps of at most `max_step`, at least `min_step_secs` apart,
and a minute needing more steps than fit is stretched. `max_step` is derived,
never stated: half the file's `spread_bound` (the sources a reader confirms a
price across stand one step apart for up to a fork block; the other half is
their calm offset). The walk back takes the same step (`back_steps`).

Usage: price_path.py <file> [--json]            the steps (--json: and the planes)
       price_path.py <file> --back <from> <to>  the walk back's step count"""
import json, math, sys, tomllib


def load(path):
    with open(path, "rb") as f:
        spec = tomllib.load(f)
    if "max_step" in spec:
        sys.exit(f"{path}: `max_step` is derived (half `spread_bound`), never stated")
    for key in ("asset", "to_pct", "spread_bound", "min_step_secs", "minute_secs", "path", "feeds", "step_pools", "hold_pools"):
        if key not in spec:
            sys.exit(f"{path}: no `{key}`")
    if not 0 < spec["spread_bound"] < 0.1:
        sys.exit(f"{path}: spread_bound in (0, 10 %)")
    spec["max_step"] = max_step(spec)
    if len(spec["path"]) < 2 or spec["path"][0] != 0 or spec["path"][-1] == 0:
        sys.exit(f"{path}: `path` starts at 0 and ends away from it")
    if spec["min_step_secs"] < 1 or spec["minute_secs"] < spec["min_step_secs"]:
        sys.exit(f"{path}: min_step_secs >= 1, minute_secs >= min_step_secs")
    if set(map(str.lower, spec["step_pools"])) & set(map(str.lower, spec["hold_pools"])):
        sys.exit(f"{path}: a pool is both stepped and held")
    for feed in spec["feeds"]:
        if feed.split(" ", 1)[0] not in ("1", "999") or " " not in feed:
            sys.exit(f"{path}: a feed is `<chain 1|999> <name>`, not `{feed}`")
    return spec


def max_step(spec):
    """The largest relative step: half the spread bound. Pure."""
    return spec["spread_bound"] / 2


def back_steps(spec, start, live, at_least):
    """How many steps the walk back from `start` to `live` takes: at least
    `at_least` (the release's own ramp), and enough that none is larger than
    `max_step`. Pure."""
    need = math.ceil(abs(math.log(live / start)) / math.log1p(spec["max_step"]) - 1e-12)
    return max(at_least, need)


def steps(spec):
    scale = spec["to_pct"] / spec["path"][-1]
    levels = [p * scale for p in spec["path"]]
    levels[-1] = spec["to_pct"]
    out, t = [(0, 0.0)], 0.0
    limit = math.log1p(spec["max_step"])
    for a, b in zip(levels, levels[1:]):
        move = math.log1p(b / 100) - math.log1p(a / 100)
        k = max(1, math.ceil(abs(move) / limit - 1e-12))
        span = max(spec["minute_secs"], k * spec["min_step_secs"])
        for j in range(1, k + 1):
            pct = (math.exp(math.log1p(a / 100) + move * j / k) - 1) * 100
            out.append((round(t + span * j / k), round(pct, 4)))
        t += span
    out[-1] = (out[-1][0], spec["to_pct"])
    return out


if __name__ == "__main__":
    spec = load(sys.argv[1])
    if sys.argv[2:3] == ["--back"]:
        print(back_steps(spec, float(sys.argv[3]), float(sys.argv[4]), int(sys.argv[5]) if len(sys.argv) > 5 else 1))
        sys.exit(0)
    plan = steps(spec)
    if "--json" in sys.argv[2:]:
        print(json.dumps({"asset": spec["asset"], "to_pct": spec["to_pct"], "feeds": spec["feeds"],
                          "max_step": spec["max_step"], "step_pools": spec["step_pools"],
                          "hold_pools": spec["hold_pools"], "steps": plan}))
    else:
        for offset, pct in plan:
            print(offset, pct)
