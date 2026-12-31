#!/usr/bin/env bash
# Symbolic microVM egress and launch-lifecycle contracts only. This does not exercise Docker or AWS.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"
mkdir -p target/formal-reports
RUN=$(mktemp -d "$ROOT/target/formal-reports/microvm-egress.XXXXXX")
echo "MicroVM egress reports: $RUN"
status=0
run_check() {
  local name=$1 result=0
  shift
  printf '%q ' "$@" >> "$RUN/commands.log"
  printf '\n' >> "$RUN/commands.log"
  "$@" > "$RUN/$name.log" 2>&1 || result=$?
  printf '%s: %s\n' "$name" "$result" | tee -a "$RUN/results.log"
  if [[ $result != 0 ]]; then
    cat "$RUN/$name.log" >&2
    status=1
  fi
  return "$result"
}
preflight_fail() {
  printf 'MicroVM offline preflight: %s\n' "$1" >&2
  printf 'Put Node v26.14.0 on PATH, then run bash scripts/setup_formal.sh on a network-enabled host to provision the remaining tools.\n' >&2
  exit 1
}

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) java_subdir=Contents/Home ;;
  Linux-x86_64) java_subdir=. ;;
  *) preflight_fail 'Supported formal platforms: Darwin arm64 and Linux x86_64.' ;;
esac
export JAVA_HOME="$ROOT/target/formal-tools/jdk-25.0.5+8/$java_subdir"
export PATH="$JAVA_HOME/bin:$PATH"
Q="$ROOT/tests/formal/node_modules/.bin/quint"
MODEL="$ROOT/tests/formal/microvm_egress.qnt"
APALACHE_VERSION=0.62.1
QUINT_HOME=${QUINT_HOME:-"$HOME/.quint"}
# The verifier runs Quint from a report directory, so keep the same absolute cache path.
[[ "$QUINT_HOME" = /* ]] || QUINT_HOME="$ROOT/$QUINT_HOME"
export QUINT_HOME
APALACHE="$QUINT_HOME/apalache-dist-$APALACHE_VERSION/apalache/bin/apalache-mc"

run_check node-version node --version && [[ $(cat "$RUN/node-version.log") == v26.14.0 ]] ||
  preflight_fail 'Node v26.14.0 is required on PATH.'
[[ -f "$Q" && -x "$Q" ]] || preflight_fail "Missing Quint launcher: $Q"
run_check quint-version "$Q" --version && [[ $(cat "$RUN/quint-version.log") == 0.33.0 ]] ||
  preflight_fail 'Quint 0.33.0 is required.'
[[ -f "$JAVA_HOME/bin/java" && -x "$JAVA_HOME/bin/java" ]] ||
  preflight_fail "Missing Java launcher: $JAVA_HOME/bin/java"
run_check java-version "$JAVA_HOME/bin/java" -XshowSettings:properties -version &&
  grep -Eq '^[[:space:]]*java\.runtime\.version = 25\.0\.5\+8-LTS[[:space:]]*$' "$RUN/java-version.log" ||
  preflight_fail 'Java runtime 25.0.5+8-LTS is required.'
[[ -f "$APALACHE" && -x "$APALACHE" ]] || preflight_fail "Missing Apalache launcher: $APALACHE"

run_check typecheck "$Q" typecheck "$MODEL"
run_check scenarios "$Q" test --backend typescript --seed 20261222 "$MODEL"

verify() {
  local name=$1 initial=$2 invariant=$3 bound=$4 expected=$5
  run_check "$name" node scripts/formal/verify_microvm_egress.cjs \
    "$Q" "$MODEL" "$initial" "$invariant" "$bound" "$expected" "$RUN/$name" "$APALACHE_VERSION" || :
}

# Eight transitions include two requests with a reset, or one with extra grants.
verify safety init safety 8 safe
# Breaking the negation of a permitted effect proves that effect reachable.
verify limited-read init noLimitedReadWitness 5 Good
verify explicit-read init noExplicitReadWitness 5 Good
verify full-write init noFullWriteWitness 5 Good

# Check each individual invariant against its corresponding fault. The first
# invariant has two controls because direct and relayed routes are distinct.
verify direct directInit noDisallowedDestination 3 DirectBypass
verify relay relayInit noDisallowedDestination 4 RelayBypass
verify private privateInit noPrivateDestination 4 PrivateAnswer
verify write writeInit writesAuthorized 4 UncheckedWrite
verify third-party thirdPartyInit noDisallowedThirdParty 4 UncheckedThirdParty
verify dns dnsInit noRejectedDns 3 EarlyDns
verify grant grantInit onlyUserGrants 2 UntrustedGrant
verify credentials credentialInit noAttachedCredentials 4 AttachCredential
verify charge chargeInit dnsCharged 3 UnchargedDns
LIFECYCLE_MODEL="$ROOT/tests/formal/microvm_lifecycle.qnt"
run_check lifecycle-typecheck "$Q" typecheck "$LIFECYCLE_MODEL"
run_check lifecycle-scenarios "$Q" test --backend typescript --seed 20261231 "$LIFECYCLE_MODEL"

verify_lifecycle() {
  local name=$1 initial=$2 invariant=$3 bound=$4 expected=$5
  run_check "$name" node scripts/formal/verify_microvm_lifecycle.cjs \
    "$Q" "$LIFECYCLE_MODEL" "$initial" "$invariant" "$bound" "$expected" "$RUN/$name" "$APALACHE_VERSION" || :
}

# Good model: all invariants hold, and each recovery, sweep, takeover, and
# unproven-identity path is reachable.
verify_lifecycle lifecycle-safety init safety 12 safe
verify_lifecycle lifecycle-success-reachable init noSuccessWitness 12 Good
verify_lifecycle lifecycle-recovered-reachable init noRecoveredWitness 7 Good
verify_lifecycle lifecycle-unconfirmed-reachable init noUnconfirmedWitness 7 Good
verify_lifecycle lifecycle-interrupt-reachable init noInterruptWitness 10 Good
verify_lifecycle lifecycle-flagged-reachable init noFlaggedWitness 14 Good
verify_lifecycle lifecycle-unproven-close-reachable init noUnprovenCloseWitness 11 Good
verify_lifecycle lifecycle-unreachable-close-reachable init noUnreachableCloseWitness 11 Good
verify_lifecycle lifecycle-sweep-reachable init noSweepWitness 10 Good
verify_lifecycle lifecycle-takeover-reachable init noTakeoverWitness 13 Good
verify_lifecycle lifecycle-hunt-before-confirm-reachable init noHuntBeforeConfirmWitness 6 Good
# Each mutant breaks one invariant, and the verifier checks the witnessed fault.
verify_lifecycle lifecycle-retry retryInit noRetryAfterUnknown 6 RetryLaunch
verify_lifecycle lifecycle-one-live retryInit atMostOneLiveVm 6 RetryLaunch
verify_lifecycle lifecycle-trust trustInit successNeedsTermination 10 TrustTerminate
verify_lifecycle lifecycle-write-order callFirstInit callAfterWrite 5 CallFirst
verify_lifecycle lifecycle-resume resumeInit workloadStartedOnce 10 ResumeWorkload
verify_lifecycle lifecycle-no-lock noLockInit exclusiveDriver 6 NoLock
verify_lifecycle lifecycle-close-with-vm closeWithVmInit closedLiveVmSweepable 12 CloseWithVm
verify_lifecycle lifecycle-early-close earlyCloseInit unprovenClosesOnlyAtDeadline 8 EarlyClose
verify_lifecycle lifecycle-hook-unproven hookUnprovenInit hooksOnlyProven 5 HookUnproven
verify_lifecycle lifecycle-sweep-skips-closed sweepSkipsInit closedLiveVmSweepable 8 SweepSkipsClosed
verify_lifecycle lifecycle-unreachable-clear unreachableClearInit unprovenCloseFlagsLiveVm 10 UnreachableClear
verify_lifecycle lifecycle-hunt-gated huntGatedInit unprovenHuntEnabled 5 HuntGated
verify_lifecycle lifecycle-close-on-match closeOnMatchInit unprovenCloseNoMatchedVm 11 CloseOnMatch
verify_lifecycle lifecycle-poll-without-start pollNoStartInit doneOnlyAfterStart 7 PollNoStart

printf 'Aggregate exit status: %s\n' "$status" | tee -a "$RUN/results.log"
exit "$status"
