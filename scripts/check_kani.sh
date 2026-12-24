#!/usr/bin/env bash
# Prove the `#[kani::proof]` harnesses of the library with the pinned Kani, installing it
# when it is missing. The feature adds the Linux-only proxy address checks.
set -euo pipefail
cd "$(dirname "$0")/.."
version=0.69.0
if [[ $(cargo kani --version 2>/dev/null) != "Kani Rust Verifier $version "* ]]; then
  cargo install --locked kani-verifier --version "$version"
  cargo kani setup
fi
cargo kani --lib --features jcode-bubblewrap --output-format terse
