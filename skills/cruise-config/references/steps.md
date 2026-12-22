# Step types and file-backed prompts

Each step primarily holds one of `prompt` (an inline LLM prompt, or a prompt loaded
from `prompt_file`), `command` (shell execution), `option` (interactive
selection), `parallel` (concurrent prompt/command children), or native
`squash-merge` (a synchronous squash action valid only as the final direct step
in `after-pr`). A step that only holds `group:` (a group call) is the exception
— see [groups.md](groups.md).
A pure `workflow_call:` call site (optionally with `with`, `skip`,
`when`, `next`, or `flag`) is also accepted during config loading and expanded into
executable steps, including under `after-pr`; it cannot be nested in a group.
Every other step field on the call site is rejected: `model`, `prompt`,
`prompt_file`, `instruction`, `plan`, `option`, `command`, `parallel`,
`group`, `if`, `timeout`, `env`, `allow_commit`, `computer_use`, `permission`, `subagent_model`, `disallowed_tools`,
`output_file`, and `squash-merge`.

`parallel:` is a container step for concurrent prompt/command children (see below).
`permission: read-only | edit | full` can be set on a `prompt` or `prompt_file`
step (or a parallel prompt child) to override the workflow default. It is
rejected on group calls, `workflow_call`, and parallel wrappers, and
`read-only`/`edit` are rejected with command-only backends/chains; in a mixed
candidate chain, these prompts skip command candidates and use remaining Jcode
candidates in order. `read-only` cannot be combined with `allow_commit: true`,
and a parallel block containing a read-only child may only contain read-only
prompt children. Read-only is
enforced by tool restrictions plus a workspace snapshot diff, not a sandbox.

`disallowed_tools` accepts SDK-neutral `web`, `subagent`, `mcp`, `mcp:<name>`,
and `shell:<prefix>` entries on prompt steps and parallel prompt children only.
Unknown MCP names are errors. Workflow and step lists form a deduplicated union,
so step `[]` cannot relax workflow restrictions. Nonempty lists are rejected on
command/option steps, group/workflow-call sites, parallel wrappers, and native
`squash-merge`; explicit restrictions are invalid with a `command:` backend.
Called workflows keep step lists but use the caller's workflow defaults.
Use `permission` for blanket shell/edit restrictions, not bare `shell` or `edit`.
Shell prefixes are nonempty, whitespace-normalized word sequences using only
ASCII letters, digits, spaces, and `._/:=@+%-`, without quotes or shell syntax.
A last word ending in `=` matches the start of that word. Shell rules are
discarded in `read-only`/`edit`, where shell is already disabled.
See [SDK enforcement and limits](sdk.md#tool-restriction-enforcement) and
[workflow defaults](top-level.md#workflow-defaults-defaultyaml).

`computer_use` can be set on a `prompt` or `prompt_file` step to override the
workflow-level setting. Parallel prompt children can also set it. It is rejected
on command and option steps, parallel parents, and workflow-call call sites;
group call sites cannot set it either (see [groups.md](groups.md)).

## Prompt step (LLM call)

Prompt and `prompt_file` steps can declare `quality_gates` to check successful work before advancing. See [flow-control.md](flow-control.md#quality_gates--prompt-step-verification) for retry and placement rules.

`subagent_model` overrides the workflow's spawned-agent model for a `prompt`
or `prompt_file` step, including group steps, `after-pr`, `github-review`, and
parallel prompt children. It accepts exactly one nonblank model string; object,
array, and fallback-chain forms are invalid. Only jcode prompts support it,
and recognized `:effort` suffixes are rejected. A value with no applicable
model is rejected. Command/option steps, parallel wrappers, group call sites,
`workflow_call` call sites, and `squash-merge` cannot set it.
Called workflows retain per-step values but not their top-level default.
See [sdk.md](sdk.md) for jcode enforcement and scope.

```yaml
steps:
  planning:
    model: claude/claude-opus-4-6:high # Optional: jcode provider/model[:effort]
    # subagent_model: claude/claude-haiku-4-5 # Optional: one plain jcode model
    instruction: |             # Optional: message shown to the user before the step runs
      Describe the feature you want to build.
    prompt: |                  # Use either prompt or prompt_file
      Create an implementation plan for: {input}
    timeout: 10m               # Optional: per-step timeout ("30" = seconds, "5m", "1h")
    output_file: initial-state.md # Optional: save the prompt response as a session artifact
    env:                       # Optional: per-step environment variables
      ANTHROPIC_MODEL: claude-opus-4-5
```

When `output_file` is set, the completed backend `result.output` is written to
`<cruise data>/sessions/<session-id>/artifacts/<output_file>`. The file is
created only after the prompt succeeds, written atomically, and kept separate
from the workspace. Names must be relative and must not contain `.` or `..`
path components; a name may include subdirectories (`reports/summary.md`),
which are created as needed. A symbolic link in any component of the resolved
path fails the operation, for both saves and reads.
The output is the text of the whole turn. SDK backends (`jcode`, `devin`) join
every assistant message in order with one blank line, so a report can be
surrounded by narration; `command:` mode uses everything the command prints to
stdout. To require a report format, check the artifact with `quality_gates`.
Empty output, Markdown, JSON, non-ASCII text, and trailing
newlines are preserved. A write error fails the prompt step; a later workflow
failure does not remove an artifact from a session that remains retained.
Artifacts are deleted with their session. Successful exec sessions are removed
automatically. Failed, paused, or interrupted exec sessions and suspended
ordinary runs keep their artifacts for resume.

Saved content can be included in a later prompt with `{file:initial-state.md}`:

```yaml
steps:
  verify:
    prompt: |-
      Compare the current behavior with this baseline:
      <baseline>
      {file:initial-state.md}
      </baseline>
```

`{file:...}` is resolved immediately before a prompt runs, including inside a
`prompt_file` body. It is prompt-only, does not affect `{plan}` or ordinary
`command`/`env` resolution, and the inserted content is not expanded again.
Missing, unsafe, non-UTF-8, oversized, or non-regular artifacts are errors,
not empty substitutions. The limit for both saves and reads is 1 MiB.

Prompt steps are commit-guarded by default: cruise prevents the agent from advancing Git `HEAD` while the step runs. Set `allow_commit: true` only when the prompt is intentionally expected to create a commit or otherwise move `HEAD`:

```yaml
steps:
  fix-and-commit:
    prompt: "Fix the issue and commit the changes"
    allow_commit: true
```
Omitting the field (or setting it to `false`) keeps the guard enabled; false values are omitted when configs are serialized. Setting it to `true` bypasses all commit-guard behavior and implicit Git shell denials for that prompt, but never widens `permission` or removes explicit `disallowed_tools`. This applies to prompt execution through classic `command:` prompts and `sdk: jcode`; `command:` backends do not enforce implicit shell denials. Command and option steps are unaffected. A guarded `HEAD` movement is reported as a commit-guard violation and the step fails, even when cruise can restore the original branch reference without touching the index or worktree. `allow_commit: true` is rejected on `group:` and `workflow_call:` call sites; configure the expanded prompt step instead.

Unless `allow_commit: true`, SDK prompts deny `git commit`, `merge`, `rebase`,
`cherry-pick`, `revert`, `am`, `pull`, `push`, `reset`, `switch`, `checkout -b`,
`checkout -B`, `update-ref`, `config core.hooksPath`, and `-c core.hooksPath=`
(each prefixed by `git`). This includes unstage via `git reset HEAD file`;
use `git restore --staged`. `git checkout -- file`, `git stash create`, branch
listing, and status/diff/log remain available. Prefix denial is defense in
depth, not a security boundary or replacement for the commit guard.

For a longer prompt, load the body from a file:

```yaml
steps:
  implement:
    prompt_file: prompts/implement.md
```

`prompt_file` accepts an absolute path, a `~/` path, a path relative to the
configuration file, or a supported GitHub blob/raw URL. A bare file name means
the same directory as the configuration file. GitHub URLs are fetched via
`gh api` at config-load time. In a called workflow, relative paths use the
called workflow's directory. File contents are preserved exactly
and receive the same variable expansion as `prompt`. `prompt` and `prompt_file`
are mutually exclusive.

Resolution rules:

| Path form | Resolution |
| --- | --- |
| Absolute path | Used as-is |
| `~/...`, `~`, or `~user/...` | Expanded from the current user's or named user's home directory |
| `./...`, `../...`, or a bare file name | Relative to the config file's directory |
| GitHub blob/raw URL | Fetched from GitHub |
| Relative path in a called workflow | Relative to the called workflow's directory |

Absolute and `~` paths refer to the local filesystem. In a GitHub-hosted
workflow, relative non-URL values are resolved as paths in the remote directory; local
`~` paths are rejected. A direct GitHub blob/raw URL can be used explicitly.

`advisor: true` is allowed only on ordinary prompts under top-level `steps`, including inlined steps, not at call sites or inside groups, parallel blocks, or `after-pr`. It requires `output_file`, forbids `allow_commit: true`, and permits only omitted or explicit `read-only` permission. See [Advisor steps](sdk.md#advisor-steps).

### `instruction` is not a system prompt

`instruction` is a message **displayed to the user** (after variable resolution) just before the step runs. It is never sent to the LLM. It additionally doubles as an interactive input prompt: when `{input}` is currently empty, the resolved instruction text is shown as a multiline input prompt and the user's entry becomes `{input}`.

## Command step (shell execution)

`command:` may be a single string or an array. Arrays are run sequentially and stop on the first failure. On Windows the string runs through `cmd.exe /C`, so write cmd.exe syntax (or call `powershell -Command` / `bash -c` explicitly).

```yaml
steps:
  run_tests:
    command: cargo test        # single string

  lint_and_test:
    command:                   # array: run sequentially, stop on first failure
      - cargo fmt --all
      - cargo clippy -- -D warnings
      - cargo test
```

The next step can read this step's stderr and exit status via `{prev.stderr}` and `{prev.success}`.

## Parallel step

```yaml
steps:
  checks:
    parallel:
      lint:
        command: cargo clippy -- -D warnings
      tests:
        command: cargo test
      review:
        prompt_file: prompts/review.md
        timeout: 10m
    timeout: 15m
  summarize:
    prompt: "Summarize these results: {prev.output}"
```

All named children run concurrently in the same working directory; the next
step waits for all of them. Use independent work: file edits and Git state are
shared, without automatic isolation or merging. Command arrays within a child
still run sequentially. Command children have no interactive stdin.

Each child gets a private copy of the incoming variables. Environment precedence:
workflow < parent block < child. Children support `prompt`/`prompt_file` or
`command`, plus `model`, `env`, `skip`, `when`, and `timeout`. Prompt children
may also set `instruction`, `permission`, `disallowed_tools`, and `output_file`, but artifact names must be distinct within the block. Parallel instructions are noninteractive and require nonempty runtime input. Supply input or use a preceding sequential instruction step, otherwise execution returns an error without opening an input editor. `instruction` is rejected on command children. Workflow restrictions and implicit Git denials apply to each prompt child. Child names must
be non-empty and contain no `/`. Child `next`, `if`, `option`,
`plan`, `group`, `workflow_call`, nested `parallel`, `flag`, `squash-merge`,
and `allow_commit: true` are rejected. Parent fields: `parallel`, `env`, `skip`,
`flag`, `when`, `next`, `if`, and `timeout`. An empty block (`parallel: {}`)
is a validation error, and so is a child whose `command:` is an empty array.

After joining, `{prev.output}` contains a JSON object keyed by child name in
declaration order. Entries have `output` (prompt output; `null` for commands),
`stderr` (including execution errors), `success`, and `skipped`. Skipped children
count as successful. `{prev.success}` reports success of the entire block;
`{prev.stderr}` combines named child errors. Logs use `[parent/child]` prefixes.

Child failures wait for siblings. The parent counts as one step and at most one
failure, with the usual failure semantics; `if.fail` and retries belong on the
parent. A child timeout stops that child only. A parent timeout stops unfinished
children and waits for shutdown before following the failure path. Ctrl+C stops
all children; resume reruns the whole block, including completed children.
Step selection and the Graph show the parent as one execution unit. Parallel
blocks work inside groups, after-pr steps, and called workflows. A parallel
block rejects duplicate artifact output names and rejects a child that reads an
artifact produced by a sibling. Put dependent reads after the block joins;
artifacts saved before the block may be read by multiple children.

## Option step (interactive selection)

Each option item is either a `selector` (menu entry) or a `text-input` (free-text prompt).

When `plan:` is set, the file's contents are displayed in a bordered panel before the menu.

```yaml
steps:
  review_plan:
    plan: "{plan}"                       # Optional: path of a file shown before the menu
    option:
      - selector: Approve and continue
        next: implement
      - selector: Revise the plan
        next: planning
      - text-input: Other (free text)    # shows a text input prompt on selection
        next: planning                   # the entered text becomes {prev.input}
      - selector: Continue
        next: ~                          # null next = fall through to declaration order
```

- `selector`: label shown in the menu; selecting it transitions to `next`.
- `text-input`: label shown as a text prompt; the user's input becomes `{prev.input}` in the next step.
- `next: ~` (null): falls through to the next step in YAML declaration order. The workflow ends only when the option step is the last one.

## Common field reference

| Field | Type | Description |
|-------|------|-------------|
| `model` | string | Model for prompt steps (overrides top-level; a model reference in SDK mode) |
| `allow_commit` | bool | Allow this prompt step to create commits or otherwise advance Git `HEAD` (default `false`; only for prompt steps) |
| `permission` | string | Prompt capability preset: `read-only`, `edit`, or `full` |
| `disallowed_tools` | string array | Prompt-only SDK deny list, unioned with workflow restrictions and implicit Git denials; cannot relax defaults |
| `prompt` | string | Inline prompt body (use with prompt steps) |
| `prompt_file` | string \| null | File or supported GitHub blob/raw URL whose contents become the prompt; absolute, `~/`, or config-file-relative path (`~`/null means the local home directory) |
| `output_file` | string \| null | Relative session artifact file receiving the final output of a prompt step |
| `quality_gates` | non-empty array | Prompt-only ordered command checks, each with required nonblank `command`, optional `timeout`, and optional nonzero `stop_exit_codes` that stop without retry; see [flow-control.md](flow-control.md#quality_gates--prompt-step-verification) |
| `instruction` | string | Message shown to the user before the step; input prompt when `{input}` is empty (prompt steps) |
| `plan` | string | Path of a file displayed before an option step menu |
| `option` | array | Choices for option steps |
| `command` | string \| array | Shell command(s) |
| `parallel` | object | Named prompt/command children run concurrently and join as one step |
| `next` | string | Explicit next step name |
| `return` | string | Declared callee return label on a top-level step or option item, mutually exclusive with its `next` |
| `skip` | bool \| string | Skip condition (see [flow-control.md](flow-control.md)) |
| `flag` | string \| non-empty string array | Declared flag name, or a non-empty list using ANY/OR semantics (the step is enabled when any listed flag is on). String form remains compatible. Allowed on steps, group and `workflow_call` call sites, and parallel parents; call-site gates apply to expanded steps. Allowed on middle steps of a group definition whose call site has no flag; not allowed on parallel children, a group's first or last step, or a callee's own steps (see [flow-control.md](flow-control.md) and [top-level.md](top-level.md#flags)) |
| `squash-merge` | bool | Native synchronous squash merge; `true` is valid only as the final direct step in `after-pr` and must be gated exactly by `flag: merge`. See [after-pr.md](after-pr.md#opt-in-native-synchronous-squash-merge) |
| `when` | object | Pre-execution condition: `exists: <glob>` (see [flow-control.md](flow-control.md)) |
| `if` | object | Conditional execution: `file-changed` / `head-changed` / `no-file-changes` / `fail` (see [flow-control.md](flow-control.md)) |
| `timeout` | string | Per-step timeout: `"30"` = seconds, `"5m"` = minutes, `"1h"` = hours; enforced for prompt, command, and parallel steps; option steps ignore it. Command arrays limit each command independently; a parallel parent limits the whole block, while a child timeout affects only that child (see [flow-control.md](flow-control.md)) |
| `github-review` | object \| null | Review loop valid only directly in `after-pr`: `reviewers: bots` (default, requires nonempty unique `bots`) or `reviewers: all` (omit `bots` or use an empty list, eligible write-authorized authors only); `max-iterations` defaults to `3`. Requires `timeout` and exactly one of `prompt` / `prompt_file`; cannot be combined with `command`, `option`, `parallel`, `group`, or `workflow_call`. `output_file` receives the iteration report (see [after-pr.md](after-pr.md#github-review)) |
| `env` | object | Per-step environment variables |
| `group` | string | Group invocation (see [groups.md](groups.md)) |
| `workflow_call` | string | Workflow file or supported GitHub URL to inline |
| `on_return` | string-valued object \| null | Map each declared callee return label to a parent step, only on `workflow_call` |
| `with` | string-valued object \| null | Required callee input arguments, only on `workflow_call`. Empty strings are valid; other value types are rejected. Omission/null passes no arguments; even `{}` is invalid on a non-call step. |
| `fail-if-no-file-changes` | — | Rejected as an unknown field; use `if.no-file-changes: failed` instead (see [flow-control.md](flow-control.md)) |

Step fields are strict: `StepConfig` denies unknown fields, so a misspelled or
obsolete step key is a load error. The same holds for the `retry:` block. The
top-level workflow object is *not* strict — see [top-level.md](top-level.md).

### Workflow call inputs

Complete callee `shared/review.yaml`:

```yaml
inputs: [task]
steps:
  review:
    prompt: "Review {inputs.task} against {plan}."
```

Complete caller `cruise.yaml`:

```yaml
create_pr: false
steps:
  review:
    workflow_call: ./shared/review.yaml
    with:
      task: "{input}"
```

All declared inputs are required and argument names must match exactly. Missing,
extra, or undeclared input references are load errors. The old string
`workflow_call` syntax without arguments still works for callees without inputs.
Nested calls must forward parent inputs explicitly through their own `with`.
Callees cannot declare groups or gate their own steps with flags. Calls inside
groups remain forbidden. Call-site `flag` gates every expanded step, `skip` and
`when` apply to the first, and `next` applies to the last unless it has its own.
See [variables.md](variables.md#load-time-workflow-inputs) for binding and escapes.

### Workflow call return labels

Called workflow `shared/gate.yaml`:

```yaml
returns: [approved, needs_fix]
steps:
  decide:
    option:
      - {selector: Approve, return: approved}
      - {selector: Fix, return: needs_fix}
```

Caller:

```yaml
steps:
  gate:
    workflow_call: ./shared/gate.yaml
    on_return: {approved: publish, needs_fix: fix}
  fix: {command: "true"}
  publish: {command: "true"}
```

Labels must be unique, match `[A-Za-z_][A-Za-z0-9_-]*`, be returned at least
once, and be mapped exactly by the caller. Destinations must exist in the same
parent step map and cannot be workflow call sites. Null `on_return` means
omission. A callee top-level step can use `return` instead of `next`; an option
step must put it on individual options. A return-bearing step cannot use
`if.file-changed` or `if.head-changed`, and returns are invalid on group or parallel children, call
sites, and after-PR steps. Roots cannot use return routes or nonempty `returns`.

Routes become explicit `next` edges at load time. Normal fallthrough uses the
call-site `next` or the following parent step. Skipping a return-bearing step
does not return and instead continues in declaration order. A call-site `next`
is invalid if the callee's last step has a step-level return, but option returns
do not preclude it. Nested calls map labels at each scope, and loops remain
subject to existing graph validation.
