# Checkpoint contract verification

`quint_formal_first.qnt` models the built-in execution-time gate: review a rendered
revision before main steps, reissue the request on revision or resume, stop on
rejection, and publish only verified evidence when publication is eligible.
Run `bun install --cwd tests/formal --frozen-lockfile --ignore-scripts` then
`bash scripts/check_quint_formal_first.sh`. The CI run checks the model and renders
the successful witnesses using the production renderer. It is a bounded
simulation and witness graph, not an exhaustive or implementation proof.
It also includes recovery when the final check finds mismatches: the AI
fixes the code by default, a changed model needs a new approval, and after three rounds
the run pauses with its code until a person decides. See `QUINT_FORMAL_FIRST.md` for the
design, its diagram, its limits and the unbounded inductive check.

Two models are also replayed against production code. The check scripts run
[`quint-connect`](https://crates.io/crates/quint-connect) tests that generate seeded traces
with `--mbt`, apply every step to the Rust code, and compare the resulting states:

| Model | Production code | Replay test | Script |
| --- | --- | --- | --- |
| `quint_formal_first.qnt` | the recovery methods of `quint_workflow::Run` | `src/quint_workflow/recovery/replay.rs` | `scripts/check_quint_formal_first.sh` |
| `instruction_inbox.qnt` | `RunInbox`, `Lease`, `accept` and `expire_pending` on a real ledger file | `src/instruction_inbox/replay.rs` | `scripts/check_instruction_inbox_specs.sh` |

The traces use each model's `replayStep`, which spends more steps on rare actions and adds
actions that only the implementation has. The tests are `#[ignore]`d because they need Quint.
A replay covers the sampled traces, not every run. The other models have no replay.

For the directory trust gate, see `TRUST.md` and run
`bash scripts/check_trust_specs.sh`.

For the daemon lifecycle, see `DAEMON.md` and run `bash scripts/check_daemon_specs.sh`.
The `daemon.qnt` model checks locked autostart, single ownership, identity-checked
signals, session preservation, registry-removal/takeover exit, bind fallback vs
strict explicit ports, version mismatch handling and bearer-token authorization.
These bounded models do not prove the Rust or OS behavior. The script also runs
the real CLI lifecycle, autostart, port, API authorization and shutdown tests.
Reports and command logs are written under `target/formal-reports/`; the
dedicated CI workflow uploads them even on failure.

`jcode_bubblewrap.qnt` models an owned Linux jcode attempt, from host setup
through socket admission, submission, cancellation, and teardown. Quint 0.33.0
passes eight witnesses and 1,000 seeded traces; Apalache 0.62.1 found no
violation through ten transitions. This is a bounded model of the controller,
not proof of the Rust code, kernel mounts, or daemon reuse.

Run the bounded check with the pinned toolchain below:

```sh
mkdir -p target/formal-reports/jcode-bubblewrap
node scripts/formal/verify_quint.cjs tests/formal/node_modules/.bin/quint \
  tests/formal/jcode_bubblewrap.qnt jcode_bubblewrap 10 \
  target/formal-reports/jcode-bubblewrap/counterexample.itf.json
```

The `jcode-bubblewrap` feature enables Bubblewrap on Linux builds. Ordinary
jcode attempts are unchanged unless the daemon starts with
`CRUISE_JCODE_BUBBLEWRAP=1`; workflow `require_bubblewrap: true` also requests
isolation. If Bubblewrap is unavailable on the host, Cruise warns and runs
without isolation. Once a probe succeeds, a later Bubblewrap launch failure is
an attempt failure and does not retry unconfined. The `command:` backend runs
unconfined with a warning. With
Bubblewrap 0.11.1 and jcode v1.0.1, run the real CLI regression

```sh
JCODE_REAL_CLI=/absolute/path/to/jcode \
  cargo test --locked --features jcode-bubblewrap --test jcode_bwrap_real -- --ignored
```

The `jcode_bwrap_real` env-cleared CLI fixture explicitly sets the opt-in.

The [jcode Bubblewrap smoke workflow](../../.github/workflows/jcode-bubblewrap-smoke.yml)
runs this test on `ubuntu-26.04` when `jcode-bubblewrap` is pushed. Manual
dispatch is available once the workflow is on the default branch.

The test checks linked and nested Git worktrees, private loopback, read-only
metadata and config substitution, a refused launch, read-only planning, and
the built-in TDD ledger handoff. Git metadata binds are per launch; an atomic
replacement of the host index is not visible through an existing file bind.
The stock SDK's `TurnDone` also does not report
runtime-wide quiescence. Neither is a basis for daemon reuse or idle shutdown.
Workflows that require agent-side commits cannot use this sandbox.

`after_pr_host_git.qnt` models required-command failures, validated conflict
publication (ignored-cache churn by the resolver is admitted; an added or
removed untracked, non-ignored path blocks the commit; resuming after the
merge is aborted on an untouched checkout restarts at base sync, and an
aborted merge is never committed), exact CI repair checks,
one retry per head, a resumable CI repair
`wait`, host reruns of failures made only of jobs no runner acquired (at most
`MAX_RERUNS` per head, never for genuine or mixed failures, kept across
resume), read-only native merge admission, and the native merge's bounded
wait for slow CI (a poll that sees current-head CI still pending restarts the
readiness budget, at most `CI_PENDING_POLLS` times; a CI failure still stops).
Quint 0.33.1 passes 38 witnesses and 1,000 seeded executions
of up to 13 transitions; Apalache 0.62.1 found no violation through 11
transitions. The finite model does not prove the Rust implementation or provider APIs.

`sync_merge_ff.qnt` imports this host model and checks the after-PR merge policy independently of `merge.ff`, with no direct publication and unchanged conflict and drift guards. `scripts/check_formal.sh` typechecks and runs its witnesses in CI.

```sh
mkdir -p target/formal-reports/after-pr-host-git
node scripts/formal/verify_quint.cjs tests/formal/node_modules/.bin/quint \
  tests/formal/after_pr_host_git.qnt after_pr_host_git 11 \
  target/formal-reports/after-pr-host-git/counterexample.itf.json
```

For provider installation lifecycle and resolution precedence, see
`PROVIDER_INSTALL.md` and run `bash scripts/check_provider_install_specs.sh`.
The dedicated `provider-install-specs` CI job runs the pinned Quint checks and
retains reports. The bounded model is not a production refinement proof.

For the fresh-run base-branch CI admission gate, see `BASE_CI.md` and `BASE_CI_ALLOY.md` and run `mise exec node@26.14.0 -- bash scripts/check_base_ci_specs.sh`. The dedicated `base-ci-specs.yml` workflow runs Quint, Alloy and CLI-client Gherkin; the production gate runs in the daemon before workspace creation.

For workflow environment precedence and daemon request-context selection, see
`CONFIG_ENV_OVERRIDE.md` and run
`mise exec node@26.14.0 -- bash scripts/check_config_env_specs.sh`. The bounded
Quint and Alloy models cover request snapshot isolation and process-vs-snapshot
selection; production Gherkin drives real CLI requests against the daemon.

For local squash merge lifecycle safety, run `bash scripts/check_local_merge_specs.sh`.
The dedicated `local-merge-specs` CI job runs the pinned Quint tests, simulation
and bounded verification, all Alloy assertions and witnesses with receipt
validation, and the local merge Gherkin target. Fresh evidence is retained under
`target/formal-reports/local-merge.*`.
The models cover refusal and rollback, at-most-one commit, marker-before-cleanup,
session deletion after cleanup, and safe commit guards, including a cleanup-failure
retry witness. Quint explores eight steps; Alloy uses eight ordered states.
Exact commands, pins, local results and receipt details are recorded in
`LOCAL_MERGE_VERIFICATION.md`.
These are bounded abstractions, not a proof of the Rust implementation. In
particular, failure or crash between the base commit and marker persistence is
not modeled, and the modeled cleanup failure leaves both resources intact.

For modeled planning-action offers and the production checks for client parity,
phase preservation and prompt delivery, see `PLAN_REVISION.md` and run
`bash scripts/check_plan_revision_specs.sh`. The `plan-revision-specs` CI job
runs the Quint and Alloy models, production-connected Gherkin and negative
controls; results are retained under `target/formal-reports/plan-revision.*`.
The formal models are not a production refinement proof; the BDD checks those
production behaviors directly.


For bounded plan-verification stage gating and the saved-session application flow, see `PLAN_VERIFY.md` and run `mise exec node@26.14.0 -- bash scripts/check_plan_verify_specs.sh`. The `plan-verify-specs` CI job runs Quint, Alloy and production verification scenarios.

For bounded batch auto-requeue safety, see `AUTO_REQUEUE.md` and run
`bash scripts/check_auto_requeue_specs.sh`. The dedicated `auto-requeue-specs`
CI job retains verification receipts and traces.

For the bounded PR publication recovery lifecycle, run `bash scripts/check_pr_failed_specs.sh` with the pinned toolchain described below. The suite checks that Create PR does not rerun the workflow, cancellation retains PR Failed, worktrees remain available, and completion has a PR or a no-commits skip. It includes Quint, Alloy assertion and witness receipts, and executable production application scenarios. These bounded abstractions are not a proof of the production implementation. Reports are retained under `target/formal-reports/pr-failed.*`, and the `agent-auth-specs` CI job runs the suite independently of the preceding authentication check.

For PR review-fix permission filtering and bounded termination, see
`PR_REVIEW_FIX.md` and run `bash scripts/check_pr_review_fix_specs.sh`.
The `pr-review-fix-specs` CI job runs Quint, Alloy receipt checks and
production-connected Gherkin.


For ordered Jcode model fallback strings and scheduling, see `SDK_MODELS.md`
and run `bash scripts/check_sdk_model_specs.sh`. The suite includes Quint,
Alloy, production Cucumber, CLI configuration and fallback contracts.

For the `sdk: devin` ACP host lifecycle (capability gate, permission-mode
enforcement, bridge readiness, cross-process resume), see [DEVIN_ACP.md](DEVIN_ACP.md). The same
`bash scripts/check_sdk_model_specs.sh` run typechecks, tests, simulates and
verifies `devin_acp_host.qnt` and `devin_bridge_readiness.qnt` with the pinned
toolchain. It also typechecks, runs witnesses for, and simulates
[`devin_prompt_limit_resend.qnt`](devin_prompt_limit_resend.qnt), which
distinguishes proven effect-free usage limits from the legacy opt-in and covers
fallback, bounded reset waits, replay barriers, shared cooldown selection, and
candidate exhaustion notices. The Devin usage-limit model covers the post-send
exception separately from the general typed replay rules in
[`mixed_model_backends.qnt`](mixed_model_backends.qnt).

For the opt-in advisor pass, see `ADVISOR.md` and run `bash scripts/check_advisor_specs.sh`.
The bounded models check artifact freshness, fatal guard outcomes, model precedence,
and allowed placements. The runner also exercises production execution and preflight.

For Jcode-only task-scoped subagent model precedence and route setup, see
`SUBAGENT_MODEL.md` and run `bash scripts/check_subagent_model_specs.sh`. The
suite covers validation, jcode API-frame ordering, and no-send on setting failure.

For per-prompt `disallowed_tools`, implicit git denials and MCP filtering, see
`TOOL_RESTRICTIONS.md` and run `bash scripts/check_tool_restrictions_specs.sh`.
The dedicated `tool-restrictions-specs` native PR job runs Quint, all Alloy
assertions and witnesses with receipt validation, production Cucumber scenarios,
negative controls and affected Rust contracts using the shared pins below.

For UI locale precedence and browser-cookie fallback, see `UI_LOCALE.md` and run `mise exec node@26.14.0 -- bash scripts/check_ui_locale_specs.sh`. The dedicated `ui-locale-specs.yml` workflow runs the same suite.

For responsive WebUI drawer transitions, width persistence, real browser layout
and htmx Gherkin, see `RESPONSIVE_WEBUI.md` and run
`bash scripts/check_responsive_webui_specs.sh`. The dedicated secret-free
`responsive-webui-specs.yml` workflow executes all checks and validates Alloy
assertion and witness receipts.


For workflow-start OAuth authentication preflight, including bounded Quint and
Alloy checks and production CLI Gherkin, see `AGENT_AUTH.md` and run
`bash scripts/check_agent_auth_specs.sh`. Its dedicated `agent-auth-specs` PR CI
job uses the same pinned toolchain and validates every Alloy receipt command.

For flag-dependent skip candidates and flags-before-skips approval, see
`FLAG_SKIP_SELECTION.md` and `FLAG_SKIP_SELECTION_VERIFICATION.md`. The same
`bash scripts/check_workflow_flags_specs.sh` command now requires the separate
skip-selection Quint/Alloy models, production approval Gherkin and UI/application
regressions in the existing `workflow-flags-specs` PR job.

For the CLI planning-to-execution workflow-flag boundary, see
`WORKFLOW_FLAGS.md` and run `bash scripts/check_workflow_flags_specs.sh`.
Its dedicated PR CI job runs Quint, Alloy receipt checks, real PTY Gherkin,
and production regression tests with the shared pins below.

For workflow package install/recovery and collision models, see `WORKFLOW_PACKAGES.md` and run `mise exec node@26.14.0 -- bash scripts/check_workflow_packages_specs.sh`. The suite runs in the existing `workflow-flags-specs` CI job.


## Quality-gate checkpoint abstraction (CP-09 through CP-11)

`checkpoint.qnt` and `checkpoint.als` extend the existing checkpoint model with
gate failures, shared retry accounting, checkpointed feedback, and exhausted
goto and termination. The runner verifies CP-09 through CP-11 and checks Alloy
receipts, including retry/resume and both exhaustion witnesses. The separate
`quality_gate` models are supplementary, not the CP numbering authority.

| ID | Bounded property | Concrete coverage |
| --- | --- | --- |
| CP-09 | Retry requires available shared budget; exhaustion routes to goto or termination without another source effect | `quality_gate_cli::exhaustion_stops_without_running_the_next_step`, `zero_budget_fails_without_retry` |
| CP-10 | Feedback is saved with pending retry, survives resume, and clears on non-retry transitions | `quality_gate_graph::checkpoint_roundtrips_gate_feedback_pending_retry_and_budget`, `quality_gate_cli::failure_retries_with_feedback_and_clears_it_for_next_step` |
| CP-11 | An accepted gate retry consumes exactly one shared budget unit without exceeding its ceiling | `quality_gate_cli::exhaustion_stops_without_running_the_next_step` |

The models are abstractions, not a proof of Rust refinement. Feedback is a
boolean, not command output or its redaction. The checkpoint model bounds counts
and limits at two and abstracts goto as the existing forward exit. It omits
multiple gates, timeouts, and explicit reposition. Resume models only a successfully
saved state. There is no claim of exactly-once shell effects across a crash
between an external effect and checkpoint persistence. Concrete contract tests
cover additional behavior separately and are not replaced by the models.

The `quality_gate_cli` scenarios invoke the CLI client with isolated daemon state; the daemon executes the workflow engine, shell gates and checkpoint writes.

A gate exit code listed in `stop_exit_codes` ends the run without a retry, feedback, or `if.fail` transition and leaves the retry budget unchanged. Only the supplementary `quality_gate` models cover it (`gateStop`/`stopTest`, `Stop`/`StopWitness`); the checkpoint CP models keep their scope. Concrete coverage: `quality_gate_cli::stop_exit_code_fails_once_with_gate_output_and_skips_fail_goto` and the `@stop` checkpoint scenario, which also resumes the stopped prompt.

## Scope and traceability

CP-01 through CP-08 are reconstructed repository contract identifiers, not recovered labels from an unavailable historical audit. Each ID has a Quint invariant, an Alloy assertion and a production-connected Cucumber scenario in `../features/checkpoint.feature`, implemented in `../checkpoint_bdd.rs`. The fixtures compile real YAML, invoke the production engine with real POSIX shell effects, save/load real checkpoints and execute Rust assertions. No parser-only or dry-run substitute is used.

| ID | Contract | Production paths | Existing evidence in `../graph_state.rs` |
| --- | --- | --- | --- |
| CP-01 | Count accepted ordered-pair traversals, preserve history across lowered ceilings, deny without consuming budget | `src/engine.rs::accept_transition`, `src/graph.rs::restore` | `repeated_resume_never_replenishes_accepted_retry_budget` |
| CP-02 | Accept saved pending outcomes without executing their source again | `src/engine.rs::execute_steps_with_graph`, `accept_transition` | pending-transition assertions in `repeated_resume_never_replenishes_accepted_retry_budget` |
| CP-03 | Persistence failure stops execution before the next effect | `src/engine.rs::save_checkpoint`, `execute_steps_with_graph`, `src/graph/persistence.rs::save_graph` | `failed_checkpoint_prevents_the_next_side_effect` |
| CP-04 | Skip fallback records traversal, spends no budget and rejects overflow without wrapping | `src/engine.rs::step_loop_iteration`, `accept_transition` | `skipped_transitions_are_recorded_without_consuming_budget_or_wrapping` |
| CP-05 | Saved position/runtime override stale display state; explicit reposition retains history | `src/graph/persistence.rs::prepare_resume`, `src/graph.rs::restore`, `src/engine.rs::execute_steps_with_graph`, `src/application.rs::session_dag` | `checkpoint_outvotes_stale_session_position_and_preserves_invalid_files`, `graph_view_uses_a_checkpoint_when_session_display_state_is_stale` |
| CP-06 | Reject malformed, legacy, incompatible and incomplete checkpoints without rewriting evidence | `src/graph/persistence.rs::load_graph`, `validate_checkpoint`, `prepare_resume`, `src/graph.rs::restore` | incomplete/runtime/pending/legacy/mismatched/control-structure checkpoint tests |
| CP-07 | Group retries retain accepted counters and runtime file snapshots; exhaustion skips the body | `src/engine.rs::accept_transition`, `check_group_retry_skip`, `src/graph.rs::restore`, `src/file_tracker.rs::restore_snapshots` | `group_counts_and_snapshots_survive_resume_and_limit_skip` |
| CP-08 | Retry limits do not unfold topology; completed automatic resume performs no effects | `src/graph.rs::build_graph`, `src/engine.rs::execute_steps_with_graph` | `large_chain_and_scc_use_fixed_topology`, plus completed-resume Cucumber assertions |

The engine checks budget before incrementing counters, uses checked additions, saves rejected pending outcomes and saves accepted transitions before continuing. A completed graph bypasses the execution loop. `prepare_resume` treats node-ID/automatic position as checkpoint-authoritative, while a human step-name override explicitly clears pending/completed position but retains history. The models deliberately exclude this reposition operation. Runtime restoration is exercised with fresh runtime objects and stale caller variables, not just equality of synthetic records.

## Exec recovery contract

Run `bash scripts/check_exec_recovery_specs.sh` from the repository on macOS
arm64 or Linux x86_64 with Node 26.14.0 and Rust 1.99.1 available. The production
scenarios also need Bats with tag filtering, Expect, Git, curl and jq. The dedicated
`.github/workflows/exec-recovery-specs.yml` installs Bats 1.13.0 and Expect
5.45.4 on Ubuntu 26.04 and runs the same suite without provider credentials.

The Quint and Alloy models abstract one session, the live checkpoint, the
first unresolved failure, and the prefix bookkeeping restored on retry.
They distinguish a failed rewind from live continuation, and keep already
produced effects when retrying. They do not prove arbitrary graph topology,
filesystem durability, or exactly-once external effects. Alloy 6.2.0 puts
`expect 0` and `expect 1` on model commands rather than on its CLI. Its runner
selects every command and validates the JSON receipt. The Gherkin scenarios
run the production launcher and daemon with isolated XDG state and real
shell effects. Reports are under `target/formal-reports/exec-recovery*/`.

The aggregate `commands.log` lists the three component runner invocations.
The Quint component’s `verify.log` records the expanded verifier arguments,
including the dynamically allocated loopback endpoint. The commands below use
`Q=tests/formal/node_modules/.bin/quint`, `M=tests/formal/exec_recovery.qnt`,
and `R` set to a fresh absolute report directory.

```sh
bash scripts/setup_formal.sh
source target/formal-tools/env.sh
"$Q" typecheck "$M"
"$Q" test "$M" --main exec_recovery --backend typescript --seed 20261121 --out-itf "$R/test_{test}_{seq}.itf.json"
"$Q" run "$M" --main exec_recovery --init init --step step --invariant safety --backend typescript --seed 20261121 --max-samples 1000 --max-steps 30 --out-itf "$R/simulation_{seq}.itf.json"
node scripts/formal/verify_quint.cjs "$Q" "$M" exec_recovery 15 "$R/counterexample.itf.json"
java -jar target/formal-tools/alloy-6.2.0.jar help exec
java --enable-native-access=ALL-UNNAMED -jar target/formal-tools/alloy-6.2.0.jar exec --command '*' --solver sat4j --output "$R/alloy" --type json tests/formal/exec_recovery.als
node scripts/formal/check_alloy_receipt.cjs tests/formal/exec_recovery.als "$R/alloy/receipt.json"
cargo +1.99.1 test --locked --all-features --test exec_recovery_bdd
```

## Pins and real commands

Run from the repository root with Node **26.14.0** and Bun **1.5.0** on PATH and Rust **1.99.1** installed. Run Cargo-based checks sequentially when they share `CARGO_TARGET_DIR`: concurrent default-feature, all-feature and A/B smoke builds can replace the sibling CLI binaries that integration tests execute. CI jobs have separate runner filesystems, and the existing production job runs tests before the smoke build.

```sh
bash scripts/check_formal.sh
```

`setup_formal.sh` checksum-validates Alloy **6.2.0** and Temurin **25.0.5+8**, extracts the verified JDK, checks its runtime version, and uses `bun install --frozen-lockfile --ignore-scripts` with the committed `bun.lock` for Quint **0.33.0**. Apalache **0.62.1** is explicitly selected on a fresh loopback endpoint. Java 17 is not the selected runtime. Cargo pins Cucumber **0.23.0**, with transitive dependencies recorded in the root `Cargo.lock`. `bun.lock` overrides `adm-zip` to **0.6.1**.

The runner captures installed CLI help and versions. Alloy 6.2.0 uses `help exec`, not `exec --help`. Its help confirms wildcard command selection. Quint options below follow the installed 0.33.0 help. `Q` denotes `tests/formal/node_modules/.bin/quint`, `R` the newly allocated report directory, and `PORT` the OS-selected isolated port:

```sh
"$Q" typecheck tests/formal/checkpoint.qnt
"$Q" test tests/formal/checkpoint.qnt --main checkpoint --backend typescript --seed 20261023 --out-itf "$R/test_{test}_{seq}.itf.json"
"$Q" run tests/formal/checkpoint.qnt --main checkpoint --init init --step step --invariant safety --backend typescript --seed 20261023 --max-samples 100 --max-steps 12 --out-itf "$R/simulation_{seq}.itf.json"
"$Q" verify tests/formal/checkpoint.qnt --main checkpoint --init init --step step --invariant safety --invariants cp01_accounting cp02_pending cp03_checkpoint_gate cp04_skip cp05_resume cp06_reject cp07_group cp08_completed cp09_gate_route cp10_feedback cp11_gate_budget --max-steps 12 --backend apalache --apalache-version 0.62.1 --server-endpoint "127.0.0.1:$PORT" --out-itf "$R/counterexample.itf.json"
java -jar target/formal-tools/alloy-6.2.0.jar exec --command '*' --type json --output "$R/alloy" tests/formal/checkpoint.als
cargo +1.99.1 test --locked --test graph_state --test checkpoint_bdd
```

Alloy 6.2.0's `exec` help exposes no `--expect` option. Instead each model command declares `expect 0` or `expect 1`, and the runner independently compares every command and expectation to its receipt. The supplementary `quality_gate` models are also typechecked, tested, simulated, verified and checked with the same bounds and pins. The verification command checks all named invariants together, not by simulation. The separate seeded simulation is only supplementary. Quint executable tests provide retry/resume, skip/completion, group runtime, group exhaustion, shared-budget and zero-budget witnesses. Cucumber's `fail_on_skipped()` rejects undefined/pending/skipped steps and `run_and_exit` fails on assertion errors.

## Bounds and assumptions

Both models use two fixed executable identities, one retry pair, one forward pair, one group site, policy/count limits 0 through 2, and effect/runtime tokens 0 through 4. `current = 2` denotes terminal completion, not a third executable node. Quint checks 12 transitions. Alloy uses exactly 13 ordered states, hence 12 transitions, with signed 4-bit integers. All reachable arithmetic stays within that representation. Idle steps permit shorter behavior to be padded to the Alloy scope. The bound includes two accepted group retries followed by exhaustion skip and terminal execution, as witnessed by both models.

Successful checkpoint writes are atomic in the abstract machine. Acceptance plus its successful post-transition checkpoint is one abstract action. Failed persistence cannot authorize another effect. Resume denotes restoring a successfully saved authoritative state, not a crash transition that guesses unsaved state. Invalid input handling is an abstract rejection action, with actual JSON/schema/identity/topology rejection tested by Cucumber. Opaque runtime tokens represent preservation, not filesystem-content equivalence. Save/policy/failure actions deliberately allow additional interleavings beyond the normal engine loop.

There is no exactly-once guarantee across an external effect followed by a crash before persistence, no fsync/durability proof, fairness/liveness proof, arbitrary-topology proof or unbounded integer proof. Manual reposition and `usize` overflow are concrete regression assertions, not claims proved by the scalar models. These are bounded executable specifications plus production regression tests, not a formal refinement proof of all Rust behavior.

## CI and retained evidence

`.github/workflows/ci.yml` runs the provider-native `formal` job on normal relevant pull requests and pushes to `main`, using pinned Node/Rust and `scripts/check_formal.sh`. A nonzero check accumulates a nonzero aggregate status while independent checks continue. `actions/upload-artifact` runs with `if: always()`, retains `target/formal-reports/` for 14 days, and therefore includes completed logs even after a model/test failure. Cancellation or failures before any report can be created cannot manufacture reports.

Formal jobs cache the checksum-pinned Node 26.14.0 Linux x64 archive and seed setup-node's hosted tool cache. setup-bun installs Bun 1.5.0, which installs the npm packages from `bun.lock`. Rust 1.99.1 installed toolchains are cached by OS, architecture, build commit, host and component profile; the setup action validates the rustc build and required component binaries and skips rustup install only for a complete matching toolchain. A cold install still gets rustup's distribution manifest checksum validation. JDK and Alloy archives/JARs are cached under RUNNER_TEMP/cruise-formal-tools, outside Cargo's target directory so rust-cache cleanup cannot remove them before save; their SHA-256 checks remain in setup_formal.sh. It also stages Quint's Apalache 0.62.1 distribution from its cached, checksum-verified release archive (SHA-256 `38202a8c4ebeb3ab73e0fe5a7e4bb948442d46ad5de8a7fb45c9e5cac2beb2a6`) so Quint avoids its checksum-free on-demand fetch.
Responsive CI caches the Chromium revision selected by the locked Playwright package and runs a real browser launch check; hosted CI avoids Playwright's apt update step, while local Linux runs still use `--with-deps`.

Each runner invocation allocates a fresh `target/formal-reports/run.*` directory. It retains exact command lines, versions, CLI help, individual stdout/stderr logs, status receipts, Quint test/simulation traces, Alloy `receipt.json` and SAT witness JSON. A counterexample ITF is retained when the verifier emits one. Its absence on successful verification is not evidence of a missing failure log. The nested verifier's exact process argv and isolated endpoint are in `quint-verify.log`. Alloy expectations are checked against all named commands: eleven checkpoint assertion checks require UNSAT (`expect 0`), and nine checkpoint witnesses require SAT (`expect 1`), with missing/duplicate/extra command results rejected. The supplementary quality-gate model adds three assertions and four witnesses.

For the quality-gate execution results, see `QUALITY_GATE_VERIFICATION.md`. See `VERIFICATION.md` for earlier checkpoint execution evidence and external constraints. No remote CI execution is implied by local checks.
