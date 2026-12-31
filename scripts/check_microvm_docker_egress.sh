#!/usr/bin/env bash
# Explicit Linux-container C3 check. Does not exercise AWS or the jcode launcher.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
if (( $# > 1 )); then
    echo "Usage: $0 [path-to-linux-cruise-lib-test]" >&2
    exit 2
fi
driver=${1:-${CRUISE_MICROVM_DOCKER_DRIVER:-}}
if [[ -z "$driver" ]]; then
    echo 'Pass a compatible Linux test executable or set CRUISE_MICROVM_DOCKER_DRIVER.' >&2
    echo 'In a Linux environment compatible with the Docker relay container, build it with cargo test --locked --features microvm-experimental --lib --no-run.' >&2
    exit 1
fi
command -v docker >/dev/null || { echo 'Docker CLI is required' >&2; exit 1; }
command -v python3 >/dev/null || { echo 'python3 is required' >&2; exit 1; }
exec python3 "$root/tests/fixtures/microvm_egress/driver.py" "$driver"
