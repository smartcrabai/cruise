# Flow control

Mechanisms for controlling transitions between steps. By default, steps run in YAML declaration order; `next` / `skip` / `when` / `if` / `timeout` express branches, loops, skips, and failure handling.

## `next:` — explicit jump

```yaml
steps:
  step_a:
    command: echo "hello"
    next: step_c              # skip step_b and jump to step_c
  step_b:
    command: echo "skipped"
  step_c:
    command: echo "world"
```

For option steps, each option's `next:` selects the jump target. An option with `next: ~` (null) does **not** end the workflow — it falls through to the next step in YAML declaration order (the workflow ends only when the option step is the last one).

## `skip:` — skip a step

Accepts either a static boolean or a variable reference.

```yaml
steps:
  always_skipped:
    command: cargo fmt
    skip: true                # static boolean

  conditional:
    command: cargo fix
    skip: prev.success        # variable name (step is skipped if the value resolves to "true")
```

With a variable reference, the step is skipped when the variable's current value is the string `"true"`.

## `flag:` — run a step only when a flag is on

Declare the flag in top-level `flags:`. For compatibility, `flag: name` remains valid; `flag: [name_a, name_b]` accepts a non-empty list and uses ANY/OR semantics, so the step runs when at least one named flag is on. Every referenced name must be declared, and an empty list is invalid. A declared flag is off when absent; enable with `--flag NAME`, a comma-separated list or repeated options, or explicit `NAME=on|off|true|false` values. `cruise run` uses saved flags merged with explicit CLI overrides without a flag selector, including fresh runs and Run from `cruise list`. `cruise exec` and `force_exec` entry points prompt for declared flags when stdin is a TTY and no `-f/--flag` is supplied; dry runs, non-TTY input, and configs without declared flags skip that selector. Gates are allowed on regular steps (including `after-pr`), group and `workflow_call` call sites, and parallel parents; call-site gates apply to every expanded step. They are not allowed on steps inside a group definition, a callee's own steps, or parallel children. Flag-disabled steps are unioned with `skipped_steps`. CLI and WebUI skip selectors offer a flagged step only when its flag gate is enabled (at least one listed flag is on). Approve and Execute now select flags before skips unless `-f/--flag` is supplied; Execute now reuses that selection without a second execution-start prompt.

## `when: exists:` — skip unless a file matches

A pre-execution condition: the step is skipped when **no** file matches the glob. Relative globs are evaluated against the workflow working directory; absolute globs are used as-is. Variable references inside the glob are resolved first.

```yaml
steps:
  migrate:
    when:
      exists: "migrations/*.sql"   # skipped when no .sql file exists
    command: ./run-migrations.sh
```

- Usable on regular steps, `after-pr` steps, steps inside group definitions, and `parallel` children (children are validated by the same rules).
- An empty glob, or a syntactically invalid glob, is a validation error. Globs containing `{...}` variable references skip static validation and are checked at runtime instead.
- I/O errors during glob evaluation are treated as "matched" (the step runs) with a warning.
- `skip:` is evaluated first; `when.exists` glob I/O only happens when the step is not already skipped.

## `if: file-changed:` — loop back

Before the step runs, cruise takes a snapshot of the workspace. If files change during execution, the workflow jumps to the named target. A common pattern is rerunning tests whenever a review step modifies code.

```yaml
steps:
  test:
    command: cargo test
  review:
    prompt: "Review and fix issues."
    if:
      file-changed: test      # if review modified files, jump back to test
```

When no files change, the workflow proceeds to the next step normally (or follows `next:` if set).

> Conditional cycles are allowed when a normal exit is possible. Execution preflight rejects a reachable cycle only when no normal exit is reachable from the actual start position, considering configured and user-selected skips. A branch that may enter an exitless cycle produces a warning, not a blanket rejection. Runtime edge budgets still apply.

Use `cruise workflow doctor <path>` to inspect routing and graph diagnostics without running the workflow. `unreachable_step` is a warning relative to the selected flags, all off by default; use `-f NAME` to check a different selection. `no_normal_exit` is an error when the start cannot reach a normal exit and reaches a cycle. `cycle_may_not_exit` warns when normal exit is possible but a reachable cycle cannot exit. `--strict` makes warnings cause a nonzero exit. Runtime preflight does not emit doctor-only unreachable-step warnings.

## `if: head-changed:` — commit detection

Before a step runs, cruise reads the Git `HEAD` commit OID in the step's working directory (`git rev-parse --verify HEAD`). After the step finishes successfully, it reads `HEAD` again. Different values jump to the named target; equal values follow the normal transition (`next:` if set, otherwise the next step).

An unreadable `HEAD` (for example, a non-Git directory or an unborn repository) is recorded as `none`. Any different before/after values count as a change, including `none` to a commit or a commit to `none`; `none` to `none` is unchanged. This detects committed revisions only: untracked, ignored, or uncommitted file changes do not trigger the jump.

```yaml
steps:
  repair:
    prompt: "Fix the CI failure and commit the verified fix."
    if:
      head-changed: sync-base
```

### Constraints on `if.head-changed`

- Step-level only; rejected in group-level `if:`.
- Cannot coexist on the same step with `if.file-changed`, `if.no-file-changes`, or `return`.
- Allowed on `after-pr` steps.
- A triggered jump uses the same loop-protection budget as `if.file-changed`.


## `if.no-file-changes` — detect no-change

Specifies behavior when a step completes without modifying any workspace files. The value is either `retry` or `failed`.

```yaml
steps:
  implement:
    prompt: "Implement {plan}"
    if:
      no-file-changes: failed        # abort with Failed if no files changed

  fix:
    prompt: "Fix the issue"
    if:
      no-file-changes: retry         # re-execute the same step until files change
```

### Constraints on `if.no-file-changes`

- The value must be `retry` or `failed`; any other value (including the removed object form `{ fail: true }` / `{ retry: true }`) is a parse error.
- Cannot be used inside `after-pr` steps.
- Cannot be used in a group-level `if:`.
- Can coexist with `if: file-changed` on the same step, but then `file-changed` is **ignored entirely** — `no-file-changes` takes over change detection. Cannot coexist with `if.head-changed`.

> Migration: the legacy `fail-if-no-file-changes: true` field is rejected as an unknown field. Use `no-file-changes: failed` under the step's `if:` instead.

### Declaring intentional no-changes

Sometimes a step legitimately makes no file changes — for example, the plan explicitly says "don't add tests for this step" — and the agent reaching that conclusion again on every retry is not a bug to route around, it's the correct answer being rejected. Two ways to tell cruise the no-change is deliberate, both of which disable **both** actions (`failed` and `retry`) for that attempt (a `failed` step does not abort; a `retry` step does not re-run):

1. **Output marker** — the step's raw output contains a line starting with `NO_CHANGES_INTENTIONAL:` (leading whitespace on the line is ignored; trailing text on that line is the reason). Works with `command:` mode and jcode prompts since it's plain text scanning with no tool support required. A mid-line mention (e.g. quoted in passing, or inside a code block) does **not** count — the marker must anchor the start of a line.

   ```yaml
   steps:
     write_tests:
       prompt: "Add tests per {plan}. If the plan says not to add tests here, reply with a line starting with `NO_CHANGES_INTENTIONAL: <reason>` instead."
       if:
         no-file-changes: retry
   ```

2. **Structured SDK action** — SDK-mode agents can declare intentional no-changes through a structured action instead of relying on text matching. Schema-validated, it cannot be missed because of a typo in the marker. Available only on prompt steps with an `if.no-file-changes` condition. Command backends, including command model candidates, use the output marker.

Either path logs the declared reason (`intentional no-changes declared: <reason>`) so the decision stays visible in the run output even though it silently changes what would otherwise be a failure/retry.

Parallel children cannot make this declaration for their parent: child output markers remain inside the aggregate JSON, and children do not receive the structured action. A parent `if.no-file-changes` condition still evaluates file changes across the entire block.

Advisor steps ignore the `NO_CHANGES_INTENTIONAL:` marker and do not register the structured `skip_step` action. Any configured `if.no-file-changes` action still applies.

## `if: fail:` — failure handler

Specifies what to do when the step has a **recoverable failure**: a command exits non-zero, the step times out (see `timeout` below), a recoverable prompt error occurs, or a `no-file-changes: failed` directive triggers. A missing-model error from a jcode prompt bypasses `if.fail` and aborts the workflow. The value is either a step name (jump) or a mapping; only `{ retry: true }` re-executes the same step. `{}`, `{ retry: false }`, and mappings with unknown keys parse (`retry` defaults to `false`, unknown keys are ignored) and fall through to the normal transition without retrying.

```yaml
steps:
  test:
    command: cargo test
    if:
      fail: fix-test-error      # jump to fix-test-error when cargo test fails

  flaky_fetch:
    command: ./fetch.sh
    timeout: 5m
    if:
      fail:
        retry: true             # re-execute the same step on failure/timeout
```

### Constraints on `if.fail`

For [advisor steps](sdk.md#advisor-steps), provider errors, missing diff, and ordinary timeouts can take `if.fail`. Workspace changes, an unverifiable read-only snapshot, and interruption bypass that route and stop the run. In `builtin:tdd` the ordinary failure route bypasses `apply-advice`; successful advice always reaches it, even for `NO FINDINGS`.

- In `after-pr`, `if.fail` is supported only as a named jump on command steps and on the native `squash-merge: true` step; prompt steps and `{ retry: true }` are rejected there.
- On the native step, GitHub's confirmed behind/diverged base ancestry or `CONFLICTING`/`DIRTY` mergeability can route to `if.fail`; other readiness failures remain errors. The built-in `follow-up/sync-base` handler runs sync-base → resolve-conflict → push-after-sync → wait-ci → fix-ci-error. Only native `ResyncRequired` routing from `squash-merge` to its `if.fail` target starts a fresh after-PR pass: it resets `budgeted_traversals` for every after-PR edge except `squash-merge` → target and clears group retry counts, preserving edge traversal history. The resync edge remains capped at `max_retries`; generic `if.fail` retains shared budgets. Worst case: up to `max_retries` resyncs, each pass allowing up to `max_retries - 1` CI-fix iterations; zero retry budget permits no resync. This GitHub-only ancestry check does not change GitLab behavior.
- Cannot be used in a group-level `if:`.
- With `if.fail` set, recoverable prompt-step errors are caught and routed to the handler instead of aborting the workflow. Missing-model errors from jcode prompts bypass the handler and abort the workflow.
- Without `if.fail`, a failed command step does **not** abort the workflow — it proceeds normally and the next step can branch on `{prev.success}` / `{prev.stderr}`. A `no-file-changes` failure without `if.fail` aborts the workflow.
- Conditional cycles are allowed when a normal exit is possible. Execution preflight rejects a reachable cycle only when no normal exit is reachable from the actual start position, considering configured and user-selected skips. A branch that may enter an exitless cycle produces a warning, not a blanket rejection. Runtime edge budgets still apply.

## `quality_gates` — prompt-step verification

```yaml
steps:
  implement:
    prompt: Implement the change.
    quality_gates:
      - command: cargo test
      - command: cargo clippy
        timeout: 10m
    if:
      fail: recover
    next: done
  recover:
    prompt: Investigate the failed check.
  done:
    command: echo done
```

The non-empty list contains objects with a required nonblank `command`, an optional positive `timeout` (seconds, `m`, or `h`), and optional `stop_exit_codes` (a nonempty list of nonzero exit codes); unknown fields are rejected. After a successful prompt, gates run in order and stop at the first nonzero exit, timeout, or signal. The normal transition, including `if.file-changed` and `if.head-changed`, is applied only after all gates pass. Gates also run for the last step, but not for skipped or failed attempts or an attempt discarded by `if.no-file-changes: retry`.

Failure retries the same step using its existing self-edge budget, shared with other self-retries. The effective ceiling is `--max-retries`, then `max_retries`, then 3. With no earlier self-retries there are at most `1 + max_retries` gate attempts. At exhaustion, a named `if.fail: <step>` is taken; otherwise execution stops with `QualityGateExhausted`. `if.fail: {retry: true}` does not create a separate budget.

A gate exit code listed in `stop_exit_codes` means retrying cannot help (for example, missing prerequisites): cruise records no feedback, ignores the retry budget and `if.fail`, and stops with `QualityGateStopped`, using the sanitized gate output as the failure reason. Resuming the session reruns the same prompt step. The built-in UI E2E guard uses `stop_exit_codes: [75]`.

The next prompt receives a sanitized, bounded output excerpt as untrusted data. When available, a sanitized log is stored in session `artifacts/quality-gates/` outside the repository, subject to the artifact size limit. Feedback survives checkpoint/resume, clears when no retry is pending, and does not overwrite `{prev.*}`. The retry renders the same `{prev.*}` values as the first attempt, not the rejected output. Gate commands execute shell commands, so workflows must be trusted.

Only prompt and `prompt_file` steps may use gates, including prompt steps within groups. Parallel parents and children, `after-pr` steps, group and `workflow_call` call sites, and non-prompt steps reject them.

## `timeout:` — per-step time limit

Plain digits mean seconds; `m` / `h` suffixes mean minutes / hours. Applies to prompt, command, and parallel steps. For command arrays, each command gets its own timeout. A parallel parent limits the entire block and cancels unfinished children; a child timeout affects only that child. Option steps ignore `timeout`.

With `sdk: jcode`, a prompt attempt that fails, times out, or is interrupted also has the commands it started stopped before Cruise goes on. A detached command that cannot be traced may remain, and on Windows Cruise warns that it cannot confirm the stop.

```yaml
steps:
  long_task:
    prompt: "Refactor the module"
    timeout: 30m
```

- `"30"` = 30 seconds, `"5m"` = 5 minutes, `"1h"` = 1 hour. Empty, zero, or other suffixes are validation errors.
- A timed-out step is treated as **failed**: `if.fail` (if set) handles it; otherwise the workflow continues to the next step (like a failed command).

## Transition rules summary

1. If `skip` resolves to true, or `when.exists` matches no file → skip and go to next.
2. Execute the step (bounded by `timeout` if set).
3. Step has a recoverable failure (non-zero exit / recoverable prompt error / timeout / `no-file-changes: failed`) and `if.fail` is set → jump to its target, or re-execute on `retry: true`. A missing-model error from a jcode prompt bypasses `if.fail` and aborts the workflow.
4. `no-file-changes: failed`, no files changed, and no `if.fail` → stop with Failed.
5. `no-file-changes: retry` and no files changed → re-execute the same step without running gates.
6. After a successful prompt, run `quality_gates` if present. A `stop_exit_codes` status stops with `QualityGateStopped`; other failures retry the step while budget remains; on exhaustion, jump to a named `if.fail` target or stop with `QualityGateExhausted`.
7. `if.file-changed` and files changed → jump to target (ignored when `if.no-file-changes` is also set).
8. `if.head-changed` and `HEAD` changed → jump to target.
9. An option step's selected `next:` → go to that step (`next: ~` falls through to rule 10/11).
10. If `next:` is set → go to that step.
11. Otherwise → go to the next step in YAML declaration order.
12. If there is none → end the workflow.

## Loop protection

Every accepted transition is counted by its `from → to` pair, even when multiple conditions or options share that pair. Ordinary transitions consume the effective `max_retries` ceiling (CLI > YAML > default 3). User/configured skips and group-limit skips are recorded without consuming that budget. Completion does not consume a loop budget. Zero is not unlimited: it refuses the first budgeted transition. A rejected request is reported separately from the accepted counts and never increments them. Counter overflow is an error.

Conditional cycles are allowed when a normal exit is possible. Execution preflight rejects a reachable cycle only when no normal exit is reachable from the actual start position, considering configured and user-selected skips. A branch that may enter an exitless cycle produces a warning, not a blanket rejection. Runtime edge budgets still apply.
