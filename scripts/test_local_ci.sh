#!/usr/bin/env bash
# Run Cruise's verification jobs locally without uploading or publishing artifacts.
set -uo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT" || exit 1
# Browser and Action fixtures launch this checkout's target/debug/cruise-runtime.
export CARGO_TARGET_DIR="$ROOT/target" CARGO_BUILD_BUILD_DIR="$ROOT/target"
unset WEBUI_BDD_BIN

usage() {
  cat <<'EOF'
Usage: bash scripts/test_local_ci.sh [--jcode-bubblewrap] [--prompt-eval] [--self-test-run-check]

Runs the deterministic CI checks on the current Linux x86_64 or macOS arm64 host.
--jcode-bubblewrap runs the Linux-only branch-specific smoke with a synthetic provider.
--prompt-eval calls paid providers. It requires
  CRUISE_PROMPT_EVAL_MODEL, CRUISE_PROMPT_EVAL_JUDGE_MODEL, and
  ANTHROPIC_API_KEY and/or OPENAI_API_KEY; use it only after explicit approval.
--self-test-run-check runs only the helper failure-propagation regression.
EOF
}

run_jcode=0
run_prompt_eval=0
run_check_self_test=0
while (($#)); do
  case "$1" in
    --jcode-bubblewrap) run_jcode=1 ;;
    --prompt-eval) run_prompt_eval=1 ;;
    --self-test-run-check) run_check_self_test=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

if ((run_check_self_test == 0)); then
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64|Darwin-arm64) ;;
    *)
      echo "Unsupported host for the complete local suite: $(uname -s)-$(uname -m)." >&2
      echo 'Run Windows CI locally on a native Windows runner: python scripts/ci_cargo_test.py; python scripts/test_update_smoke.py --build; bash scripts/test_action_config_install.sh (see AGENTS.md).' >&2
      exit 2
      ;;
  esac
  if ((run_jcode)) && [[ $(uname -s) != Linux ]]; then
    echo '--jcode-bubblewrap requires Linux.' >&2
    exit 2
  fi

  required=(cargo rustup python3 node bun git curl tar jq bats expect docker taplo dist gh actionlint)
  missing=()
  for command in "${required[@]}"; do
    command -v "$command" >/dev/null 2>&1 || missing+=("$command")
  done
  if ! cargo-nextest --version 2>/dev/null | grep -q '^cargo-nextest 0\.9\.152 '; then
    missing+=(cargo-nextest-0.9.152)
  fi
  if ! python3 -c 'import yaml' 2>/dev/null; then
    missing+=(PyYAML)
  fi
  if command -v actionlint >/dev/null 2>&1 && [[ $(actionlint -version 2>/dev/null | head -n 1) != 1.7.7 ]]; then
    missing+=(actionlint-1.7.7)
  fi
  if command -v dist >/dev/null 2>&1 && [[ $(dist --version 2>/dev/null) != 'cargo-dist 0.31.0' ]]; then
    missing+=(cargo-dist-0.31.0)
  fi
  required_files=(Dockerfile .dockerignore scripts/test_docker_config.sh .github/workflows/docker-publish.yml .github/workflows/lint-docker.yml .github/workflows/sakoku.yml .github/workflows/release.yml)
  for file in "${required_files[@]}"; do
    [[ -f $file ]] || missing+=("$file")
  done
  if [[ $(node --version 2>/dev/null || true) != v26.14.0 ]]; then
    echo 'Node.js 26.14.0 is required (the version used by CI).' >&2
    exit 2
  fi
  if [[ $(bun --version 2>/dev/null || true) != 1.5.0 ]]; then
    echo 'Bun 1.5.0 is required (the version used by CI).' >&2
    exit 2
  fi
  if ((${#missing[@]})); then
    printf 'Missing local CI prerequisites: %s\n' "${missing[*]}" >&2
    echo 'Install the prerequisites and pinned versions documented in AGENTS.md, then rerun this command.' >&2
    exit 2
  fi
fi

if ((run_check_self_test)); then
  RUN=$(mktemp -d "${TMPDIR:-/tmp}/cruise-local-ci-self-test.XXXXXX")
  trap 'rm -rf -- "$RUN"' EXIT
else
  REPORT_ROOT="$ROOT/target/local-ci"
  mkdir -p "$REPORT_ROOT"
  RUN=$(mktemp -d "$REPORT_ROOT/run.XXXXXX")
fi
printf 'Local CI reports: %s\n' "$RUN"
: > "$RUN/results.log"
failures=()


run_check() {
  local name=$1 result
  shift
  echo "== $name"
  printf '%q ' "$@" > "$RUN/$name.command"
  printf '\n' >> "$RUN/$name.command"
  "$@" > "$RUN/$name.log" 2>&1
  result=$?
  cat "$RUN/$name.log"
  printf '%s: %s\n' "$name" "$result" | tee -a "$RUN/results.log"
  if ((result)); then
    failures+=("$name (exit $result)")
  fi
  return "$result"
}

probe_failed_command() (
  set -euo pipefail
  false
  : > "$RUN/following-command-ran"
)

if ((run_check_self_test)); then
  run_check expected-helper-failure probe_failed_command >/dev/null 2>&1
  result=$?
  if ((result == 0)) || [[ -e $RUN/following-command-ran ]]; then
    echo 'run_check swallowed a helper failure or continued execution.' >&2
    exit 1
  fi
  echo 'Helper failure stopped before the following command and returned nonzero.'
  exit 0
fi

run_action_script_suites() {
  local suite log suite_status status=0
  for suite in scripts/test_action_*.sh; do
    [[ -f "$suite" ]] || continue
    echo "== $suite"
    log="$RUN/$(basename "$suite").log"
    suite_status=0
    if [[ $suite == scripts/test_action_run.sh ]]; then
      CRUISE_ACTION_E2E=false bash "$suite" > "$log" 2>&1 || suite_status=1
    else
      bash "$suite" > "$log" 2>&1 || suite_status=1
    fi
    cat "$log"
    if ! grep -q '^Results:' "$log"; then
      echo "$suite exited without a Results line; it may have aborted before finishing." | tee -a "$RUN/results.log"
      suite_status=1
    fi
    printf '%s: %s\n' "$suite" "$suite_status" | tee -a "$RUN/results.log"
    if ((suite_status)); then status=1; fi
  done
  return "$status"
}

install_sakoku() {
  local target asset digest base work extract binary
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64)
      target=x86_64-unknown-linux-gnu
      digest=8d586b4fe43e1cb292c086842f70e0bb765819bd717966bc12eeb1bde2ac1783
      ;;
    Darwin-arm64)
      target=aarch64-apple-darwin
      digest=4d40725f855f2c7e5a697e93e715d80a08a664ebb5021773b83fe0396b6f01dc
      ;;
    *) echo "Unsupported sakoku host: $(uname -s)-$(uname -m)" >&2; return 1 ;;
  esac
  asset="sakoku-${target}.tar.xz"
  base=https://github.com/smartcrabai/sakoku/releases/download/v0.3.0
  work="$RUN/sakoku"
  extract="$work/extracted"
  mkdir -p "$extract"
  curl --fail --location --silent --show-error --output "$work/$asset" "$base/$asset" || return
  printf '%s  %s\n' "$digest" "$asset" > "$work/$asset.sha256"
  if [[ $(uname -s) == Darwin ]]; then
    (cd "$work" && shasum -a 256 -c "$asset.sha256") || return
  else
    (cd "$work" && sha256sum --check --strict "$asset.sha256") || return
  fi
  tar -xJf "$work/$asset" -C "$extract" || return
  binary=$(find "$extract" -type f -name sakoku -print -quit)
  [[ -n $binary ]] || { echo 'sakoku binary missing from verified release archive' >&2; return 1; }
  SAKOKU_BIN="$work/sakoku"
  cp "$binary" "$SAKOKU_BIN" || return
  chmod +x "$SAKOKU_BIN"
}

build_local_docker_image() {
  local context tag target=x86_64-unknown-linux-gnu
  context=$(mktemp -d "$RUN/docker-context.XXXXXX") || return
  mkdir -p "$context/bin/amd64" || return
  cargo build --locked --release --target "$target" --bin cruise --bin cruise-runtime || return
  cp Dockerfile "$context/Dockerfile" || return
  cp "target/$target/release/cruise" "$context/bin/amd64/cruise" || return
  cp "target/$target/release/cruise-runtime" "$context/bin/amd64/cruise-runtime" || return
  tag="cruise-local-ci:${RUN##*/}"
  docker buildx build --load --platform linux/amd64 --build-arg TARGETARCH=amd64 --tag "$tag" "$context"
}

run_jcode_bubblewrap() (
  set -euo pipefail
  local runtime archive
  runtime=$(mktemp -d "$RUN/jcode.XXXXXX")
  trap 'rm -rf -- "$runtime"' EXIT
  /usr/bin/bwrap --version
  /usr/bin/bwrap --unshare-user --unshare-pid --unshare-net --unshare-ipc --disable-userns \
    --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64 -- /usr/bin/true
  rustup toolchain install 1.100.0 --profile minimal
  archive="$runtime/jcode-linux-x86_64.tar.gz"
  curl -fsSL 'https://github.com/1jehuang/jcode/releases/download/v1.0.1/jcode-linux-x86_64.tar.gz' -o "$archive"
  printf '%s  %s\n' 'f44a54978b503e5dd27fa8781c43ec4916ebe9c4a94d42aab50fc868bf4fbe86' "$archive" | sha256sum --check --strict
  tar -xzf "$archive" -C "$runtime"
  CARGO_PROFILE_TEST_DEBUG=0 JCODE_REAL_CLI="$runtime/jcode-linux-x86_64" \
    cargo +1.100.0 test --locked --features jcode-bubblewrap --test jcode_bwrap_real -- --ignored --nocapture
)

run_prompt_evaluation() (
  set -euo pipefail
  : "${CRUISE_PROMPT_EVAL_MODEL:?Set CRUISE_PROMPT_EVAL_MODEL to the candidate provider/model.}"
  : "${CRUISE_PROMPT_EVAL_JUDGE_MODEL:?Set CRUISE_PROMPT_EVAL_JUDGE_MODEL to the distinct judge provider/model.}"
  if [[ -z ${ANTHROPIC_API_KEY:-}${OPENAI_API_KEY:-} ]]; then
    echo 'Set the provider API key(s) required by the selected candidate and judge models.' >&2
    exit 2
  fi
  local temp_root
  temp_root=$(mktemp -d "${TMPDIR:-/tmp}/cruise-prompt-eval.XXXXXX")
  chmod 700 "$temp_root"
  trap 'rm -rf -- "$temp_root"' EXIT
  export RUNNER_TEMP="$temp_root/runner" JCODE_HOME="$temp_root/jcode-home" GITHUB_PATH="$temp_root/github-path"
  mkdir -m 700 "$RUNNER_TEMP" "$JCODE_HOME"
  : > "$GITHUB_PATH"
  unset CRUISE_ACTION_DIR
  JCODE_VERSION=latest bash action/scripts/install-jcode.sh
  export PATH="$RUNNER_TEMP/jcode-bin:$PATH"
  ANTHROPIC_API_KEY_INPUT="${ANTHROPIC_API_KEY:-}" OPENAI_API_KEY_INPUT="${OPENAI_API_KEY:-}" \
    bash action/scripts/provision-jcode.sh > "$temp_root/provision.log" 2>&1
  CRUISE_PROMPT_EVAL=1 \
    CRUISE_PROMPT_EVAL_SDK=jcode \
    CRUISE_PROMPT_EVAL_MODEL="$CRUISE_PROMPT_EVAL_MODEL" \
    CRUISE_PROMPT_EVAL_JUDGE_MODEL="$CRUISE_PROMPT_EVAL_JUDGE_MODEL" \
    CRUISE_PROMPT_EVAL_BASE="${CRUISE_PROMPT_EVAL_BASE:-}" \
    CRUISE_PROMPT_EVAL_REPEAT="${CRUISE_PROMPT_EVAL_REPEAT:-3}" \
    CRUISE_PROMPT_EVAL_CASE="${CRUISE_PROMPT_EVAL_CASE:-}" \
    cargo +1.99.1 test --all-features --test prompt_eval -- --ignored --nocapture
)

run_token_exchange_checks() (
  set -euo pipefail
  local work
  work=$(mktemp -d "${TMPDIR:-/tmp}/cruise-token-exchange.XXXXXX")
  trap 'rm -rf -- "$work"' EXIT
  tar -C "$ROOT/token-exchange" --exclude=node_modules --exclude=.dev.vars -cf - . | tar -C "$work" -xf -
  cd "$work"
  bun install --frozen-lockfile
  cp .dev.vars.example .dev.vars
  bun run cf-typegen
  bun run typecheck
  bun run test
)

run_check rustup-repository-toolchain rustup toolchain install
run_check rustup-pinned-toolchain rustup toolchain install 1.99.1 --profile minimal --component rustfmt --component clippy

run_check cargo-manifest-lint taplo lint Cargo.toml
run_check cargo-manifest-format taplo fmt --check --option reorder_keys=true Cargo.toml
run_check cargo-format cargo fmt -- --check
run_check cargo-clippy cargo clippy --all-targets --all-features -- -D warnings -A clippy::large_futures
run_check rust-ci-tests python3 scripts/ci_cargo_test.py
run_check kani-proofs bash scripts/check_kani.sh

# Each script is the same self-contained executable specification invoked by its CI job.
spec_scripts=(
  check_provider_install_specs.sh
  check_instruction_inbox_specs.sh
  check_local_merge_specs.sh
  check_plan_revision_specs.sh
  check_subagent_model_specs.sh
  check_advisor_specs.sh
  check_tool_restrictions_specs.sh
  check_agent_auth_specs.sh
  check_pr_failed_specs.sh
  check_auto_requeue_specs.sh
  check_workflow_flags_specs.sh
  check_workflow_packages_specs.sh
  check_plan_verify_specs.sh
  check_pr_review_fix_specs.sh
  check_sdk_model_specs.sh
  check_formal.sh
  check_base_ci_specs.sh
  check_config_env_specs.sh
  check_daemon_specs.sh
  check_exec_recovery_specs.sh
  check_list_actions_specs.sh
  check_manager_specs.sh
  check_responsive_webui_specs.sh
  check_ui_locale_specs.sh
  check_trust_specs.sh
  check_continue_run_specs.sh
  check_microvm_specs.sh
)
for script in "${spec_scripts[@]}"; do
  run_check "spec-$script" bash "scripts/$script"
done
run_check instruction-inbox-alloy bash scripts/check_instruction_inbox_alloy.sh
run_check instruction-inbox-production cargo +1.99.1 test --locked --all-features --test instruction_inbox_bdd
run_check list-actions-production cargo +1.99.1 test --locked --all-features --test list_actions_bdd
run_check list-actions-lib-regressions cargo +1.99.1 test --locked --all-features --lib list_cmd::tests
run_check list-actions-cli-regressions cargo +1.99.1 test --locked --all-features --test list_actions_pty --test list_generate_plan --test planning_spinner_pty --test run_lifecycle_cli --test daemon_list_api --test skip_planning_state --test ui_language_catalog --test ui_language_cli --test ssh_entrypoint
# The equivalent stable Clippy check ran above; the separate workflow pins formatting.
run_check list-actions-format cargo +1.99.1 fmt --check

# The responsive WebUI job builds the production daemon and runs every direct Chromium contract.
run_check webui-runtime-build cargo +1.99.1 build --locked --all-features --bin cruise-runtime || exit 1
run_check webui-quint-formal-first bash scripts/check_quint_formal_first.sh
browser_tests=(
  graph-flags.mjs
  diff-browser.mjs
  option-dialog.mjs
  quint-review.mjs
  quint-recovery.mjs
  language.mjs
  sse-language.mjs
  verify-boundary.mjs
  tell-dialog.mjs
  tell-negative.mjs
  pr-failed-real.mjs
  pr-form.mjs
  exec-browser.mjs
  local-merge.mjs
  workflow-categories.mjs
  managed-child.mjs
  manager.mjs
  flag-buttons.mjs
  exec-recovery-inventory.mjs
  notifications.mjs
)
for browser_test in "${browser_tests[@]}"; do
  run_check "webui-$browser_test" node "tests/webui/$browser_test"
done
run_check webui-auto-requeue-all node tests/webui/auto-requeue.mjs all
run_check webui-auto-requeue-header node tests/webui/auto-requeue.mjs header
run_check webui-manager-browser-ask env WEBUI_MANAGER_BROWSER_ASK=1 cargo +1.99.1 test --locked --all-features --lib manager_answer_keeps_live_ask_pending_until_valid_reply

run_check action-script-suites run_action_script_suites
if [[ $(uname -s) == Linux ]]; then
  run_check action-local-daemon-e2e env CRUISE_ACTION_TEST_BIN="$ROOT/target/debug/cruise-runtime" bash scripts/test_action_run.sh
else
  echo 'NOT RUN: real Action local-daemon E2E (CI runs this step only on ubuntu-latest).' | tee -a "$RUN/results.log"
fi
run_check native-update-smoke python3 scripts/test_update_smoke.py --build

run_check token-exchange-predeploy-checks run_token_exchange_checks

run_check docker-config bash scripts/test_docker_config.sh
run_check docker-hadolint bash -c 'docker run --rm -i hadolint/hadolint:v2.12.0 hadolint --ignore DL3008 -' < "$ROOT/Dockerfile"
run_check docker-actionlint-version actionlint -version
run_check docker-workflow-actionlint actionlint .github/workflows/docker-publish.yml .github/workflows/lint-docker.yml

SAKOKU_BIN=''
run_check sakoku-install install_sakoku
if [[ -x $SAKOKU_BIN ]]; then
  run_check sakoku-scan "$SAKOKU_BIN" "$ROOT"
else
  echo 'NOT RUN: sakoku scan (the verified CI release binary could not be installed).' | tee -a "$RUN/results.log"
fi

if [[ $(uname -s) == Linux ]]; then
  run_check docker-image-build-only build_local_docker_image
else
  echo 'NOT RUN: Docker image build (CI builds Linux binaries; this host cannot produce the matching Linux executables).' | tee -a "$RUN/results.log"
fi

build_and_check_release() (
  set -euo pipefail
  local manifest="$RUN/native-dist-manifest.json"
  dist build --artifacts=local --target "$1" --output-format=json > "$manifest"
  python3 scripts/check_update_artifacts.py --target "$1" --manifest "$manifest" --artifact-dir target/distrib
)

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) release_target=x86_64-unknown-linux-gnu ;;
  Darwin-arm64) release_target=aarch64-apple-darwin ;;
esac
run_check release-plan dist plan --output-format=json
if [[ -n ${CRUISE_DIST_ARTIFACT_DIR:-} ]]; then
  run_check release-artifact-matrix python3 scripts/check_update_artifacts.py \
    --manifest "$CRUISE_DIST_ARTIFACT_DIR/global-dist-manifest.json" --artifact-dir "$CRUISE_DIST_ARTIFACT_DIR"
else
  echo 'NOT RUN: all-target updater contract (set CRUISE_DIST_ARTIFACT_DIR to the assembled native artifacts and global-dist-manifest.json).' | tee -a "$RUN/results.log"
fi
run_check release-native-artifacts build_and_check_release "$release_target"
echo 'NOT RUN: token-exchange deployment, Docker push, and release upload/create steps; they publish or deploy and are intentionally excluded.' | tee -a "$RUN/results.log"

if ((run_jcode)); then
  run_check jcode-bubblewrap-smoke run_jcode_bubblewrap
else
  echo 'NOT RUN: jcode Bubblewrap smoke (branch-specific Linux workflow; pass --jcode-bubblewrap to run it).' | tee -a "$RUN/results.log"
fi
if ((run_prompt_eval)); then
  run_check paid-prompt-evaluation run_prompt_evaluation
else
  echo 'NOT RUN: paid prompt evaluation (manual workflow; pass --prompt-eval explicitly; provider usage may incur charges).' | tee -a "$RUN/results.log"
fi
echo 'NOT RUN: microVM isolation suite (CI runs it in the microvm-isolation job; run scripts/check_microvm_isolation.sh with CRUISE_MICROVM_GUEST_RUNTIME and CRUISE_MICROVM_DOCKER_DRIVER set).' | tee -a "$RUN/results.log"

if [[ $(uname -s) == Linux ]]; then
  echo 'OS matrix note: Linux checks ran on this host; macOS and Windows matrix variants require separate native-host runs.' | tee -a "$RUN/results.log"
else
  echo 'OS matrix note: macOS checks ran on this host; Linux and Windows matrix variants require separate native-host runs.' | tee -a "$RUN/results.log"
fi

if ((${#failures[@]})); then
  printf '\nFailed checks:\n' >&2
  printf ' - %s\n' "${failures[@]}" >&2
  printf 'Full logs: %s\n' "$RUN" >&2
  exit 1
fi
printf '\nAll runnable local checks passed; see the NOT RUN matrix, manual, and production-only steps above. Logs: %s\n' "$RUN"
