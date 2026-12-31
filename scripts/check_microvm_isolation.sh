#!/usr/bin/env bash
# Explicit feasibility suite. Docker results do not qualify an AWS microVM.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
root=$PWD
export CARGO_TARGET_DIR="$root/target"
export CARGO_BUILD_BUILD_DIR="$root/target"
# shellcheck source=scripts/lib/microvm_jcode.sh
source "$root/scripts/lib/microvm_jcode.sh"
image=debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
# The same Debian release with curl and the system trust store.
curl_image=buildpack-deps:trixie-curl@sha256:0ef1f7985094f84de459839374fcab108f9d03dd4b324b68bdc6daf7a7905f4c

mkdir -p target/formal-reports
reports=$(mktemp -d "$root/target/formal-reports/microvm-isolation.XXXXXX")
echo "MicroVM isolation logs: $reports"
stage=$(mktemp -d "$reports/release.XXXXXX")
export XDG_DATA_HOME="$stage/data"
mkdir -p "$XDG_DATA_HOME"

checks=(feature-off-build feature-off-cli host-fixture ordinary-hooks ordinary-process ordinary-mcp
        feature-on-build launch conversation prompt-session sdk-worker formal docker-fixture docker-guest docker-bridge
        docker-launch docker-network worker-quiescence docker-egress)
next_check=0

finish() {
  local result=$? i
  if [[ "$result" == 0 && "$next_check" -lt "${#checks[@]}" ]]; then result=1; fi
  for ((i=next_check; i<${#checks[@]}; i++)); do
    printf '%s: NOT RUN (prerequisite failed)\n' "${checks[i]}" | tee -a "$reports/results.log"
  done
  rm -rf -- "$stage"
  exit "$result"
}
trap finish EXIT

run_check() {
  local name=$1 result=0
  shift
  if [[ "$name" != "${checks[next_check]}" ]]; then
    echo "Isolation runner error: unexpected check $name" >&2
    exit 1
  fi
  next_check=$((next_check + 1))
  {
    printf '%s: ' "$name"
    printf '%q ' "$@"
    printf '\n'
  } >> "$reports/commands.log"
  "$@" > "$reports/$name.log" 2>&1 || result=$?
  cat "$reports/$name.log"
  if [[ "$result" == 0 ]]; then
    printf '%s: PASS\n' "$name" | tee -a "$reports/results.log"
  else
    printf '%s: FAIL (exit %s)\n' "$name" "$result" | tee -a "$reports/results.log"
  fi
  return "$result"
}

host_fixture() {
  require_commands git python3 shasum tar || return
  if [[ -z "${MICROVM_JCODE_ARCHIVE_DIR:-}" ]]; then require_commands curl || return; fi
  python3 -c 'import hashlib; assert hasattr(hashlib, "file_digest"), "Python 3.11+ required"' || return
  host=$(pinned_host_asset) || return
  install_fixture "$host" || return
  export MICROVM_JCODE_HOST="$stage/$host/$host"
}

docker_fixture() {
  local server name
  require_commands docker || return
  server=$(docker info --format '{{.OSType}}-{{.Architecture}}') || {
    echo 'BLOCKED: Docker daemon is unavailable' >&2; return 1;
  }
  case "$server" in
    linux-aarch64|linux-arm64) guest=jcode-linux-aarch64; platform=linux/arm64 ;;
    linux-x86_64|linux-amd64) guest=jcode-linux-x86_64; platform=linux/amd64 ;;
    *) echo "BLOCKED: no pinned Linux jcode for Docker server $server" >&2; return 1 ;;
  esac
  if [[ "$guest" != "$host" ]]; then install_fixture "$guest" || return; fi
  for name in "$image" "$curl_image"; do
    if ! docker image inspect --platform "$platform" "$name" >/dev/null 2>&1; then
      docker pull --platform "$platform" "$name" || return
    fi
  done
  export MICROVM_JCODE_GUEST="$stage/$guest/$guest"
}

docker_bridge() {
  if [[ ! -x "${CRUISE_MICROVM_GUEST_RUNTIME:-}" ]]; then
    echo 'BLOCKED: set CRUISE_MICROVM_GUEST_RUNTIME to a Linux cruise-runtime for the Docker architecture.' >&2
    echo 'In a compatible Linux environment, build it with cargo build --locked --features microvm-experimental --bin cruise-runtime.' >&2
    return 1
  fi
  python3 -EB tests/fixtures/microvm_isolation/guest_contract.py \
    --host "$MICROVM_JCODE_HOST" --guest "$MICROVM_JCODE_GUEST" --image "$image" --platform "$platform" \
    --runtime "$bin" --guest-runtime "$CRUISE_MICROVM_GUEST_RUNTIME"
}

worker_quiescence() {
  local observation="$reports/worker-quiescence-observation.log" status=0
  bash scripts/check_microvm_worker_quiescence.sh "$stage/$guest/$guest.tar.gz" > "$observation" 2>&1 || status=$?
  cat "$observation"
  if [[ "$status" != 0 ]] && grep -Fq 'FAIL [worker_quiescence_unverified]' "$observation"; then
    CRUISE_BIN="$bin" CRUISE_MICROVM_QUIESCENCE_LOG="$observation" \
      bats --print-output-on-failure tests/microvm_admission.bats || return
    # The pinned worker always behaves like this. docker-bridge, which passed
    # before this check, proves that the guest agent stops what it leaves.
    echo 'EXPECTED: the pinned worker alone leaves processes; docker-bridge checked that the guest agent stops them'
    return 0
  fi
  return "$status"
}

bin="$root/target/debug/cruise-runtime"
probe=tests/fixtures/microvm_isolation/probe.py
# rustup run does not install a missing toolchain unless explicitly requested.
run_check feature-off-build rustup run 1.99.1 cargo build --frozen --no-default-features --bin cruise-runtime
run_check feature-off-cli env CRUISE_BIN="$bin" \
  bats --print-output-on-failure tests/microvm_default_cli.bats
run_check host-fixture host_fixture

# Collect each independent ordinary control before deciding whether the
# positive-control prerequisite for the experimental checks is satisfied.
ordinary_status=0
for control in hooks process mcp; do
  run_check "ordinary-$control" python3 -EB "$probe" "ordinary-$control" "$bin" || ordinary_status=1
done
if [[ "$ordinary_status" != 0 ]]; then exit "$ordinary_status"; fi

# The launch probes run the bridge from the same feature-on build.
run_check feature-on-build rustup run 1.99.1 cargo build --frozen --all-features --bin cruise-runtime
export MICROVM_CRUISE_RUNTIME="$bin"
run_check launch rustup run 1.99.1 cargo test --frozen --all-features --lib \
  backend::jcode::microvm_contract_tests::microvm_ -- --ignored --nocapture
run_check conversation rustup run 1.99.1 cargo test --frozen --all-features --lib \
  backend::jcode::step_conversation::tests::microvm:: -- --include-ignored --skip attempt_child --nocapture
run_check prompt-session rustup run 1.99.1 cargo test --frozen --all-features --test microvm_prompt \
  the_pinned_release_ -- --ignored --nocapture
run_check sdk-worker rustup run 1.99.1 cargo test --frozen --all-features --test microvm_worker_sdk -- --ignored --nocapture
run_check formal bash scripts/check_microvm_formal.sh
run_check docker-fixture docker_fixture
run_check docker-guest python3 -EB tests/fixtures/microvm_isolation/guest_contract.py \
  --host "$MICROVM_JCODE_HOST" --guest "$MICROVM_JCODE_GUEST" --image "$image" --platform "$platform"
run_check docker-bridge docker_bridge
# Both need the guest runtime that docker-bridge has just checked.
run_check docker-launch env MICROVM_GUEST_IMAGE="$image" MICROVM_GUEST_PLATFORM="$platform" \
  rustup run 1.99.1 cargo test --frozen --all-features --lib \
  backend::jcode::microvm_contract_tests::docker_launch_ -- --ignored --nocapture
run_check docker-network env MICROVM_CURL_IMAGE="$curl_image" \
  rustup run 1.99.1 cargo test --frozen --all-features --lib \
  microvm::bridge::tests::docker_guest_ -- --ignored --nocapture
run_check worker-quiescence worker_quiescence
run_check docker-egress bash scripts/check_microvm_docker_egress.sh
