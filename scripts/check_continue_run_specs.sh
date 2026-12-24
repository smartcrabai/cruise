#!/usr/bin/env bash
# Continuing a failed jcode attempt: Quint model and production behavior.
# The design must hold, and each weakened variant must show its violation.
# No credentials, external model calls, or locally installed agent CLIs required.
set -uo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT" || exit 1
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64|Linux-x86_64) ;;
  *) echo 'BLOCKED: continuation specs require the supported formal toolchain' >&2; exit 1 ;;
esac
mkdir -p target/formal-reports
RUN=$(mktemp -d "$ROOT/target/formal-reports/continue-run.XXXXXX")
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
MODEL=tests/formal/continue_run.qnt
run_check quint-typecheck "$Q" typecheck "$MODEL"

# simulate <module> <invariant> <ok|violation>
simulate() {
  local out result got=ok
  out=$(NO_COLOR=1 "$Q" run "$MODEL" --main="$1" --invariant="$2" --backend=typescript \
    --seed=57 --max-samples=20000 --max-steps=20 --verbosity=1 2>&1)
  result=$?
  [[ $result != 0 ]] && got=error
  grep -q '\[violation\]' <<< "$out" && got=violation
  printf '%s %s expected=%s got=%s\n' "$1" "$2" "$3" "$got" | tee -a "$RUN/results.log"
  if [[ $got != "$3" ]]; then
    printf '%s\n' "$out" | tail -20
    status=1
  fi
}
simulate planB safety ok
# Reachability: a continuation is sent, and a read-only failure still switches.
simulate planB neverContinuesAfterEffect violation
simulate planB neverSwitchesWithoutEffect violation
simulate today firstNeverResent violation
simulate today noOverlapWithCommand violation
simulate forgetsMark firstNeverResent violation
simulate looseAllowlist firstNeverResent violation
simulate noReap noOverlapWithCommand violation
simulate ignoresRuntimeExit noOverlapWithCommand violation
simulate fallsBackToResend stopsWhenUnusable violation
simulate fallsBackToResend firstNeverResent violation
simulate losesReadOnly readOnlyNeverWrites violation
simulate ignoresCancel noRunAfterCancel violation
run_check quint-verify node scripts/formal/verify_quint.cjs "$Q" "$MODEL" planB 12 "$RUN/counterexample.itf.json"

# The worker and the step executor against a fake jcode harness.
run_check continuation-tests cargo +1.99.1 test --locked --all-features --lib -- \
  backend::jcode:: an_unconfirmed_stop
printf 'Aggregate exit status: %s\n' "$status" | tee -a "$RUN/results.log"
echo "Continuation reports: $RUN"
exit "$status"
