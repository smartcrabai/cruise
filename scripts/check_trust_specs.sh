#!/usr/bin/env bash
# Directory trust gate: Quint model and production behavior. No credentials required.
set -uo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT" || exit 1
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64|Linux-x86_64) ;;
  *) echo 'BLOCKED: trust specs require the supported formal toolchain and POSIX fixtures' >&2; exit 1 ;;
esac
mkdir -p target/formal-reports
RUN=$(mktemp -d "$ROOT/target/formal-reports/trust.XXXXXX")
status=0
run_check() {
  local name=$1
  shift
  echo "== $name"
  printf '%q ' "$@" >> "$RUN/commands.log"
  printf '\n' >> "$RUN/commands.log"
  "$@" > "$RUN/$name.log" 2>&1
  local result=$?
  cat "$RUN/$name.log"
  printf '%s: %s\n' "$name" "$result" >> "$RUN/results.log"
  if [[ $result != 0 ]]; then status=1; fi
  return 0
}
run_check setup bash scripts/setup_formal.sh
if [[ $status != 0 || ! -f target/formal-tools/env.sh ]]; then
  echo 'BLOCKED: pinned toolchain setup failed, not a passing cached check' | tee -a "$RUN/results.log"
  exit 1
fi
# shellcheck disable=SC1091
source target/formal-tools/env.sh
Q="$ROOT/tests/formal/node_modules/.bin/quint"
MODEL=tests/formal/trust.qnt
run_check quint-typecheck "$Q" typecheck "$MODEL"
run_check quint-test "$Q" test "$MODEL" --backend typescript --seed 205 --out-itf "$RUN/test_{test}_{seq}.itf.json"
run_check quint-simulation "$Q" run --seed 205 --max-samples 20000 --max-steps 8 --invariant safety --backend typescript "$MODEL"
# A writer acting between check and launch is the documented residual gap; the
# model must keep showing it.
# shellcheck disable=SC2016
run_check quint-concurrent-writer-violates bash -c '
  output=$("$1" run --seed 205 --max-samples 20000 --max-steps 8 --step stepWithWriter --invariant safety --backend typescript "$2" 2>&1)
  result=$?
  printf "%s\n" "$output"
  [[ $result != 0 && $output == *"Invariant violated"* ]]' _ "$Q" "$MODEL"
# shellcheck disable=SC2016
run_check quint-verify bash -c 'cd "$1" && exec node "$2" "$3" "$4" trust 6 "$5"' _ "$RUN" "$ROOT/scripts/formal/verify_quint.cjs" "$Q" "$ROOT/$MODEL" "$RUN/counterexample.itf.json"
run_check gate-unit-contracts cargo +1.99.1 test --locked --all-features --lib trust::
run_check entry-point-tests cargo +1.99.1 test --locked --all-features --test trust_gate --test trust_spawn_sites
printf 'Aggregate exit status: %s\n' "$status" | tee -a "$RUN/results.log"
echo "Directory trust reports: $RUN"
exit "$status"
