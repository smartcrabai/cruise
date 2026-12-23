---
name: cruise-config
description: Use when creating or editing a cruise YAML config file (cruise.yaml / .cruise.yaml). Covers inline and file-backed prompt steps (`prompt` / `prompt_file`), parallel prompt/command blocks, variables, flow control, groups, after-pr, and validation rules — full spec is split across reference docs.
---

cruise is a YAML-driven coding-agent workflow orchestrator with the jcode SDK as its primary SDK backend and Devin CLI over ACP as an additional SDK backend; custom CLI commands remain available through `command:`. Ordered `model` and `plan_model` candidate arrays can mix jcode, devin, and command backends. This skill documents the config file format.

Workflow composition keeps string `workflow_call` references and supports required
callee `inputs` with string-valued caller `with` mappings. See
[steps.md](references/steps.md#workflow-call-inputs) for complete caller/callee
examples and [variables.md](references/variables.md#load-time-workflow-inputs)
for lexical scope, explicit forwarding, and preserved runtime escapes.
For named callee exits and caller routing, see [return labels](references/steps.md#workflow-call-return-labels).

## When to use

- Creating a new `cruise.yaml` / `.cruise.yaml` / `cruise.yml` / `.cruise.yml`
- Adding or editing steps in an existing cruise config
- Designing a workflow (plan → implement → test → review → PR) in YAML
- Looking up field names, variable names, or validation rules

## Config file resolution

Config files are resolved in this priority order:

1. `-c/--config <path>` flag (highest priority; never prompts). `-c __builtin__` and `-c builtin:tdd` select the built-in `tdd` workflow; `-c builtin:<name>` selects a named catalog workflow. The former selectors `builtin:default`, `builtin:simple`, and `builtin:review` are unsupported. Use `cruise workflow list` to see the catalog and `cruise workflow eject <name> [--to user|project]` to copy a built-in for editing.
2. `CRUISE_CONFIG` environment variable (error if the file does not exist; never prompts)
3. Current directory: `./cruise.yaml` → `./cruise.yml` → `./.cruise.yaml` → `./.cruise.yml`
4. Current `.cruise/` directory: `*.yaml` / `*.yml` (ASCII-sorted), excluding the top-level `.cruise/default.yaml`
5. `~/.config/cruise/workflows/*.yaml` / `*.yml` and members of valid locked bundle directories (sorted by relative path)
6. Built-in `tdd` (`builtin/tdd.yaml` in the source tree, embedded at build time: test-first steps + verify-review group (parallel read-only analyzers → consolidate → premise check → apply; a read-only premise step runs before a third fix of the same finding) + after-PR automation; uses the fallback `jcode` backend only when neither `command` nor `sdk` remains set in the resolved workflow after applicable `default.yaml` layers are applied) — selected by `-c __builtin__` or `-c builtin:tdd`.

The built-in catalog contains `tdd`, `refactor`, `add-tests`, `add-formal-specs`, `research`, `security`, and `pr-review-fix`. `tdd` and `research` declare `after_pr` and `merge`, off when absent; `research` is `create_pr: false`, so its flags are skipped. `refactor`, `add-tests`, `add-formal-specs`, and `security` declare neither flag and have no after-PR steps, even with `--no-force-exec`, which selects the normal worktree path that can still create a PR. `pr-review-fix` declares no flags and addresses an existing PR instead of creating or merging one. `tdd` and `refactor` additionally declare the single `e2e` flag and `formal_methods`; there are no separate browser/app switches. For the common policy and framework IDs, use `cruise docs e2e`; for a selected policy, use `cruise docs e2e <framework>`. These read-only policies are embedded in and version-tied to the running binary, with canonical sources in `docs/e2e/`. E2E prompts look up applicable policy during execution. Capture actual app screenshots and inspect them at pixel level; save isolated, repeatable, deterministic assertion-bearing E2E tests. TDD runs `e2e-baseline` then `e2e` before `verify-review-pass`; refactor runs `prepare-e2e-baseline`, `prepare-e2e`, the existing `verify-refactor-pass` review, then `e2e-final-baseline` and `e2e-final-check`, all gated by `e2e`. The `e2e` flag uses only tools already in the repository: an `e2e-guard` quality gate retries a step until it undoes dependency manifest, lockfile, toolchain pin, or CI changes and newly introduced E2E frameworks, and a reported `E2E_STATUS: blocked` stops the session with the `## Blockers` preparation as its failure reason. Use suitable existing tools only for targets without a listed policy and report missing capabilities without treating them as unsupported or introducing new defaults.

`flags.formal_methods.quint_review: true` enables the host-owned Quint PNG review before `pre/*` and ordinary steps when the flag is on. The marker survives ejection and snapshots. Final-check mismatches are fixed by the host without extra workflow steps. Before final verification, the host also brings repository models listed in `.cruise/formal-coverage.toml` (`[[model]]` with `path`, `covers` globs, full-SHA `sync`) back in line when the run changed covered code; an updated model needs PNG approval and a code bug stops before the PR. See [pinned daemon-host tooling](../../docs/en/configuration.md#quint-workflow-review).

`cruise plan --pr NUMBER` defaults to `builtin:pr-review-fix` instead of normal config discovery. A custom workflow for a PR session must set `create_pr: true` and have a direct after-PR `github-review` step with `reviewers: all`; see [after-pr.md](references/after-pr.md#github-review) for the permission filter and loop rules.

The shared six-step after-PR prelude is embedded with the binary and is not an
extra catalog workflow. Built-ins never fall back to local shared files, while
ordinary local YAML and inline YAML retain source-relative/base-directory
resolution. Eject materializes dependencies into standalone YAML without host
models, environment overrides, or defaults, preserves omitted root fields, and
refuses overwrites. Package artifacts and new builtin/repository/inline snapshots
also retain resolved content. Existing snapshots and step IDs are unchanged,
and file-backed sessions keep their live-reload contract.

`research` provides bounded read-only research with independent review and a cited report. `security` performs scoped, parallel security audits, triages findings, repairs confirmed safe defects, and independently verifies the results. `add-tests` inventories production behavior and real user-flow coverage before implementation and reports evidence-backed coverage/gap IDs; it does not impose numeric coverage quotas.

In a non-interactive context (stdin/stdout is not a TTY), the highest-priority candidate is adopted automatically. Interactive selectors organize candidates using application settings `workflow_categories`, `show_others_category`, and `others_category_name`; see [application settings](references/top-level.md) for their syntax and fallback groups. These display settings do not change non-interactive resolution.

> `cruise workflow add owner/repo[/path.yaml][@ref]` installs pinned, self-contained GitHub workflows. A root `cruise-package.yaml` lists bundle members explicitly; without it, or with an explicit YAML path, a single workflow is installed. Singles use `workflows/<name>.yaml` plus `<name>.cruise-package.json`; bundles use `workflows/<name>/<workflow>.yaml` plus `.cruise-package-lock.json`. Bundle members are selectable as `<name>/<workflow>.yaml`. Hand-edited members and extra bundle files block `update`/`remove`.

> User workflow YAMLs left directly in `~/.config/cruise/` are no longer discovered. Cruise emits a one-time warning and tells you to move them into `~/.config/cruise/workflows/`.

`$XDG_CONFIG_HOME/cruise/default.yaml` (when `XDG_CONFIG_HOME` is unset, macOS/Linux use `~/.config/cruise/default.yaml`; Windows uses `%APPDATA%\cruise\default.yaml` when `APPDATA` is set, otherwise it falls back to `~/.config/cruise/default.yaml`) and `./.cruise/default.yaml` provide workflow defaults, with project defaults taking precedence over user defaults; explicit `-c` or `CRUISE_CONFIG` selection of either defaults file is rejected. Environment overrides are applied after workflow and defaults layers; see the [override reference](references/env-and-llm.md#process-level-config-overrides) and the [CLI skill's full table](../cruise-cli/SKILL.md#process-environment-overrides). `pre_steps` from defaults are command-only steps inserted at the start of `steps` as `pre/<name>`; user defaults are applied before project defaults, and a project `pre_steps` entry with the same name replaces the user entry. A `default.yaml` inside `workflows/` is an ordinary selectable workflow.

Every actual jcode prompt must resolve to a Cruise model. If it does not,
Cruise stops before starting jcode and creates the user-level `default.yaml`
template only when no file exists. Replace its `model: null` with an available
model reference; project defaults are never auto-created. External
`command` backends retain their existing no-model behavior.

`cruise manager` ignores workflow discovery, `-c`, and `CRUISE_CONFIG`. Its conversation and child sessions resolve `builtin:tdd` with user/project `default.yaml` and overrides from the daemon environment; the CLI does not forward its `CRUISE_*` overrides to Manager. Conversation requires `sdk: jcode` (not `command:`) and a `plan_model` or `model`. Each proposal freezes the resolved child workflow with `create_pr`, `cleanup_after_pr`, and `force_exec` off and the after-PR steps and `after_pr`/`merge` flags removed. To change Manager children, edit `default.yaml` (or the daemon environment) and request a new proposal; project workflow YAML has no effect.

For an SDK-backed read-only second opinion, use a top-level `advisor: true` prompt with an `output_file`. See [Advisor steps](references/sdk.md#advisor-steps) for model precedence, fresh artifacts, and fatal guard failures. Devin CLI over ACP is supported as well; see [its SDK reference](../../docs/en/sdk.md#sdk-devin). `builtin:tdd` already provides an opt-in `advisor` flag.

## Minimal config

`steps` is required. `command` and `sdk` are mutually exclusive; the default `jcode` SDK backend is used only when neither remains set in the resolved workflow after applicable `default.yaml` layers are applied.

```yaml
command: [claude, -p]
steps:
  implement:
    prompt: "{input}"
```

Or with an SDK backend instead of an external command (see [references/sdk.md](references/sdk.md)) — `sdk: jcode` (the default; uses jcode-sdk and requires a compatible jcode CLI for its API bridge) or `sdk: devin` (see [Devin CLI over ACP](../../docs/en/sdk.md#sdk-devin)):

```yaml
sdk: jcode
steps:
  implement:
    prompt: "{input}"
```


## Reference docs

The full spec is split into the files below. Load only the sections you need.

| Doc | Contents |
|-----|----------|
| [references/top-level.md](references/top-level.md) | Top-level structure, `command` and `{model}`, `sdk`, `description`, language settings (`languages.pr` / `languages.plan`, deprecated fields, and locale inference), `cleanup_after_pr`, workflow-only `create_pr`, `commit_message_template`, `pr_body_template`, `force_exec`, hot-reload, rate-limit retry |
| [references/sdk.md](references/sdk.md) | jcode SDK (default, requires jcode CLI v0.88.0+) and Devin CLI over ACP; model references, session tools, workflow-level MCP servers, and differences from command mode |
| [references/steps.md](references/steps.md) | Step types and file-backed prompts: prompt, `prompt_file`, `output_file`, `quality_gates`, command, option, parallel, `github-review` (after-pr only); child restrictions, `instruction`, `timeout` |
| [references/variables.md](references/variables.md) | Template variables: `{input}`, `{prev.*}`, `{plan}`, `{file:...}`, `{plan.language}`, `{pr.*}` |
| [references/flow-control.md](references/flow-control.md) | `next` / `skip` / `when.exists` / `if.file-changed` / `if.head-changed` / `if.no-file-changes` / `if.fail` / `quality_gates` / `timeout` / migration from the removed `fail-if-no-file-changes` |
| [references/groups.md](references/groups.md) | Step group definitions, call sites, validation rules |
| [references/after-pr.md](references/after-pr.md) | Steps that run after PR creation, plus constraints |
| [references/env-and-llm.md](references/env-and-llm.md) | Env-var merge/override rules, jcode OpenAI priority processing (`JCODE_OPENAI_SERVICE_TIER`), and SDK/command session-title generation |
| [examples/full-flow.yaml](examples/full-flow.yaml) | Complete example: plan → approve → implement → test → review → PR → after-pr |
| [examples/sdk-flow.yaml](examples/sdk-flow.yaml) | SDK-backend example: `sdk: jcode` with model references |
| [examples/prompt-file.yaml](examples/prompt-file.yaml) | Prompt step example using an external `prompt_file` |
| [examples/file-artifacts.yaml](../../examples/file-artifacts.yaml) | Save an initial prompt response and compare it in a later prompt with `{file:...}` |

## Authoring checklist

After writing or editing a config, verify each of the following:

1. **Required fields**: is `steps` present? `command` and `sdk` must not both be set (a validation error); when neither remains set in the resolved workflow after applicable `default.yaml` layers are applied, the default `jcode` backend runs. When `sdk` is set, is it `jcode` or `devin`? (Any other value produces `unsupported SDK "{value}"; only "jcode" and "devin" are supported`.)
2. **Step type uniqueness**: each executable step holds one of `prompt` / `prompt_file` / `command` / `option` / `parallel` (pure `group` and `workflow_call` call sites hold none of these). Parallel children must be prompt/command steps; apply the parent and child restrictions in [references/steps.md](references/steps.md#parallel-step). Use `prompt_file` for long prompts; relative paths are resolved relative to the configuration file (or the called workflow's directory).
3. **Variable availability**: when referencing `{prev.*}`, does the previous step produce that output? `{plan}` is set by both `cruise run` and `cruise exec` (exec points it at an empty `plan.md` placeholder); `{pr.*}` is only available inside `after-pr`. Literal braces must be escaped Rust-`format!`-style (`{{` / `}}`) — an unescaped `{`/`}` that isn't a valid variable reference is a validation error, not passed through literally.
4. **`next:` targets**: do referenced step names exist (no typos)?
5. **`group:` call sites**: is the group defined, and does the call-site step avoid mixing `prompt` / `prompt_file` / `command` / `if:`?
6. **`if.no-file-changes`**: is the value either `retry` or `failed`? Make sure it isn't used inside `after-pr` or in a group-level `if:`.
7. **`if.head-changed`**: before/after successful step execution, does the working-directory `HEAD` OID change? An unreadable `HEAD` (non-Git directory or unborn repository) is `none`; any different value jumps (`none` ↔ commit counts, `none` → `none` does not), so untracked, ignored, and uncommitted edits do not. The jump uses the `if.file-changed` loop-protection budget. This is step-level only, cannot coexist with `file-changed`, `no-file-changes`, or `return`, and is allowed on `after-pr` steps (not group-level `if:`).
8. **`if.fail`**: is the value either an existing step name or a mapping? Only `{ retry: true }` retries the current step — `{}`, `{ retry: false }`, and mappings with unknown keys parse and simply fall through without retrying. In `after-pr`, only command steps and the native `squash-merge: true` step may use a named `if.fail` route; prompt steps and `{ retry: true }` are rejected there, and it is rejected at group level.
9. **`after-pr`**: does it avoid `if.no-file-changes` and keep `if.fail` to named jumps on command or native squash-merge steps? `if.head-changed` is allowed. A `github-review` step is valid only directly in `after-pr`, needs exactly one of `prompt` / `prompt_file`, a `timeout`, unique `bots`, and no `command` / `option` / `parallel` / `group` / `workflow_call`. If using native merge, is `squash-merge: true` the final direct step, gated exactly by `flag: merge`, with no incompatible fields? Built-ins route only confirmed GitHub behind/diverged or `CONFLICTING`/`DIRTY` mergeability to the existing bounded `follow-up/sync-base` loop; other readiness failures remain errors and GitLab behavior is unchanged. See [references/after-pr.md](references/after-pr.md#opt-in-native-synchronous-squash-merge).
10. **`timeout`**: does every timeout string parse (`"30"`, `"5m"`, `"1h"` — positive, no other suffixes)?
11. **`when.exists`**: is the glob non-empty and syntactically valid? (Globs containing `{...}` variables are only validated at runtime.)
12. **YAML order**: steps execute in declaration order, except children within a `parallel` block run concurrently and join before the next step — does that match the intended flow?
13. **Retry loops**: Conditional cycles are allowed when a normal exit is possible. Execution preflight rejects a reachable cycle only when no normal exit is reachable from the actual start position, considering configured and user-selected skips. A branch that may enter an exitless cycle produces a warning, not a blanket rejection. Runtime edge budgets still apply.
14. **`quality_gates`**: if present, is the list non-empty with nonblank commands, valid optional timeouts, and nonempty nonzero `stop_exit_codes` when set? Use it only on prompt steps outside parallel and `after-pr`, not on call sites. Check the shared retry budget, exhaustion, and stop behavior in [references/flow-control.md](references/flow-control.md#quality_gates--prompt-step-verification).

Run `cruise workflow doctor <path>` to check references, routing and graph diagnostics without executing the workflow. Its unreachable-step warning is relative to the selected flags, which default to off; use `-f NAME` to inspect another flag selection. A reachable exitless cycle is an error if the start cannot reach a normal exit, or a warning if another path can exit. `--strict` makes warnings fail the check. These static checks do not establish command safety or resolve all runtime-dependent variables.

## Generated configs

`cruise workflow generate` and the interactive `cruise workflow make` draft workflows with an LLM and save them only after doctor static checks pass with flags off and isolated defaults. `make` additionally requires explicit approval to write. These checks do not catch unknown top-level keys (silently ignored) and do not prove command safety. Review any generated YAML against the authoring checklist above before running it.
