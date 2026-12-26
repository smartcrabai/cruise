#!/usr/bin/env bash
# MicroVM mode must not continue a conversation saved by a host attempt.
# Needs the checksum-pinned jcode release and fails, never skips, without it.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
root=$PWD
# shellcheck source=scripts/lib/microvm_jcode.sh
source "$root/scripts/lib/microvm_jcode.sh"

require_commands cargo git python3 shasum tar
host=$(pinned_host_asset)

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
export XDG_DATA_HOME="$stage/data"
mkdir -p "$XDG_DATA_HOME"
install_fixture "$host"

# The fixture verifies the extracted executables against the same pins.
export MICROVM_JCODE_HOST="$stage/$host/$host"
cargo test --locked --all-features --lib \
  backend::jcode::step_conversation::tests::microvm:: -- --include-ignored --skip attempt_child --nocapture
