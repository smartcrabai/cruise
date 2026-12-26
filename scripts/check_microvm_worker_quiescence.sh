#!/usr/bin/env bash
# Checks the pinned release's worker behavior, not full Cruise isolation.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
if [[ $# != 1 || ! -f $1 ]]; then
    echo "Usage: $0 /path/to/pinned-jcode-linux-archive.tar.gz" >&2
    exit 2
fi
server=$(docker info --format '{{.OSType}}-{{.Architecture}}')
case "$server" in
    linux-aarch64|linux-arm64)
        asset=jcode-linux-aarch64
        files=("$asset") ;;
    linux-x86_64|linux-amd64)
        asset=jcode-linux-x86_64
        files=("$asset" "$asset.bin") ;;
    *) echo "Unsupported Docker server: $server" >&2; exit 1 ;;
esac
digest=$(awk -v name="$asset.tar.gz" '$2 == name { print $1 }' \
  "$root/tests/fixtures/microvm_isolation/jcode.sha256")
actual=$(shasum -a 256 < "$1")
[[ ${actual%% *} == "$digest" ]] || { echo "jcode v1.11.7 archive checksum mismatch" >&2; exit 1; }

mkdir -p "$root/target/formal-reports"
stage=$(mktemp -d "$root/target/formal-reports/microvm-worker.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
tar -xzf "$1" -C "$stage" "${files[@]}"
COPYFILE_DISABLE=1 tar -cf - -C "$stage" "${files[@]}" \
    -C "$root/tests/fixtures/microvm_isolation" worker_quiescence.sh |
    docker run --rm -i --network none --read-only --tmpfs /fixture:exec --cap-drop ALL \
        --security-opt no-new-privileges --env HOME=/fixture --env JCODE_NO_TELEMETRY=1 \
        --env HTTP_PROXY= --env http_proxy= --env HTTPS_PROXY= --env https_proxy= \
        --env FTP_PROXY= --env ftp_proxy= --env ALL_PROXY= --env all_proxy= \
        --env NO_PROXY= --env no_proxy= \
        debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 \
        sh -ec 'tar --no-same-owner -xf - -C /fixture; exec timeout 25s sh /fixture/worker_quiescence.sh "$1"' sh "$asset" > "$stage/observation" || {
    cat "$stage/observation" >&2
    echo 'BLOCKED: could not obtain a complete worker quiescence observation' >&2
    exit 2
}
python3 "$root/tests/fixtures/microvm_isolation/worker_quiescence.py" < "$stage/observation"
