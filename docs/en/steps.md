# Workflow step reference

**Languages:** [English](../en/steps.md)
<!-- sakoku-ignore-next-line -->
[日本語](../ja/steps.md) · [简体中文](../zh/steps.md) · [Index](README.md)

<a id="step-types"></a>
## Step Types

<a id="prompt-step-llm-call"></a>
### Prompt Step (LLM call)

Prompt steps can declare `quality_gates` to verify a successful attempt before advancing; see [Quality gates](workflow-control.md#quality-gates-quality_gates).

```yaml
steps:
  planning:
    model: claude-opus-4-5        # model to use (optional; overrides top-level model)
    instruction: |                # message displayed before the step runs (optional)
      Before planning, add any constraints or context:
    prompt: |                     # prompt body (use either prompt or prompt_file)
      Create an implementation plan for:
      {input}
    timeout: 10m                  # per-step timeout (optional; see Step Timeout)
    output_file: initial-state.md # save the response as a session artifact (optional)
    allow_commit: false           # default: guard this prompt from moving Git HEAD in this repository
    computer_use: true            # optional; jcode only; overrides top-level computer_use
    env:                          # environment variables for this step (optional)
      ANTHROPIC_MODEL: claude-opus-4-5
```

When `output_file` is set, cruise saves the completed backend response in the session's `artifacts/` directory outside the workspace. Later prompt bodies can read it with `{file:initial-state.md}`.

The response, also available as `{prev.output}`, is the text of the whole turn. With `sdk: jcode` and `sdk: devin` it contains every assistant message in order, separated by one blank line, so narration before a report and a closing remark after it are saved too. In `command:` mode it is everything the command prints to stdout; whether that includes earlier messages depends on the command.

`advisor: true` marks a top-level prompt as a [read-only advisor step](sdk.md#advisor-steps) and requires `output_file`.

An `instruction` is a message shown to the user immediately before a step runs, not a system prompt. If `{input}` is empty, the message is used as a multiline input prompt and the submitted text becomes `{input}`; otherwise it is displayed without being sent to the LLM.

Prompt steps are commit-guarded by default. SDK prompts also receive the implicit Git shell denials described under [Tool restrictions](sdk.md#tool-restrictions). `allow_commit: true` removes those denials and the guard, but not explicit `disallowed_tools`, and never grants broader permissions. Set it only when a prompt intentionally needs to create a commit or otherwise move Git `HEAD`; omitted and `false` values keep the guard enabled. The guard covers classic `command:` mode and `sdk: jcode`, while command and option steps remain unaffected.
Set `allow_commit: true` on the actual prompt, not on a `group:` or `workflow_call:` invocation.

For longer prompts, load the prompt body from a file with `prompt_file`:

```yaml
steps:
  implement:
    prompt_file: prompts/implement.md
```

| `prompt_file` value | Resolution |
| --- | --- |
| Absolute path | Used as-is |
| `~/...`, `~`, or `~user/...` | Expanded from the current user's or named user's home directory |
| `./...`, `../...`, or a bare file name | Relative to the directory containing the config file |
| GitHub blob/raw URL | Fetched from GitHub |
| Relative path inside a called workflow | Relative to the called workflow's directory (or remote directory) |

Absolute and `~` paths refer to the local filesystem. In a GitHub-hosted
workflow, relative non-URL values are resolved as paths in the remote directory; local
`~` paths are rejected. A direct GitHub blob/raw URL can be used explicitly.

<a id="command-step-shell-execution"></a>
### Command Step (shell execution)

```yaml
steps:
  run_tests:
    command: cargo test           # single command (required)
    timeout: 5m                   # per-step timeout (optional; see Step Timeout)
    env:                          # environment variables for this step (optional)
      RUST_LOG: debug

  lint_and_test:
    command:                      # list of commands: run sequentially, stop on first failure
      - cargo fmt --all
      - cargo clippy -- -D warnings
      - cargo test
```

`accepted_exit_codes` makes an ordinary command step mandatory (not a `parallel:` child). The list must contain `0`, with no duplicates. An allowed nonzero status leaves `{prev.success}` false; any unlisted status, signal, timeout, or launch failure stops the workflow rather than taking `if.fail`. Omit the field to keep normal failure routing.

<a id="parallel-steps"></a>
### Parallel Steps

Use `parallel:` to run named prompt or command steps concurrently within one
session. The next step starts after every child finishes.

```yaml
steps:
  checks:
    parallel:
      lint:
        command: cargo clippy -- -D warnings
      tests:
        command: cargo test
      review:
        prompt: Review the changes and report findings without editing files.
        timeout: 10m
    timeout: 15m
  summarize:
    prompt: "Summarize the check results: {prev.output}"
```

- All children start together in the session's existing working directory.
  Use independent commands or file edits; cruise does not isolate or merge child
  changes. Concurrent edits to the same files or Git state can conflict.
- Each child receives the same input and `{prev.*}` values from before the block. Environment precedence is workflow < parallel block < child. Children can use `model`, `env`, `skip`, `when`, and `timeout`; prompt children may also set `instruction`, `computer_use`, `permission`, `disallowed_tools` (the parent cannot), and `output_file`. Parallel `instruction` is noninteractive and requires nonempty runtime input. Supply input or use a preceding sequential instruction step; otherwise execution returns an error without opening an input editor. Command arrays remain sequential per child.
- After joining, `{prev.output}` is a JSON object keyed by child name in YAML declaration order. Each entry has `output` (prompt text, or `null` for commands), `stderr` (including execution errors), `success`, and `skipped`. `{prev.success}` is true when every child succeeded or was skipped; `{prev.stderr}` combines child errors with their names.
- A child failure does not cancel siblings. The block counts as one step and one failure at most, following normal step failure semantics. Put `if.fail` or `next` on the parent; a retry reruns the entire block.
- A child timeout affects only that child. A parent timeout cancels unfinished children and waits for them to stop before taking the failure path.
- Parallel blocks also work inside `groups`, `after-pr`, and called workflows.
  Children must be prompt/command steps; child `next`, `if`, `option`,
  `plan`, `group`, `workflow_call`, nested `parallel`, `flag`, and
  `allow_commit: true` are rejected. Configure flow control on the parent (including `flag`) and
  perform commits in a subsequent sequential step.

<a id="step-timeout"></a>
### Step Timeout

Prompt, command, and parallel steps may set `timeout:` to abort the step if it runs too long (option steps ignore it; in a command array each command gets the timeout; on a parallel block it limits the whole block). Accepted formats:

| Suffix | Meaning | Example |
|--------|---------|---------|
| (none) | Seconds | `timeout: "30"` |
| `m` | Minutes | `timeout: 5m` |
| `h` | Hours | `timeout: 1h` |

When a timeout fires:

- **Command steps**: the child process is killed and `{prev.success}` is `false`. Required commands with `accepted_exit_codes` stop the workflow; other commands follow normal failure routing (`if.fail`).
- **Prompt steps**: the LLM call is aborted and the step is treated as a failure.

With `sdk: jcode`, when a prompt attempt fails, times out, or is interrupted, Cruise also stops the commands that attempt started (including background ones) before going on. It only stops processes that descend from the attempt's private jcode runtime or carry its private `JCODE_HOME`. Commands left by a successful attempt are not stopped. A command that detached itself and can no longer be traced may keep running; on macOS this includes detached system binaries, which hide their environment. On Windows Cruise stops what it can find and warns that it cannot confirm the rest.

Invalid timeout strings are rejected at config validation time. Timeouts are also honoured for steps defined inside groups and `after-pr`.

<a id="option-step-interactive-selection"></a>
### Option Step (interactive selection)

Each item in `option` is either a `selector` (menu choice) or a `text-input` (free-text prompt). The optional `plan` field resolves to a file path whose contents are displayed in a bordered panel before the menu is shown:

```yaml
steps:
  review_plan:
    plan: "{plan}"               # optional: display contents of this file before the menu
    option:
      - selector: Approve and continue   # shown in selection menu
        next: implement
      - selector: Revise the plan
        next: planning
      - text-input: Other (free text)    # shows a text prompt when selected;
        next: planning                   # entered text is available as {prev.input}
      - selector: Cancel
        next: ~                          # null/omitted next falls through to the
                                         # next declared step; the last step ends the workflow
```

<a id="post-pr-automation-after-pr"></a>
## Post-PR Automation (`after-pr`)

For host-created commit and PR body formatting, see [Commit and PR Templates](configuration.md#commit-and-pr-templates).

Use `after-pr` for steps that should run automatically after `cruise run` successfully creates a pull request. `after-pr` uses the same step format as `steps`, so you can define inline or file-backed prompt steps (`prompt` / `prompt_file`), command steps, and grouped steps there as well.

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

`after-pr` steps run only after PR creation succeeds. They can use all normal template variables plus the PR-specific variables listed below.

Prompt steps in `after-pr` are guarded by the same default. Set `allow_commit: true` individually for an after-PR prompt that needs to advance `HEAD`.

Built-in post-PR prompts are instructed not to commit, push, or call the forge. The host commits validated conflict resolutions and pushes only to the bound PR/MR branch. CI repair uses evidence for the current head: when the host verifier can run, it verifies the exact staged repair before publication; otherwise Cruise warns, publishes without host verification, and relies on CI for the pushed head. Cruise then checks CI again, requests one eligible retry per head in the session, or stops without merging. Running the session again after such a stop checks CI on the current head instead of reusing the earlier decision. The native merge step still checks readiness independently. On GitHub, if `wait-ci` reaches its 55-minute deadline while checks are still queued or running (for example, jobs waiting for a runner), the native merge keeps waiting: each poll that sees current-head CI still pending restarts its 10-minute readiness budget, for up to 60 minutes after the merge step starts. A CI failure, conflict, or review requirement still ends the wait immediately, as before, and other pending states (unknown mergeability, unregistered CI) keep the 10-minute limit.

Built-in `sync-base` uses `git merge --ff --no-edit`: it fast-forwards when possible regardless of `merge.ff`, merges divergent branches locally, and still stops on conflicts for resolution.

Before committing a conflict resolution, the host refuses edits to tracked files outside the recorded conflict paths and any added or removed untracked, non-ignored path. Ignored paths are not compared: the host stages only the conflict paths, so ignored files never enter the commit, and the resolver's checks may create, rewrite, or prune ignored caches such as `node_modules/.vitest-cache` or `tsconfig.tsbuildinfo`.

If `push-after-sync` failed and the conflicted merge was then aborted (`git merge --abort`), running the session again restarts after-PR at `sync-base` instead of retrying the commit, which needs the recorded `MERGE_HEAD`. Cruise does this only when the worktree is on the recorded PR branch at its pre-merge HEAD, with no merge in progress, no unmerged path, and no tracked or untracked, non-ignored change; otherwise the session fails as before. The new sync records a fresh conflict, and the resolver runs again.

On GitHub, when every failed check is an Actions job that GitHub cancelled because no runner acquired it, the built-in `rerun-unacquired-ci` step reruns the failed jobs (`gh run rerun --failed`) and returns to `wait-ci` without the repair prompt. The host confirms each such job through the API: conclusion `cancelled`, no assigned runner, no steps, and the check-run failure annotation `The job was not acquired by Runner ...`. The CI evidence records this as `Runner unacquired (host-verified)`. If genuine failures are mixed in, the repair prompt handles them as before and nothing is rerun automatically: a repair pushes a new head that runs CI again, and `--failed` would also rerun the genuine failures. Each PR head gets at most `ci_unacquired_rerun_max_attempts` reruns (default `2`; `0` disables them), counted in the session so a resumed session does not reset the count. At the limit, the repair prompt receives the evidence and returns `wait`, so the run stops without merging with a message naming the limit. These reruns also use the workflow's `max_retries` edge budget. GitLab is unchanged. Sessions created before this step existed keep their saved after-PR steps and do not rerun automatically.

On GitHub, a failing commit status or a failing check run of another app (external CI) also enters the CI evidence, marked `External`, with its name, state, description (a check run's output title and summary), and target or details URL. The host requeries these from the PR head itself, so evidence with only such a failure is still complete. They have no log the host can read, and the host never retries them: the repair prompt fixes one only when its description, details, or a local reproduction shows an in-scope cause, and otherwise returns `wait`, which stops the run with a message naming the external checks to fix or rerun in their CI service. GitLab is unchanged.

**Premise check before a third fix.** The host counts fixes that failed against the same gate: a failing CI check that `wait-ci` reports again after a host-committed repair, or a findings-ledger ID that a TDD apply round attempted and left `persists`. A pass resets the count (every CI check passing, or the ID becoming `resolved` or `wont-fix`). Once two fixes have failed against one gate with no premise tested since, `ci-premise-check` (after-PR) or `verify-review/premise-check` (TDD) routes through a read-only premise step before the next fix. It writes the premise those fixes shared, runs a probe whose result would differ if the premise were false, and records `held`, `refuted`, or `no shared premise` per gate in `premise/ci.md` or `premise/review.md`; the next fix prompt receives that record. The host stops the run if the step changed the workspace. A report missing a gate or field is returned to the TDD step as feedback, and stops an after-PR run. The step uses no fix budget. Counts are kept in the session's `premise/state.json` across resume and base resync.

`require_bubblewrap: true` and daemon environment variable `CRUISE_JCODE_BUBBLEWRAP=1` request Linux jcode Bubblewrap isolation. Cruise probes availability once per process. Ordinarily, if the build lacks `jcode-bubblewrap`, the host is not Linux, or the probe fails, the step runs unconfined with a warning; the `command:` backend is also allowed unconfined. A strict candidate-object chain whose effective candidates include a command backend instead keeps only isolatable jcode candidates and stops before launch when isolation is unavailable, when no such candidate remains, or when isolation initialization fails. Built-in conflict, CI repair, and review prompts keep `require_bubblewrap: true`. On macOS or another host without usable Bubblewrap, an enabled after-PR run can therefore create the PR and then stop before the first required follow-up step launches an agent; flag-off unreachable after-PR steps do not reject the workflow. See [SDK mode](sdk.md#sdk-mode) for the full strict/lenient matrix.

For automatic CI repair commits, the host verifies the exact staged repair before commit when Bubblewrap is available and `CRUISE_CI_VERIFY_SCRIPT` is set; otherwise Cruise warns, commits and pushes without host verification, and relies on CI for the pushed head. A configured verifier that fails blocks the commit. Set `CRUISE_CI_VERIFY_SCRIPT` in the daemon's environment to an absolute path to a trusted, single-link shell script outside the worktree that group and other users cannot write. Its pass/fail policy must not come from scripts in the candidate. It runs with the candidate read-only at `/candidate`, private `/tmp`, and no network or inherited credentials. Unsupported trees (for example, a symlink or submodule) are not published. Saved session snapshots retain their original workflows.

A GitLab merged-results pipeline on a temporary merge SHA does not authorize a retry or automatic CI repair; this requires evidence for the source head.

<a id="review-loop-github-review"></a>
### Review loop (`github-review`)

An explicit `after-pr` step can handle review bots such as CodeRabbit. The general-purpose built-ins do not add it; `builtin:pr-review-fix` uses it for an existing PR.

```yaml
after-pr:
  coderabbit:
    github-review:
      bots: ["coderabbitai[bot]"]   # any one of these reviewing the current PR head ends the wait
      max-iterations: 3             # default 3
    prompt: |
      Fix the review comments without staging, committing, or pushing.
      Reply with the requested JSON describing each thread.
    allow_commit: true
    timeout: 30m                    # required; bounds the whole loop
    output_file: review-report.json # optional iteration report in the session artifacts
```

In bot mode, each iteration waits for one of the listed bots to review the current head commit, then fetches all unresolved threads started by that bot (across all pages). In all-reviewer mode, it fetches eligible unresolved threads immediately without waiting for a new review.

Both modes append thread data to the prompt and require JSON only: `{"actions":[{"thread_id":"...","reply":"optional","resolve":true}]}`. Here `allow_commit: true` authorizes Cruise, not the prompt, to commit and push validated edits on the current PR branch. Cruise posts replies and resolves threads through `gh api graphql` only after that publication succeeds, or after confirming no edits are needed. The step requires authenticated `gh`, is valid only directly under `after-pr`, and marks the run `Failed` on error.

The default `reviewers: bots` preserves this behavior and requires a nonempty, unique `bots` list. To process existing human and bot feedback, use `github-review: { reviewers: all, max-iterations: 3 }` and omit `bots` or specify an empty list. This mode does not wait for a new review. Cruise checks each thread author's repository collaborator permission before passing thread text to the agent; only authors with `write`, `maintain`, or `admin` are eligible. The loop succeeds when no eligible unresolved threads remain and fails if eligible threads remain at the iteration limit.

<a id="variable-reference"></a>
## Variable Reference

Commit and PR templates use a separate [allowed vocabulary](configuration.md#commit-and-pr-templates), which does not include `{plan}`. The `{plan}` below remains a session plan file path.

Advisor steps leave `{prev.output}`, `{prev.stderr}`, and `{prev.input}` unchanged. To read advice, use `{file:<output_file>}` with the configured output artifact name.

| Variable | Description |
|----------|-------------|
| `{input}` | Initial input from CLI argument or stdin; for `--skip-planning` / input-as-plan sessions (`input_as_plan: true`) it resolves to the current `plan.md` content |
| `{prev.output}` | Previous prompt output (all assistant messages of the turn), or a parallel block's JSON results keyed by child name |
| `{prev.input}` | User text input from the previous option step |
| `{prev.stderr}` | Previous command/prompt stderr, or a parallel block's combined stderr and execution errors prefixed by child name |
| `{prev.success}` | Previous command success, or parallel block success (`true`/`false`; skipped children count as successful) |
| `{plan}` | Session plan file path (set automatically by `cruise run`) |
| `{file:name}` | UTF-8 contents of a relative session artifact named `name`; prompt fields only, loaded immediately before execution |
| `{plan.language}` | Effective language used for built-in planning prompts (from `CRUISE_LANGUAGE_PLAN`, `languages.plan`, the legacy field, locale inference, or the default) |
| `{pr.number}` | Pull request number, available after a PR has been created |
| `{pr.url}` | Pull request URL, available after a PR has been created |
| `{pr.language}` | Effective language used for PR title/body generation (from `CRUISE_LANGUAGE_PR`, `languages.pr`, the legacy field, locale inference, or the default) |
| `{cruise.bin}` | Path of the running Cruise executable, as one word for the step shell (single-quoted for `sh`; on Windows a path without spaces, using the 8.3 short name when needed). Built-in steps call `{cruise.bin} internal ...` so they never run a different `cruise` version found on `PATH`. Built-in session snapshots saved before this variable existed get the same treatment for their `cruise internal ...` commands when loaded; user-authored workflows are unchanged |

> **Note:** `{model}` is **not** a template variable -- it is a special placeholder resolved only within the top-level `command` array. It is not available inside `prompt`, `prompt_file`, `instruction`, or `command` step fields.

Literal braces are escaped Rust-`format!`-style: `{{` -> `{` and `}}` -> `}` (e.g. `"{{input}}"` resolves to the literal string `"{input}"`, not a lookup of `input`). An unclosed `{`, a lone `}`, or an empty `{}` is a template syntax error, as is referencing an undefined variable.
