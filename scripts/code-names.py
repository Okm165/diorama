#!/usr/bin/env python3
"""No component names a concrete chain or venue outside the adapter that
speaks its wire: the configuration names them (`[chains.<name>]`,
`[venue.<name>] protocol`), the code serves whichever a unit's rows say.

Reads production Rust code (comments, `*tests.rs` files and everything from a
column-0 `#[cfg(test)]` on are not code paths), and refuses an identifier or
string naming a chain or venue, except in:

  * an adapter's own files (`scripts/code-names.allow`, section `adapter`):
    the one place a protocol's wire is spoken;
  * a path the restructure has not reached yet (section `pending`, each line
    with the step that removes it): the list only shrinks.

Usage: scripts/code-names.py [repo root]. Exit 1 with one line per hit.
"""
import os
import re
import sys

ROOT = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NAMES = re.compile(r"hyperliquid|hypercore|hyperevm|hyper_evm|lighter|mainnet|ethereum|zklighter", re.IGNORECASE)


def allowed():
    """The allow file's sections: path prefix -> reason."""
    sections = {"adapter": {}, "pending": {}}
    section = None
    with open(os.path.join(ROOT, "scripts/code-names.allow"), encoding="utf-8") as f:
        for raw in f:
            line = raw.split("#", 1)[0].rstrip()
            if not line.strip():
                continue
            if line.startswith("[") and line.endswith("]"):
                section = line[1:-1]
                continue
            path, _, reason = line.partition("|")
            sections[section][path.strip()] = reason.strip()
    return sections


def code_lines(path):
    """The production code lines of a Rust file, comments stripped."""
    with open(path, encoding="utf-8") as f:
        for number, line in enumerate(f, 1):
            if line.startswith("#[cfg(test)]"):
                return
            code = line.split("//", 1)[0]
            if code.strip():
                yield number, code


def main():
    sections = allowed()
    prefixes = list(sections["adapter"]) + list(sections["pending"])
    hits = []
    used = set()
    for base in ("crates", "bins"):
        for dirpath, dirnames, files in os.walk(os.path.join(ROOT, base)):
            dirnames[:] = [d for d in dirnames if d not in ("target", "tests", "fixtures")]
            for name in sorted(files):
                if not name.endswith(".rs") or name.endswith("tests.rs"):
                    continue
                path = os.path.relpath(os.path.join(dirpath, name), ROOT)
                match = next((p for p in prefixes if path.startswith(p)), None)
                for number, code in code_lines(os.path.join(ROOT, path)):
                    if NAMES.search(code):
                        if match:
                            used.add(match)
                        else:
                            hits.append(f"{path}:{number}: {code.strip()[:120]}")
    for hit in hits:
        print(f"FAIL: a concrete chain or venue named outside its adapter: {hit}", file=sys.stderr)
    stale = [p for p in sections["pending"] if p not in used]
    for path in stale:
        print(f"FAIL: scripts/code-names.allow lists `{path}` as pending but it names nothing: drop the line", file=sys.stderr)
    if hits or stale:
        sys.exit(1)
    print(f"code names clean: {len(sections['adapter'])} adapter paths, {len(sections['pending'])} pending")


main()
