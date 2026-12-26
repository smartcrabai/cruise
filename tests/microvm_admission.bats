#!/usr/bin/env bats

setup() {
  [[ -x "${CRUISE_BIN:-}" ]] || { echo 'Set CRUISE_BIN to the feature-on runtime' >&2; return 1; }
  [[ -f "${CRUISE_MICROVM_QUIESCENCE_LOG:-}" ]] || {
    echo 'Provide the observed Docker quiescence failure from check_microvm_isolation.sh' >&2
    return 1
  }
  grep -Fq 'FAIL [worker_quiescence_unverified]' "$CRUISE_MICROVM_QUIESCENCE_LOG" || {
    echo 'This contract requires a live-process or late-effect observation, not a failed fixture setup' >&2
    return 1
  }
  mkdir -p "$BATS_TEST_TMPDIR/home" "$BATS_TEST_TMPDIR/work"
  cat > "$BATS_TEST_TMPDIR/launch-canary" <<'SH'
#!/bin/sh
printf 'launched\n' > "$HOME/launch-marker"
exit 99
SH
  chmod +x "$BATS_TEST_TMPDIR/launch-canary"
}

@test "a worker that continues after timeout cannot admit an isolated launch" {
  local runtime
  runtime="$(cd "$(dirname "$CRUISE_BIN")" && pwd)/$(basename "$CRUISE_BIN")"
  cd "$BATS_TEST_TMPDIR/work"
  run env -i PATH="$PATH" HOME="$BATS_TEST_TMPDIR/home" LC_ALL=C NO_COLOR=1 \
    XDG_CONFIG_HOME="$BATS_TEST_TMPDIR/config" XDG_DATA_HOME="$BATS_TEST_TMPDIR/data" \
    XDG_STATE_HOME="$BATS_TEST_TMPDIR/state" XDG_CACHE_HOME="$BATS_TEST_TMPDIR/cache" \
    CRUISE_JCODE_CLI_PATH="$BATS_TEST_TMPDIR/launch-canary" \
    "$runtime" internal microvm-isolation
  [ "$status" -ne 0 ]
  grep -Eqi 'microvm' <<< "$output"
  grep -Eqi 'worker|bash' <<< "$output"
  grep -Eqi 'quiescen|timeout|deadline' <<< "$output"
  grep -Fq '[worker_quiescence_unverified]' <<< "$output"
  [ ! -e "$BATS_TEST_TMPDIR/home/launch-marker" ]
}
