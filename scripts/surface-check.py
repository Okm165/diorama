#!/usr/bin/env python3
"""A consumer asks only what the mirror serves and keeps (DIO-I40, I99). Each venue's `CONSUMED`
list (its surface law) must parse. `--consumer <venues dir>` (epoch.sh's DALOC_VENUES, daloc's
config/venues): each venue file there of a mirrored `protocol` names only `[provider] routes` on
that list and only `[[market]]`s, the cash (`inst = 0`) aside, its `config/units/<protocol>/unit.toml`
keeps. `--self-test`: on fixtures, clean passes and an unserved route or an unkept market fails by name."""
import argparse, os, re, sys, tempfile, tomllib

VENUES = {"hyperliquid": "crates/hyperliquid/src/api/surface_tests.rs",
          "lighter": "crates/lighter/src/serve_surface_tests.rs"}

def consumed(root, protocol):
    with open(os.path.join(root, VENUES[protocol]), encoding="utf-8") as f:
        found = re.search(r"const CONSUMED: &\[&str\] = &\[(.*?)\];", f.read(), re.S)
    names = set(re.findall(r'"([^"]+)"', found.group(1))) if found else set()
    return names or sys.exit(f"{VENUES[protocol]}: no CONSUMED list")

def kept(root, protocol):
    with open(os.path.join(root, f"config/units/{protocol}/unit.toml"), "rb") as f:
        source = tomllib.load(f).get("venue", {}).get("source", {})
    return set(source.get("markets", [])) | set(source.get("spot_markets", []))

def check(root, venues):
    if not os.path.isdir(venues):
        return [f"{venues}: not a directory of venue files"]
    bad = []
    for path in sorted(os.path.join(venues, n) for n in os.listdir(venues) if n.endswith(".toml")):
        with open(path, "rb") as f:
            venue = tomllib.load(f)
        protocol = venue.get("protocol")
        if protocol in VENUES:
            served, markets = consumed(root, protocol), kept(root, protocol)
            bad += [f"{path}: route `{r}` is not on {VENUES[protocol]}'s CONSUMED list"
                    for r in venue.get("provider", {}).get("routes", []) if r not in served]
            bad += [f"{path}: market `{m.get('name')}` is not kept by config/units/{protocol}/unit.toml"
                    for m in venue.get("market", []) if m.get("inst") != 0 and m.get("name") not in markets]
    return bad

def self_test(root):
    wrong = []
    with tempfile.TemporaryDirectory() as tmp:
        for name, route, market, named in [("clean", "l2Book", "ETH", None),
                                           ("route", "noSuchRoute", "ETH", "noSuchRoute"),
                                           ("market", "l2Book", "NOSUCHCOIN", "NOSUCHCOIN")]:
            os.makedirs(os.path.join(tmp, name, "venues"))
            with open(os.path.join(tmp, name, "venues", "hyperliquid.toml"), "w", encoding="utf-8") as f:
                f.write(f'protocol = "hyperliquid"\n[provider]\nroutes = ["{route}"]\n[[market]]\ninst = 0\n'
                        f'name = "USDC"\n[[market]]\ninst = 9\nname = "{market}"\n')
            bad = check(root, os.path.join(tmp, name, "venues"))
            if bool(bad) != bool(named) or (named and not any(named in b for b in bad)):
                wrong.append(f"self-test {name}: {bad or 'passed'}")
    return wrong

def main():
    cli = argparse.ArgumentParser()
    cli.add_argument("--self-test", action="store_true")
    cli.add_argument("--consumer")
    cli.add_argument("root", nargs="?", default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    args = cli.parse_args()
    for protocol in VENUES:
        consumed(args.root, protocol)
    bad = (self_test(args.root) if args.self_test else []) + (check(args.root, args.consumer) if args.consumer else [])
    for line in bad:
        print(f"surface-check: {line}", file=sys.stderr)
    return 1 if bad else 0

if __name__ == "__main__":
    sys.exit(main())
