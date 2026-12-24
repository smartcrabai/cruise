#!/usr/bin/env bash
# Replay seeded traces of a Quint model against the production code it describes.
# The argument is the full name of an ignored library test. Needs the packages of
# tests/formal and Rust 1.99.1; QUINT_VERBOSE=1 prints every step.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PATH="$PWD/scripts/formal/bin:$PATH" NO_COLOR=1
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo +1.99.1 test --locked --all-features --lib -- --ignored --exact --nocapture "$1" 2>&1 | tee "$log"
# A renamed test would otherwise pass without replaying anything.
grep -q 'test result: ok. 1 passed' "$log"
