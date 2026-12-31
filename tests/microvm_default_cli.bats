#!/usr/bin/env bats

# Pass an ordinary default build to catch features accidentally enabled by
# default, or a --no-default-features build to verify the explicit off path.
setup() {
  [[ -x "${CRUISE_BIN:-}" ]] || { echo 'Set CRUISE_BIN to the feature-off cruise-runtime' >&2; return 1; }
  cruise_bin="$(cd "$(dirname "$CRUISE_BIN")" && pwd)/$(basename "$CRUISE_BIN")"
  while IFS= read -r key; do
    case "$key" in
      CRUISE_GUARD_*|CRUISE_JCODE_SHELL_DENY) ;;
      *) unset "$key" ;;
    esac
  done < <(compgen -e CRUISE_)
  export HOME="$BATS_TEST_TMPDIR/home"
  export XDG_CONFIG_HOME="$BATS_TEST_TMPDIR/config"
  export XDG_DATA_HOME="$BATS_TEST_TMPDIR/data"
  export XDG_STATE_HOME="$BATS_TEST_TMPDIR/state"
  export XDG_CACHE_HOME="$BATS_TEST_TMPDIR/cache"
  export XDG_RUNTIME_DIR="$BATS_TEST_TMPDIR/runtime"
  export CRUISE_DISABLE_NOTIFICATIONS=1 CRUISE_DISABLE_HERDR=1 CRUISE_UI_LANGUAGE=en
  export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_COUNT=0
  export LC_ALL=C NO_COLOR=1
  unset HERDR_ENV GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_INDEX_FILE GIT_OBJECT_DIRECTORY
  mkdir -p "$HOME" "$XDG_RUNTIME_DIR" "$BATS_TEST_TMPDIR/work"
  cd "$BATS_TEST_TMPDIR/work"
}

# Compare names, not Clap's copy, alignment, or declaration order.
command_names() {
  awk '/^Commands:$/ { commands = 1; next }
    commands && /^[^[:space:]]/ { exit }
    commands && /^  [^[:space:]]/ { print $1 }' | sort
}

assert_commands() {
  diff -u <(printf '%s\n' "$@" | sort) <(printf '%s\n' "$output" | command_names)
}

@test "feature-off runtime exposes only the established public and internal commands" {
  run "$cruise_bin" --help
  [ "$status" -eq 0 ]
  assert_commands plan draft run fix-model tell list manager diff clean usage config exec ssh \
    daemon webui update install workflow trust docs help

  run "$cruise_bin" exec --help
  [ "$status" -eq 0 ]
  [[ "$output" == *'Usage: cruise exec'* ]]

  run "$cruise_bin" --version
  [ "$status" -eq 0 ]
  [[ "$output" =~ ^cruise\ [0-9]+\.[0-9]+\.[0-9]+ ]]

  run "$cruise_bin" internal --help
  [ "$status" -eq 0 ]
  # The unrelated Linux Bubblewrap feature can add its own relay.
  local -a optional_commands=()
  if [[ "$(uname -s)" == Linux ]] && grep -qx 'jcode-relay' <<<"$(printf '%s\n' "$output" | command_names)"; then
    optional_commands+=(jcode-relay)
  fi
  assert_commands jcode-pre-tool acp-tools daemon-serve sync-base sync-review-head \
    tdd-ledger-snapshot report-check e2e-baseline e2e-guard finish-conflict-commit push-after-sync \
    clear-ci-followup capture-ci-followup finish-ci-followup rerun-unacquired-ci \
    premise-check premise-record premise-ci-passed interrogate-baseline interrogate-filter \
    evidence-prepare evidence-validate evidence-refresh-check evidence-republish help \
    ${optional_commands[@]+"${optional_commands[@]}"}

  for command in microvm-egress microvm-isolation microvm-bridge microvm-guest \
    microvm-serve microvm-connect microvm-namespace; do
    run "$cruise_bin" internal "$command"
    [ "$status" -eq 2 ]
    [[ "$output" == *"unrecognized subcommand '$command'"* ]]
  done
}

@test "feature-off Exec still runs a command step in the invoking workspace" {
  # Exec needs a resolvable HEAD. This is a standalone repo under Bats' temp
  # directory, not the checkout or one of its worktrees.
  git init -q -b main
  git -c user.name='Cruise Fixture' -c user.email=fixture@example.invalid \
    -c commit.gpgsign=false commit --allow-empty -qm fixture
  cat > workflow.yaml <<'YAML'
steps:
  write:
    command: printf '%s\n' feature-off-exec > exec-result
YAML
  run "$cruise_bin" daemon start --port 0
  [ "$status" -eq 0 ]
  daemon_started=1

  run "$cruise_bin" exec --config workflow.yaml </dev/null
  [ "$status" -eq 0 ]
  [ "$(cat exec-result)" = feature-off-exec ]
}

teardown() {
  if [[ "${daemon_started:-}" == 1 ]]; then
    "$cruise_bin" daemon stop --force >/dev/null 2>&1
  fi
}
