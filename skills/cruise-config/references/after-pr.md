# `after-pr`: steps that run after PR creation

Steps that run automatically after `cruise run` creates a pull request via `gh pr create` (or `glab mr create` for GitLab; detect it with a `case "{pr.url}" in */-/merge_requests/*)` branch and use `glab` instead of `gh`, as the builtin config does), or on the existing PR in a PR review-fix session. The format is identical to top-level `steps:` — inline or file-backed prompt steps (`prompt` / `prompt_file`), command steps, option steps, parallel prompt/command blocks, `workflow_call` call sites, and group calls are all supported. Built-in `merge` opt-in also runs the configured after-PR prelude before its native final squash step.

`tdd` and `research` declare `after_pr` and `merge`, both off by default; `research` is `create_pr: false`, so its flags are skipped with a reason. `refactor`, `add-tests`, `add-formal-specs`, and `security` declare neither flag and have no after-PR steps, even with `--no-force-exec`. `tdd` and `refactor` additionally declare the single `e2e` flag and `formal_methods`. `pr-review-fix` declares no flags. `-f after_pr` runs the after-PR prelude without merging. `-f merge` runs that same prelude once, then attempts the final native squash step. The implication does not add or change an `after_pr` entry in the saved sparse flag map. `e2e` enables applicable web, mobile, and desktop UI E2E; there are no separate browser/app flags.

The built-in `sync-base` uses `git merge --ff --no-edit`: fast-forward when possible, a local merge when divergent, and guarded resolution on conflict, regardless of local `merge.ff`.

```sh
cruise plan -c builtin:tdd -f merge "task"
cruise plan -c builtin:tdd -f e2e,merge "task"
```

## Basics

```yaml
steps:
  implement:
    prompt: "{input}"
  test:
    command: cargo test

after-pr:
  notify:
    command: "echo 'PR #{pr.number} created: {pr.url}'"
  label:
    command: "gh pr edit {pr.number} --add-label enhancement"
```

## `{pr.*}` variables

PR creation info becomes available inside `after-pr` steps.

| Variable | Description |
|----------|-------------|
| `{pr.number}` | PR number |
| `{pr.url}` | PR URL |

Regular variables (`{input}`, `{plan}`, etc.) remain usable.

Prompt steps in `after-pr` are commit-guarded by default just like prompts in the main workflow. If an after-PR prompt must intentionally update the PR branch, set `allow_commit: true` on that prompt:

```yaml
after-pr:
  resolve-conflict:
    allow_commit: true
    prompt: "Resolve the conflict, stage the files, and commit"
```
This opt-out is limited to that prompt step and bypasses all commit-guard behavior for it. Guarded prompt attempts to move `HEAD` fail with a commit-guard violation; cruise may restore the original branch reference without resetting the index or worktree, but the step still fails. Command and option steps are not guarded. `allow_commit: true` cannot be placed on a group or workflow-call invocation; put it on the expanded prompt step.


## `github-review`

A prompt step in `after-pr` with `github-review:` processes eligible unresolved threads and applies the prompt's reply/resolve decisions, repeating up to `max-iterations` (default `3`) until no eligible threads remain. Bot mode waits for a listed bot to review the PR head before fetching its threads. All-reviewer mode immediately fetches eligible unresolved threads without waiting. `timeout` bounds the whole loop. Unlike other after-pr steps, a failure here fails the run.

```yaml
after-pr:
  address-review:
    github-review:
      bots: ["copilot-pull-request-reviewer"]
      max-iterations: 3
    timeout: 30m
    output_file: review-report.json # Optional iteration report
    prompt: "Address the review threads on PR #{pr.number}"
```

Rules: only directly in `after-pr` (not in `steps`, groups, or `parallel` children), exactly one of `prompt` / `prompt_file`, `timeout` required, `bots` unique, and no `command` / `option` / `parallel` / `group` / `workflow_call`.

`reviewers: bots` is the default and requires a nonempty `bots` list. Alternatively, `reviewers: all` accepts omitted or empty `bots` and immediately processes existing unresolved threads without waiting for a review. Before the prompt sees thread text, Cruise checks each author's collaborator permission; only `admin`, `maintain`, and `write` are eligible. A 404 is treated as no permission, while other lookup failures fail the step. Excluded unresolved IDs appear in the report and do not prevent success. The loop succeeds when no eligible threads remain, fails when an iteration leaves the eligible unresolved ID set unchanged, and fails if eligible threads remain at `max-iterations`. `builtin:pr-review-fix` uses this mode with `allow_commit: true`, a 60-minute timeout, three iterations, and `review-report.json` as its output.

```yaml
after-pr:
  address-review:
    github-review: { reviewers: all, max-iterations: 3 }
    timeout: 60m
    allow_commit: true
    output_file: review-report.json
    prompt: "Address the eligible review threads on PR #{pr.number}"
```

## Opt-in native synchronous squash merge

`tdd` and `research` have an explicit, default-off `merge` flag. The built-in after-PR prelude uses `flag: [after_pr, merge]` on its `follow-up` workflow call, propagated to the expanded steps of `tdd` and `research`, so either flag runs it; the native final action is gated only by `merge`. `-f merge` therefore runs the prelude even when `after_pr` is off, and the prelude runs once. `-f after_pr` alone never merges. No PR is created or merged when the workflow has `create_pr: false` (including `research`), uses `exec`/current-branch mode, or has no commits eligible for PR creation; opted-in actions are skipped with a reason. The merge flag does not override read-only or no-PR policy.

`tdd` and `research` share the prelude `pr-ready` →
`sync-base` → `resolve-conflict` → `push-after-sync` → `wait-ci` →
`rerun-unacquired-ci` → `ci-premise-check` → (`ci-premise` →
`ci-premise-record` →) `fix-ci-error` → `finish-ci-fix` → `wait-ci`. Each caller passes its conflict prompt and task-specific scope
into the shared resource, which owns the common CI repair prompt. Before
`push-after-sync` commits a resolution, the host refuses tracked edits outside
the recorded conflict paths and added or removed untracked, non-ignored paths;
ignored caches the resolver's checks write are not compared. Resuming a
failed `push-after-sync` after its merge was aborted on an otherwise clean
checkout restarts at `sync-base`. `wait-ci`
allows up to 60 minutes. For a confirmed current-head GitHub conflict, it exits promptly after validating the commit and rollup unless CI reports a failure. Failed CI retains its diagnostic and repair path, including waiting for running Actions suites. A stale PR head still observes the propagation grace period. If CI is still running at its deadline with no failed
rollup, it reports pending without invoking repair. If a GitHub rollup is
already failing, `wait-ci` keeps polling attached Actions suites until they
finish or the deadline; the deadline preserves the failure and invokes repair.
When the current head has no registered checks, `wait-ci` finishes only after two complete reads confirm no rollup contexts or GitHub Actions suites and GitHub reports clean mergeability. Pending/failing states, incomplete responses, and API/auth errors are not treated as an empty CI result.

On a CI failure, `rerun-unacquired-ci` (`{cruise.bin} internal
rerun-unacquired-ci`, `next: wait-ci`, `if.fail: ci-premise-check`) reruns the
failed jobs with `gh run rerun --failed` only when every failed check is a
GitHub Actions job that no runner acquired. The host confirms this through the
API (conclusion `cancelled`, no runner, no steps, and the check-run failure
annotation `The job was not acquired by Runner ...`) and records it in the
evidence as `Runner unacquired (host-verified)`. It reruns at most
`ci_unacquired_rerun_max_attempts` times per PR head (application config,
default `2`, `0` disables; set with `cruise config
--set-ci-unacquired-rerun-max-attempts <N>`), counted in
`ci-followup/unacquired-reruns.json` in the session so resuming never
recounts. Mixed failures, other forges, a spent limit, or any refusal go to
`ci-premise-check` and then `fix-ci-error`; mixed failures are not rerun because a repair pushes
a new head and `--failed` would also rerun the genuine failures.

On GitHub the evidence also lists failing commit statuses and other apps'
check runs as `External` checks (name, state, description, target or details
URL), requeried by the host from the PR head. They have no host log and are
never retried; `fix-ci-error` repairs one only when its description or a local
reproduction shows an in-scope cause, otherwise `wait` stops the run naming
the external checks.

`ci-premise-check` (`{cruise.bin} internal premise-check ci`) exits 0 and
continues to `fix-ci-error` unless two host-committed repairs already failed
against a still-failing check with no premise tested since; then it exits 1
and `if.fail` runs the read-only `ci-premise` prompt (premise, probe,
observation, and `held`/`refuted`/`no shared premise` per check in
`premise/ci.md`) and `ci-premise-record`, which stops the run on an
incomplete report or any workspace change. `fix-ci-error` always receives
`premise/ci.md`. Counts live in `premise/state.json`; every check passing
resets them.

On failure, `fix-ci-error` receives the prior wait diagnostic, enumerates all
non-success checks for the current head, and reads logs (including canceled or
timed-out jobs). If diagnostics are empty or truncated, it queries the
provider directly. It reproduces the corresponding CI commands, fixes all
genuine in-scope failures in one pass, and runs relevant formatters, linters,
and tests before committing. Unrelated or flaky jobs are rerun once or
reported clearly; a repair with no file changes does not loop. When the repair
decides to wait, the run stops unmerged; running the session again checks CI
on the current head instead of reusing that decision. Changed fixes
still route through base synchronization, push, and another CI wait. New
expanded IDs are `follow-up/pr-ready`, etc. The native `squash-merge` remains
the final direct root step, never inside the callee. Existing session
snapshots and saved IDs are not migrated.

Installed binaries resolve this internal shared resource from embedded data,
without filesystem fallback. Direct local loads of `builtin/*.yaml` use normal
relative files. Ejected workflows are self-contained and contain the expanded
steps, not shared-resource dependencies, so they work outside the source tree.

The native action is a direct final step in `after-pr`, never a prompt or command:

```yaml
flags:
  merge:
    description: Run after-PR automation and synchronously squash-merge

after-pr:
  squash-merge:
    squash-merge: true
    flag: merge
    timeout: 10m
    if:
      fail: follow-up/sync-base
```

`squash-merge: true` is valid only on the final direct step in `after-pr`, with exactly `flag: merge` (a single-name string or one-element list). It is forbidden in the main workflow, group definitions or calls, workflow calls, and parallel parents or children. Do not add `prompt`, `prompt_file`, `command`, `option`, `output_file`, `model`, `computer_use`, `permission`, or `allow_commit`; compatible common fields such as `env`, `timeout`, `skip`, and `when` may be used. The timeout bounds the synchronous operation.

`if.fail` is supported in `after-pr` only as a named jump on command steps and on the native `squash-merge: true` step; prompt steps and `{ retry: true }` remain invalid there. In the built-ins, the native handler routes confirmed GitHub behind/diverged ancestry or `CONFLICTING`/`DIRTY` mergeability into the existing recovery path. It does not make other readiness failures retryable.

The native operation supports GitHub and GitLab and fails closed unless fresh provider state and local state are ready: the PR/MR must be open and non-draft, the worktree clean, local `HEAD` equal to the remote source head, applicable CI checks for that source head passed, required reviews and provider policy satisfied, and mergeability current. Pending, unknown, failed, or otherwise unfulfilled requirements reject the merge, except for the confirmed GitHub base-sync cases below. The merge request includes an expected-head guard so a head race cannot merge a different revision. It requests squash synchronously; it does not enable auto-merge, bypass protections/admin rules, use a merge queue, or request source-branch deletion. GitHub uses its synchronous REST merge endpoint via `gh api`, not `gh pr merge`; queues that cannot preserve synchronous squash semantics are rejected. A same-head PR/MR already merged is idempotently accepted without another write.

On GitHub, the native merge and built-in `follow-up/wait-ci` share CI readiness. A registered `statusCheckRollup` must match the expected local `HEAD` and be `SUCCESS`. A checkless current head is confirmed only by a null rollup or a current-head `SUCCESS` rollup with zero contexts, a complete check-suite query with zero GitHub Actions workflow runs, and `mergeable=MERGEABLE` plus `mergeStateStatus=CLEAN`. Pending/expected/failing rollups, stale head data, any GitHub Actions suite without a matching rollup, incomplete/malformed pages, and API/auth errors are never treated as no checks; they remain pending or reject. When branch rules are readable, every configured required status context must be present on the current head. Every GitHub Actions check suite on that commit with a `workflowRun` must be `COMPLETED`; a completed suite with a failing conclusion fails CI. Suites without `workflowRun` (for example, from third-party apps) do not block. CI readiness must hold for two consecutive polls; any non-ready poll resets the streak. A PR-head mismatch stays pending for up to 90 seconds to allow API propagation; if it catches up in time, readiness can succeed, but a persistent mismatch after the grace or overall deadline fails. The built-in `wait-ci` keeps its existing `head_mismatch` diagnostic. It polls every 5 seconds for up to 55 minutes within its 60-minute step timeout; native GitHub merge polls every 2 seconds for up to 10 minutes, subject to a shorter step timeout. Slow CI extends that budget: when `wait-ci` hands over at its deadline with registered current-head checks still queued or running, each merge poll that still sees them pending restarts the 10-minute budget, for up to 60 minutes after the merge step starts. A failed check, conflict, or review requirement still ends the wait immediately; missing registration and unknown mergeability keep the 10-minute limit. These GitHub-specific details do not change GitLab readiness behavior.

Immediately before a native GitHub merge, Cruise uses GitHub's compare API to check whether the PR includes the current base. A confirmed behind/diverged result, or `CONFLICTING`/`DIRTY` mergeability, is a distinct retryable outcome. The built-in native step routes it with `if.fail: follow-up/sync-base`, then through `sync-base` → `resolve-conflict` → `push-after-sync` → `wait-ci` → `fix-ci-error`. Only native `ResyncRequired` routing from `squash-merge` to its `if.fail` target starts a fresh after-PR pass: it resets `budgeted_traversals` for every after-PR edge except `squash-merge` → target and clears group retry counts, preserving edge traversal history. The resync edge remains capped at `max_retries`; generic `if.fail` retains shared budgets. Worst case: up to `max_retries` resyncs, each pass allowing up to `max_retries - 1` CI-fix iterations; zero retry budget permits no resync. Other readiness failures still fail, and the ancestry check/retry routing are GitHub-only; GitLab behavior is unchanged.

For private GitHub repositories, the plan limitation is recognized only when branch-rule lookup returns a structured HTTP 403 with the exact message `Upgrade to GitHub Pro or make this repository public to enable this feature.` Current PR, CI, and review checks still apply; Cruise submits only the guarded synchronous merge request, and GitHub enforces branch rules that could not be listed. Other lookup failures remain fatal.

After the request, Cruise rechecks provider state and reports success only when the expected head is confirmed merged. A failed or unknown native merge outcome, or any fatal after-PR error, keeps the session and worktree and prevents `cleanup_after_pr` cleanup. Run resumes the checkpointed after-PR node and retry counts without rerunning the main workflow or publishing the PR again. Saved flags apply with explicit overrides. Legacy sessions without an after-PR stage marker restart the after-PR phase because their exact node and counters were not saved. A session marked as after-PR fails closed if its checkpoint is missing or incompatible. When `merge` is off, warning-only failures from ordinary after-PR steps do not by themselves prevent configured cleanup.

The existing **Merge PR** action in `cruise list` and the WebUI remains a separate human-confirmed operation with its existing cleanup behavior and GitHub-only limitations. Native workflow merge is not a replacement or global default.

## Constraints

- **After-PR errors:** without native merge opt-in, errors from ordinary `after-pr` steps are warnings except cancellation, missing jcode models, and `github-review` failures, which propagate. With native merge opted in, actual execution errors anywhere in the after-PR run, including before the native step, are fatal and suppress post-PR cleanup. A nonzero command exit status remains command-as-data under existing semantics; the native action independently rechecks current readiness instead of trusting command output.
- **`if.no-file-changes` is forbidden**: rejected for the same reason.
- **`if.fail`:** supported only as a named jump on command steps and on the native `squash-merge: true` step; rejected on prompt steps and as `{ retry: true }`.
- **`if.head-changed`:** allowed on `after-pr` steps.

Regular transition rules (`next` / `skip` / `when.exists` / `if.file-changed` / `if.head-changed`) work as usual.

## Related: `cleanup_after_pr`

To automatically delete the local git worktree and branch after the PR has been created, set `cleanup_after_pr: true` at the top level. This runs after all after-PR steps complete. A fatal after-PR error or unconfirmed native merge outcome retains the session and worktree and prevents cleanup; warning-only failures from ordinary after-PR steps with native merge off do not by themselves prevent cleanup. See [top-level.md](top-level.md#cleanup_after_pr) for details.
