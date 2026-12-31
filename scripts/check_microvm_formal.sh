#!/usr/bin/env bash
# This Alloy suite does not require Quint, Apalache, or a production daemon.
set -euo pipefail
if ! node_version=$(node --version 2>/dev/null); then
    echo 'MicroVM formal checks require Node.js v26.14.0 on PATH (node --version failed).' >&2
    exit 1
fi
if [[ "$node_version" != v26.14.0 ]]; then
    printf 'MicroVM formal checks require Node.js v26.14.0, found %s.\n' "$node_version" >&2
    exit 1
fi
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
exec bash "$root/scripts/formal/run_pinned_alloy.sh" tests/formal/microvm_policy.als microvm-policy --cache-only
