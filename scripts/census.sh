#!/usr/bin/env bash
# census [repo] (RC1 row 9; ORCH ROW9-GUARD + the shared pattern ORCH adopted 27 Dec 2026 08:08Z): no tracked
# text names a private deployment or a machine path. A fresh clone on another host must read nothing of this one.
# The two patterns are verbatim: the same two patterns hold in daloc, daloc-frontend and diorama; change all three together.
#   deployment_name  case-insensitive: a consumer's numbered deployment, k8sN / k8s-N (one or more digits), an env id;
#   host_path        case-sensitive: a home directory, the local host name, k3s's node directory, the lanes'
#                    work, key and archive directories, the shared /tmp work tree.
# Every hit is named file:line only (never the line's text) and the census fails. `.env*` files are skipped, and
# so is this file (the verbatim patterns name what they refuse).
set -u
cd "${1:-$(dirname "${BASH_SOURCE[0]}")/..}" || exit 2
deployment_name='daloc-k8s[0-9]+|\bk8s-?[0-9]+\b|daloc-env-[a-z0-9]+'
host_path='/home/[a-z_][a-z0-9_-]*/|localhost\.localdomain|/var/lib/rancher|daloc-work/|\.daloc/keys|daloc-archive|/tmp/opencode'
skip=(':!.env*' ':!**/.env*' ':!scripts/census.sh')
fail=0
for rule in deployment_name host_path; do
  case=-i; [ $rule = host_path ] && case=
  hits=$(git grep -nI $case -E "${!rule}" -- . "${skip[@]}" 2>/dev/null | cut -d: -f1,2)
  if [ -n "$hits" ]; then
    echo "census: FAIL: $rule: $(echo "$hits" | wc -l) tracked line(s):" >&2
    echo "$hits" | sed 's/^/  /' >&2
    fail=1
  fi
done
[ $fail = 0 ] && echo "census: 0 deployment names, 0 host paths in $(git ls-files | wc -l) tracked files"
exit $fail
