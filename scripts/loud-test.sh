#!/usr/bin/env bash
# scripts/loud-test.sh - the law of scripts/loud.sh, on planted scripts: a
# function whose last test fails, a command failing inside a function, and a
# top-level failing command each stop the script and name the line and
# command; a failing `step` is named and counted and the gate goes on; an
# empty grep feeding a loop through `< <(...)` stops nothing and prints
# nothing.
set -uo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0
all_match() { # all_match <text> <regexes, one per line>: every one matches a line
    local want
    while IFS= read -r want; do
        grep -qE "$want" <<<"$1" || return 1
    done <<<"$2"
}
law() { # law <name> <body> <want rc> <want stderr regexes (one per line, each must match), or - for empty>
    printf 'source %q\n%s\n' "$here/loud.sh" "$2" > "$tmp/$1.sh"
    out=$(bash "$tmp/$1.sh" 2>&1 >/dev/null); rc=$?
    if [ "$rc" != "$3" ]; then echo "loud: $1: rc $rc, want $3" >&2; fail=1; fi
    if [ "$4" = - ]; then
        if [ -n "$out" ]; then echo "loud: $1: printed '$out', want nothing" >&2; fail=1; fi
    elif ! all_match "$out" "$4"; then echo "loud: $1: printed '$out', want /$4/" >&2; fail=1; fi
}
law function-tail 'f() { for x in /none/a; do [ -f "$x" ] && echo found; done; }
f
echo after' 1 '^FAIL: function-tail\.sh:3: `\[ -f "\$x" \]` exited 1'
law function-middle 'g() {
    false
    echo after
}
g' 1 '^FAIL: function-middle\.sh:3: `false` exited 1'
law top-level 'x=1
false
echo after' 1 '^FAIL: top-level\.sh:3: `false` exited 1'
law step-names 'fail=0
step bash -c "exit 3"
step true
echo "fail=$fail" >&2
exit 0' 0 "^FAIL: step 'bash -c exit 3' exited 3"$'\n'"fail=1$"
law empty-procsub 'while read -r l; do echo "$l"; done < <(grep zzz /dev/null)
exit 0' 0 -
if [ "$fail" = 0 ]; then echo "loud: a stopped gate names its line and command; a failing step is named and counted; an empty < <(grep) stops nothing"; fi
exit "$fail"
