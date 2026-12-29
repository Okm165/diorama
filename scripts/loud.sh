# scripts/loud.sh - sourced by a gate script: `set -Eeuo pipefail`, and a stop
# names itself. A command whose failure `set -e` stops on prints
# `FAIL: <script>:<line>: `<command>` exited <rc>` before the exit, never a
# silent stop.
#
# Decided: a stop names itself, because a check's shape alone can stop a gate
# with no message (`[ -f "$f" ] && bad ...` as a function's last statement
# returns 1 when the file is absent). Rejected: plain `set -e`, trusting every
# check's shape. The trap reports from the script's own shell
# only (functions included, by -E): a grep feeding a loop through `< <(...)`
# that matches nothing fails in its subshell and stops nothing. Wrong if a gate
# relies on a subshell's failure stopping it; that is a check, written as one.
set -Eeuo pipefail
# step <command...>: run a sub-check and go on; its failure is named (`FAIL:
# step '<command>' exited <rc>`) and sets the gate's `fail=1`, never only
# counted: a sub-check that stops with no message of its own still reads as
# which one.
step() {
    local rc=0
    "$@" || rc=$?
    if [ "$rc" -ne 0 ]; then
        echo "FAIL: step '$*' exited $rc" >&2
        fail=1
    fi
}
trap 'loud_rc=$?; if [ "$BASHPID" = "$$" ]; then echo "FAIL: ${0##*/}:$LINENO: \`$BASH_COMMAND\` exited $loud_rc, an unchecked failure stopped the gate" >&2; fi' ERR
