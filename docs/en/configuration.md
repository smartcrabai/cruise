# Configuration guide

**Languages:** [English](../en/configuration.md)
<!-- sakoku-ignore-next-line -->
[日本語](../ja/configuration.md) · [简体中文](../zh/configuration.md) · [Index](README.md)

<a id="config-file-resolution"></a>
## Workflow config file resolution

cruise resolves the workflow config as follows:

1. **`-c/--config` flag** -- highest priority. The specified file must exist or cruise exits with an error. No prompt is shown. `-c __builtin__` selects the built-in `tdd` workflow, equivalent to `-c builtin:tdd`; `-c builtin:<name>` selects a named catalog workflow. The old selectors `builtin:default`, `builtin:simple`, and `builtin:review` are unsupported. The fixed catalog is:

   | Name | Description |
   |------|-------------|
   | `tdd` | Test-first implementation followed by a parallel analyze → consolidate → apply verification group (with a read-only premise step after two failed fixes for one finding) and the PR workflow |
   | `refactor` | Diff-first code, test, and structure improvements with verification |
   | `add-tests` | Audit behavior and user-flow coverage, add meaningful tests, and use existing verification CI only when policy allows; then independently verify and repair gaps |
   | `add-formal-specs` | Add executable Quint, Alloy, and Gherkin specs with local verification; integrate through existing CI only when repository policy allows; fix real spec/source defects |
   | `research` | Bounded, read-only investigation with source-backed evidence, independent review, and a cited report |
   | `security` | Scoped security inventory and parallel audits, triage, safe fixes for confirmed defects, and independent verification |
   | `pr-review-fix` | Address eligible review threads on an existing GitHub PR head branch |

   `refactor`, `add-tests`, `add-formal-specs`, and `security` set `force_exec: true` by default: local planning runs directly in the current directory without an outer plan/session, worktree, or automatic PR. Pass `--no-force-exec` to use the normal plan/session path instead. These four declare no after-PR flags and have no after-PR steps, even with `--no-force-exec`; the normal path still opens a PR in a worktree when the run has eligible commits.

   `cruise workflow list` prints the catalog. To customize a built-in, use `cruise workflow eject <name> [--to user|project]`, for example `cruise workflow eject tdd --to project`. Ejection accepts catalog names only and never overwrites an existing file.

   `refactor` starts from the repository's existing staged, unstaged, and untracked changes plus task-branch changes against a trustworthy base/merge-base when available. It limits changes to that diff and necessary callers/dependencies; with no diff, it scopes to the whole repository. Existing work is preserved and unrelated edits are not reset, stashed, or reverted.

   The research workflow and security inventory/audit/triage phases require SDK permissions for read-only work. When neither `command:` nor `sdk:` remains set after workflow and applicable user/project defaults are resolved, Cruise uses its default `sdk: jcode`; command-only backends/chains are rejected for restricted-permission steps, while mixed chains skip `command:` candidates and use the remaining `jcode` candidates in order.

   Interactive selectors (CLI and WebUI) organize built-ins and other candidates into categories. Non-interactive resolution with no config file uses `tdd`.

   `create_pr` is a workflow-only boolean that defaults to `true`. Setting it to `false` skips Cruise's automatic commit, push, PR creation, `after-pr`, and PR-based cleanup while retaining the session, artifacts, and worktree. It is rejected in user/project `default.yaml` and is not a CLI option.

2. **`CRUISE_CONFIG` environment variable** -- if set, used directly (error if the file does not exist). No prompt is shown.
3. Otherwise, cruise collects every candidate from the following locations and presents them as choices:
   - `./cruise.yaml` -> `./cruise.yml` -> `./.cruise.yaml` -> `./.cruise.yml` (current directory)
   - `./.cruise/*.yaml` / `*.yml` (current directory), sorted by filename; the top-level `./.cruise/default.yaml` is excluded
   - `$XDG_CONFIG_HOME/cruise/workflows/*.yaml` / `*.yml` and members of valid locked bundle directories (default: `~/.config/cruise/workflows/`), sorted by relative path

   When stdin and stdout are both TTYs, candidates and built-in workflows are presented in a categorized interactive selector. In non-interactive contexts (piped stdin, scripts) the highest-priority candidate is taken automatically without a prompt.
4. **No config file found** -- an interactive terminal offers built-in workflows in the selector; non-interactive resolution selects the embedded `tdd` workflow (`builtin/tdd.yaml` in the source tree) automatically. No config file is required.

Interactive selectors use the configured `workflow_categories` tree, or, when it is empty or absent, the defaults: Development (`tdd`, `refactor`), Quality (`add-tests`, `add-formal-specs`), Research (`research`), and Security (`security`). A nonempty user tree replaces those defaults rather than merging with them. Categories and workflow entries each retain their declaration order; CLI submenus display subcategories before workflow entries. A workflow can appear in multiple categories.

Uncategorized user and built-in workflows appear in `Others` or the configured `others_category_name`. Setting `show_others_category: false` hides them. Categories affect interactive display only, not explicit selection or non-interactive resolution priority.

<a id="workflow-defaults-defaultyaml"></a>
### Workflow defaults (`default.yaml`)

`$XDG_CONFIG_HOME/cruise/default.yaml` supplies user defaults, and `./.cruise/default.yaml` supplies project defaults. When `XDG_CONFIG_HOME` is unset, the path defaults to `~/.config/cruise/default.yaml` on macOS/Linux, and to `%APPDATA%\cruise\default.yaml` on Windows (`~/.config/cruise/default.yaml` if `APPDATA` is unset). These files provide defaults for fields a workflow leaves unset and cannot be selected as workflows (`-c` or `CRUISE_CONFIG` pointing at them is an error).

Precedence, highest first where applicable: per-invocation CLI flags (including `-c` for workflow selection) > configuration environment overrides > workflow file > `./.cruise/default.yaml` > `$XDG_CONFIG_HOME/cruise/default.yaml` > application defaults (including model and global output preferences) > built-in defaults. `languages.plan` and `languages.pr` resolve independently as described in [Prompt Languages](#prompt-languages). Step-level model overrides still take precedence for ordinary prompts.

When an actual jcode prompt has no effective model, Cruise creates `$XDG_CONFIG_HOME/cruise/default.yaml` (or the platform's normal user config path) with `model: null` and stops before starting jcode. Edit that user-level file to set a real `provider/model[:effort]` reference or bare model. For a new session, you can instead set `model` in `config.json`, `config.yaml`, the workflow, or `CRUISE_MODEL`; planning calls can use `plan_model` / `CRUISE_PLAN_MODEL`.

After updating settings, retry the command that initiated the request: use `cruise run <SESSION>` for a failed run session, or rerun `cruise plan` or `cruise exec` for those requests. File-backed sessions reload defaults. Edits to `default.yaml` or application settings do not change a saved snapshot; supported workflow-override environment variables explicitly sent with a CLI request still override its values in memory for that request, without rewriting the snapshot. Start a new snapshot session to capture other configuration changes.

- `env` and `mcp_servers` merge per key (higher layer wins).
- `command` and `sdk` form one pair: if a layer sets either, the lower layers' pair is ignored.
- Other fields (`model`, `plan_model`, `advisor_model`, `subagent_model`, `max_retries`, `interactive_planning`, `cleanup_after_pr`, `force_exec`, `computer_use`, `permission`, `disallowed_tools`, `retry`, `formal_verify`, `commit_message_template`, `pr_body_template`) are taken from the highest layer that sets them. `languages.plan` and `languages.pr` are resolved independently; see [Prompt Languages](#prompt-languages). Restriction lists replace across layers; explicit workflow `disallowed_tools: []` clears inherited defaults.
- `base_branch`, `auto_fetch`, and `check_base_ci` are defaults-only keys, with project values overriding user values. For `--repo` sessions, the base-CI check reads user defaults only, not the cloned repository's project defaults. `auto_fetch: true` requires a nonempty `base_branch` after merging; `check_base_ci` defaults to `true`.


- If defaults specify a backend (`command` / `sdk`) different from the workflow's, validation fails when they fill an unset backend-specific field (`model`, `retry`, `mcp_servers`, etc.). Set the field in the workflow or remove it from `default.yaml`.

The fresh-run base-CI gate treats a valid `statusCheckRollup: null` as no checks (a warning that continues); pending states also warn and continue. A failing state or an unavailable, malformed, or unauthorized response stops the run rather than being treated as an empty result.

The opt-in native GitHub merge uses stricter current-head proof: a CI-less PR is ready only when its rollup is absent or `SUCCESS` with zero contexts, the complete GitHub Actions-suite query finds no workflow runs, and GitHub reports `MERGEABLE`/`CLEAN`. Required checks and reviews remain enforced. Private GitHub Free may deny branch-rule enumeration with its exact plan-limit 403; only that structured response is recognized, and merge is still a SHA-guarded synchronous GitHub request. Other API/auth errors fail closed. See [native merge behavior](../../skills/cruise-config/references/after-pr.md#opt-in-native-synchronous-squash-merge).

`pre_steps:` defines command-only steps (`command`, `env`, `timeout`, `skip`, `when`) inserted at the start of the workflow's `steps` as `pre/<name>`. They do not run in planning or `after-pr`. User steps come first, then project steps; a project step with the same name replaces the user one in place.

```yaml
# ./.cruise/default.yaml
pre_steps:
  mise-trust:
    command: mise trust || true
  nix:
    command: nix develop --command true
```

<a id="quint-workflow-review"></a>
### Quint workflow review

For `builtin:tdd` or `builtin:refactor` with `-f formal_methods`, install Node.js and the pinned tools on the **daemon host**. On Unix:

```sh
npm install --prefix "${XDG_DATA_HOME:-$HOME/.local/share}/cruise/quint-tools" --save-exact \
  @informalsystems/quint@0.33.0 @viz-js/viz@3.31.0 @resvg/resvg-js@2.6.2
```

On Windows with no `XDG_DATA_HOME`, use `%LOCALAPPDATA%/cruise/data/quint-tools`. `flags.formal_methods.quint_review: true` survives workflow ejection and new snapshots. The host gate cannot be skipped; changing the flag after execution starts requires a reset. The PNG shows transitions from passing tests, not exhaustive exploration. The plan's **Verify** action and `builtin:add-formal-specs` are separate and unchanged.

<a id="quint-final-check-recovery"></a>
**When the final check finds mismatches.** Cruise saves the complete list as `final-agent.json` in the session artifacts and publishes nothing. The written code is always kept.

- **The AI fixes the code by default**, without asking, against the model you approved. Then the final check runs again.
- **The AI may propose a changed model** only when it judges the approved one wrong. You see the reason, the mismatch list, the difference from the model approved before, and the new PNG. Until you approve, the old approval is withdrawn and nothing is checked or published.
- **You can fix the model yourself at any time** after the first mismatch, also while the AI is working: use **Fix the model** in the WebUI, `cruise fix-model <session-id>`, or `cruise list`. Cruise stops the AI's current work first.
- After you approve a changed model, the final check runs directly. The main workflow steps do not run again.

The AI may start 3 fixes, code fixes and model proposals together, before the session pauses for you. An interrupted fix resumes in the same round with the same list. A pause survives a restart; resume the session to see the question again.

| Pause | Choices |
| --- | --- |
| **Paused: fix rounds used up** | Continue for 3 more rounds, or fix the model |
| **Paused: changed model rejected** | Fix the code instead, with your notes and the model approved before, or fix the model again |

Only these choices give the AI 3 new rounds: continuing, fixing the code instead (that fix is the first of the three), and approving a changed model.

If the check itself could not finish (a tool, report, or workspace error, or a model other than the approved one), the session fails without a mismatch list. Resume it to retry the same check; no round is used.

Sessions that an older Cruise version failed at this check continue the same way: **Retry** or `cruise run <session-id>` uses the saved list, and **Fix the model** works too. If that list is missing, unreadable, or about another model, the check runs again to make a new one. Cruise refuses to continue when the worktree with uncommitted code is missing (restore it at the path in the message) or when the approved model file is missing or changed (its approval can no longer be proven, so the session needs a reset, which keeps the worktree).

**Repository models kept in step.** `.cruise/formal-coverage.toml` lists repository Quint models, the code each describes (`covers` globs), and the commit where each was last confirmed (`sync`):

```toml
[[model]]
path = "tests/formal/premise_gate.qnt"
covers = ["src/premise.rs", "builtin/tdd.yaml"]
sync = "<full commit SHA>"
```

When a `formal_methods` run changes covered code, Cruise checks each such model before the final verification. It runs the model as it is, then an agent classifies every covered change (`no effect`, `shape changed`, `promise changed`, `promise maybe broken`) and may edit only that model and the coverage file; any other edit stops the run. A property may change only for an intended promise change with cited evidence. An unchanged, passing model is `in sync`. An updated model must pass, must fail on the agent's one-line scratch break, and needs approval of its new PNG in the same CLI/WebUI review. A failure is replayed against the code: if every step can happen, the run stops before the PR with the counterexample (a code bug); otherwise it is repaired as drift, at most twice. Only `in sync` or approved models move `sync` to the checked `HEAD`, and the PR/MR evidence lists them. Models must be self-contained (no imports).

<a id="config-file-reference"></a>
## Config File Reference

<a id="basic-structure"></a>
### Basic Structure

`formal_verify.model_check_timeout_seconds` sets the per-command Quint model-check and Alloy timeout in seconds. It accepts an integer from 1 through 86400 and defaults to 900. It may be set in workflow YAML or layered `default.yaml`:

```yaml
formal_verify:
  model_check_timeout_seconds: 900
```

```yaml
command:                   # LLM invocation command (mutually exclusive with `sdk`)
  - claude
  - --model
  - "{model}"
  - -p

# sdk: jcode              # Use jcode-sdk (the fallback only when neither
                          # `command` nor `sdk` remains set after applicable
                          # `default.yaml` layers; see SDK Mode)
# SDK values are `jcode` and `devin`; see [Devin CLI over ACP](sdk.md#sdk-devin).

description: |             # one-line summary shown next to the filename in selectors (optional)
  Team-shared review-heavy flow with auto-PR.

model: sonnet             # default model for all prompt steps (optional)
# In SDK mode, arrays use the first model, then fall back in order.
# model: [sonnet, opus, gpt-5.5]
plan_model: opus          # model used for the built-in plan step (optional)
advisor_model: opus       # model used for advisor steps (optional)
# subagent_model: claude/claude-haiku-4-5 # Jcode only: one plain model string
languages:                # prompt languages (optional; defaults to English)
  pr: English             # language for auto-generated PR title/body
  plan: English           # language used by built-in planning prompts
# commit_message_template: "{title} [{session_id}]" # host-created commit message
# pr_body_template: "## Summary\n{body}"            # generated PR body wrapper
# force_exec: false       # execute direct plan entry points in place (use --no-force-exec to opt out)
# permission: full        # prompt permission: read-only | edit | full (default full)
# disallowed_tools: [web, subagent, "shell:npm publish"] # SDK prompt deny list
# computer_use: false     # jcode backend only, macOS: let prompts control the desktop (macos_computer_use)
# Deprecated compatibility fields: pr_language and plan_language

env:                      # environment variables applied to all steps (optional)
  API_KEY: sk-...
  PROJECT: myproject

# MCP servers are available to SDK runs only; omit this block for command mode.
# mcp_servers:
#   local_search:
#     command: npx
#     args: ["-y", "@example/search"]

flags:                    # workflow flags (optional; absent values default off, see Workflow flags)
  # run_review: {}

groups:                   # step group definitions (optional)
  review:
    if:
      file-changed: test
    max_retries: 3
    steps:
      simplify:
        prompt: /simplify
      coderabbit:
        prompt: /cr

steps:
  step_name:
    # step configuration
    # flag: run_review     # run only when the declared flag is on (optional)

after-pr:                # optional: steps that run automatically after PR creation
  step_name:
    # step configuration (same format as `steps`)
```

Unknown-key handling differs by level: individual step maps (in `steps`, `after-pr`, a group's `steps`, and parallel children) and the `retry` block reject unknown fields with a parse error, which is what turns a typo or a removed field such as `fail-if-no-file-changes` into an immediate config error. Unknown **top-level** keys are ignored silently, so a misspelled `plan_model` or `max_retries` at the top of the file is accepted and simply has no effect.

<a id="accepted-command-exit-codes"></a>
### Command exit statuses

By default, command exit status remains workflow data: a nonzero status sets `{prev.success}` to `false` and the workflow continues. An ordinary command step may declare `accepted_exit_codes` to make only listed terminal statuses acceptable:

```yaml
steps:
  apply:
    command: git apply --3way change.patch
    accepted_exit_codes: [0, 75]
```

The list must be non-empty, unique, contain `0`, and contain only integers from `0` through `255`. An accepted nonzero status still sets `{prev.success}` to `false`, but continues through normal workflow transitions such as `if.head-changed`. A missing or unlisted status, timeout, or other command runtime error raises `CruiseError::RequiredCommandFailed` and stops the graph immediately, even when `if.fail` is configured. Required commands do not use automatic rate-limit retries; their first process status is authoritative. The field is supported on ordinary command steps (including command steps inside groups), not prompts, options, call sites, wrappers, or parallel children.

<a id="dynamic-model-selection"></a>
### Dynamic Model Selection

When the `command` array contains a `{model}` placeholder, cruise resolves it at runtime based on the effective model for each step:

- **Model specified** (via top-level `model` or step-level `model`): replaces `{model}` with the model name.
- **No model specified**: removes the `{model}` argument and its immediately-preceding `--model` flag automatically.

A step-level `model` field overrides the top-level `model` default for that step only.

The same brace escaping used for template variables (see [Variable Reference](steps.md#variable-reference)) applies here: `{{model}}` is the literal string `{model}`, not the placeholder. Any other unescaped `{name}`, an empty `{}`, an unclosed `{`, or a lone `}` is a template syntax error.

```yaml
command:
  - claude
  - --model
  - "{model}"      # replaced at runtime, or --model/{model} pair is stripped if no model
  - -p

model: sonnet      # default; steps without model: use this

steps:
  planning:
    model: opus    # overrides the default for this step only
    prompt: "Create a plan for: {input}"
```

### Ordered mixed-backend candidates

`model` and `plan_model` arrays may mix strings with candidate objects that select `sdk: jcode`, `sdk: devin`, or a `command` argv. Objects are array-only, require a nonblank `model`, accept optional `disabled_during`, and cannot set both backend fields. Without either selector, the candidate inherits the effective top-level backend. Strings inherit that backend as well. See [Devin CLI over ACP](sdk.md#sdk-devin).

```yaml
sdk: jcode
model:
  - provider-a/main
  - model: external-model
    command: [llm-cli, --model, '{model}']
  - {model: provider-b/spare, sdk: jcode}
```

Legacy scalar models and plain-string model lists under a top-level `command` keep their previous behavior: only the first entry is used, with the existing same-model rate-limit retry. An array containing candidate objects instead uses ordered candidate selection. Model resolution and environment overrides still replace or inherit the whole field as before; `plan_model` unset or empty inherits `model`. Mixed execution preflights the whole candidate chain and normally switches only when typed backend evidence proves retrying is safe. See [SDK mode](sdk.md#sdk-mode) for the capability and replay-safety contract, and [Devin CLI over ACP](sdk.md#sdk-devin) for Devin's support and limitations.

<a id="prompt-languages"></a>
### Prompt Languages

UI display language is independent of prompt languages. Configure it with application `uiLanguage` or `CRUISE_UI_LANGUAGE`; a WebUI browser can override the server default with its own language selector. These settings do not change `languages.pr` or `languages.plan`.

`languages.pr` controls the language for auto-generated PR titles and bodies, and `languages.plan` controls the language for Cruise's built-in planning prompts. Workflow and `default.yaml` values take precedence over the corresponding application preference; application values fill a missing plan or PR language independently, including when only one `languages` member is configured. The deprecated top-level `pr_language` and `plan_language` fields also count as explicit values. `CRUISE_LANGUAGE_PR` and `CRUISE_LANGUAGE_PLAN` override configured values; blank environment values are ignored. If no configured value applies, the first non-empty of `LC_ALL`, `LC_MESSAGES`, `LANG`, and `LANGUAGE` is mapped once (an unsupported value does not fall through), then `English`.

```yaml
languages:
  pr: Japanese             # PR title/body will be generated in Japanese
  plan: Japanese           # generated/updated plans and plan answers will be in Japanese
```

The effective values are available to built-in templates as `{pr.language}` and `{plan.language}`.

<a id="commit-and-pr-templates"></a>
### Commit and PR Templates

Optional top-level string keys `commit_message_template` and `pr_body_template` customize the host-created commit and PR body in the worktree PR creation path. Set them in the workflow, user `<config_dir>/default.yaml`, project `.cruise/default.yaml`, or application `config.yaml` / `config.json`; application config also accepts `commitMessageTemplate` and `prBodyTemplate`. Precedence is workflow > project defaults > user defaults > application settings > unset, then `CRUISE_COMMIT_MESSAGE_TEMPLATE` and `CRUISE_PR_BODY_TEMPLATE` override the configured values. These are not CLI options.

```yaml
commit_message_template: "{title} [{session_id}]"
pr_body_template: |
  ## Summary
  {body}
```

| Template | Allowed variables |
|----------|-------------------|
| `commit_message_template` | `{title}`, `{issue}`, `{session_id}`, `{branch}` |
| `pr_body_template` | `{title}`, `{body}`, `{issue}`, `{session_id}`, `{branch}` |

`{title}` is the LLM-generated PR title, `{body}` is the LLM-generated PR body, `{issue}` currently always expands to an empty string, `{session_id}` is the session ID, and `{branch}` is the worktree branch name. These templates do not automatically add issue-closing text.

Unknown variables and malformed syntax are rejected at workflow load/compile time. Escape literal braces as `{{` and `}}`.

When both templates are unset, existing behavior is unchanged: the commit uses the generated PR title or existing input fallback, and an empty PR title uses `--fill`. These settings do not affect current-branch runs, `create_pr: false`, agent-created commits, or squash-merge messages.

<a id="session-title-generation"></a>
### Session Title Generation

After plan approval, cruise generates a concise session title (up to 80 characters) shown in `cruise list` and the WebUI sidebar instead of the raw task input.
 
<a id="environment-variables"></a>
### Environment Variables

`CRUISE_JCODE_CLI_PATH` selects the jcode executable from the Cruise process environment. It is not a workflow configuration key and cannot be supplied through workflow `env:`.

Environment variables can be set at workflow and step level. Step-level values override workflow-level values for that step only. Parallel children add a third level: workflow < parallel block < child. Values support template variable substitution; each child resolves its own values against the variables from before the block.

Process-level configuration overrides apply after workflow and defaults resolution. Supported names and value types are:

| Variable | Configuration key | Value |
|---|---|---|
| `CRUISE_MODEL` | `model` | model |
| `CRUISE_PLAN_MODEL` | `plan_model` | model |
| `CRUISE_ADVISOR_MODEL` | `advisor_model` | model |
| `CRUISE_SUBAGENT_MODEL` | `subagent_model` | model entry |
| `CRUISE_SDK` | `sdk` | text (`jcode` or `devin`) |
| `CRUISE_COMMAND` | `command` | JSON array |
| `CRUISE_MAX_RETRIES` | `max_retries` | integer |
| `CRUISE_INTERACTIVE_PLANNING` | `interactive_planning` | boolean |
| `CRUISE_CLEANUP_AFTER_PR` | `cleanup_after_pr` | boolean |
| `CRUISE_FORCE_EXEC` | `force_exec` | boolean |
| `CRUISE_COMPUTER_USE` | `computer_use` | boolean |
| `CRUISE_PERMISSION` | `permission` | text: `read-only`, `edit`, or `full` |
| `CRUISE_DISALLOWED_TOOLS` | `disallowed_tools` | JSON array |
| `CRUISE_COMMIT_MESSAGE_TEMPLATE` | `commit_message_template` | text |
| `CRUISE_PR_BODY_TEMPLATE` | `pr_body_template` | text |
| `CRUISE_RETRY` | `retry` | JSON object or `null` |
| `CRUISE_RETRY_BASE_DELAY_MS` | `retry.base_delay_ms` | integer |
| `CRUISE_RETRY_MAX_DELAY_MS` | `retry.max_delay_ms` | integer |
| `CRUISE_RETRY_MODEL_FALLBACK` | `retry.model_fallback` | boolean |
| `CRUISE_RETRY_FALLBACK_CHAINS` | `retry.fallback_chains` | JSON object |
| `CRUISE_LANGUAGES` | `languages` | JSON object |
| `CRUISE_LANGUAGE_PR` | `languages.pr` | text |
| `CRUISE_LANGUAGE_PLAN` | `languages.plan` | text |
| `CRUISE_RUN_ALL_PARALLELISM` | app `run_all_parallelism` | integer, at least 1 |

Names normally use `CRUISE_` plus the uppercase key path, replacing dots and hyphens with underscores. The language child names above are the only supported spellings. Values are trimmed and whitespace-only values are ignored. Booleans accept only `true`, `false`, `1`, or `0`; integers are unsigned decimal digits without a sign. Text is literal. Model values are literal single models unless they start with `[` or `{`, in which case they are parsed as JSON and must match the field's normal model shape. In particular, `CRUISE_MODEL` and `CRUISE_PLAN_MODEL` now accept JSON arrays: values beginning with `[` or `{` were previously treated as literal model names. Arrays with fallback entries enable model fallback as in YAML. Other composite values require JSON, not YAML flow syntax. Use JSON `null` for an optional value or `[]` for an empty list where supported, not a blank value. Invalid values produce an error naming the variable and still undergo normal configuration validation.

Parent objects are applied before child overrides: `CRUISE_LANGUAGES` replaces the entire `languages` object, then `CRUISE_LANGUAGE_PLAN` and `CRUISE_LANGUAGE_PR` override their respective members. Likewise, `CRUISE_RETRY_MAX_DELAY_MS` overrides the corresponding field in `CRUISE_RETRY`. Setting `CRUISE_SDK` clears a configured command, while `CRUISE_COMMAND` clears a configured SDK. Setting both nonblank variables is an error. For example:

```sh
export CRUISE_MODEL='["provider/primary", "provider/fallback"]'
export CRUISE_RETRY='{"base_delay_ms":1000}'
export CRUISE_RETRY_MAX_DELAY_MS=5000
```

`CRUISE_RUN_ALL_PARALLELISM` overrides the app setting for WebUI Run All and effective config display, but is not saved to the config file. It does not change CLI `run --all`, which uses `--parallelism`.
With the resident daemon, the CLI sends its working directory and allowlisted workflow-override variables (such as `CRUISE_MODEL`, `CRUISE_PLAN_MODEL`, and `CRUISE_SDK`) with each request; they apply only to that request. Process-level variables such as `PATH`, `GH_TOKEN`, provider credentials, `CRUISE_FORGE`, and notification or auth switches come from the daemon environment. Restart the daemon with `cruise daemon restart` after changing them. Autostart removes workflow-override variables from the daemon environment; explicit `cruise daemon start` or `serve` preserves them. WebUI requests use the daemon environment and generally its home-directory working directory; WebUI exec uses the selected Directory as its working directory.

`CRUISE_UI_LANGUAGE` controls the process UI language, not a workflow field or generated prompt language. See [`cruise config`](cli-reference.md#cruise-config) for supported tags and precedence.

`CRUISE_COMMIT_COAUTHOR_NAME` and `CRUISE_COMMIT_COAUTHOR_EMAIL` add a `Co-authored-by:` trailer to the commits cruise creates for a PR. Both must be set and non-blank, and a name containing `<`, `>`, or a line break -- or an invalid address -- disables the trailer instead of failing the commit.

`CRUISE_SKIP_AGENT_AUTH_CHECK=1` bypasses the SDK startup OAuth expiration check described under SDK Mode. It is a process-only runtime switch, not a workflow-config override. Only the exact value `1` skips the check.

`CRUISE_USAGE_RECORDING` is a process-only runtime switch. Set it to `0` or `false` to disable local usage recording; `1`, `true`, or an unset value enables it. Values are trimmed and case-insensitive. Other values enable recording with a warning.

```yaml
env:                        # top-level: applied to all steps
  ANTHROPIC_API_KEY: sk-...
  TARGET_ENV: production

steps:
  deploy:
    command: ./deploy.sh
    env:                    # step-level: merged over top-level env
      TARGET_ENV: staging   # overrides top-level value for this step only
      LOG_LEVEL: debug
```

<a id="application-configuration"></a>
## Application configuration

Cruise stores application settings separately from workflow YAML in `$XDG_CONFIG_HOME/cruise/config.json` or `config.yaml`. If both exist, JSON wins. See [workflow config file resolution](#config-file-resolution) above for workflow selection and other settings.

<a id="ui-language"></a>
### UI language

Set `uiLanguage` in application configuration, or use `cruise config --set-language ja`. The alias `ui_language` is accepted on input. Supported explicit tags are `en`, `zh-CN`, `es`, `fr`, `pt-BR`, `ja`, and `ko`, with case and `_`/`-` variations accepted. `auto` means unspecified; `cruise config --set-language auto` clears the saved setting. Invalid values are rejected when setting or validating application configuration.

For CLI, `CRUISE_UI_LANGUAGE` takes precedence over `uiLanguage`, then system locale, then English. A blank or `auto` environment value defers to the next layer. Invalid environment values produce an English warning and are ignored. System locale detection uses the first nonempty `LC_ALL`, `LC_MESSAGES`, `LANG`, or `LANGUAGE`, without trying later variables when that value is unsupported. Windows also consults the user locale if environment variables do not determine one. macOS and Linux use environment variables only, so a GUI launch without them defaults to English.

The WebUI uses its browser's `cruise_ui_language` cookie when valid, otherwise the server process default. Selecting a language in the WebUI saves the cookie and reloads the page, without changing application configuration. UI language is independent of workflow `languages.pr` and `languages.plan`, which control generated prompts.

<a id="output-preferences"></a>
### Global output preferences

Application `config.yaml` and `config.json` accept the same global prompt-language and template settings. The template keys also accept the camelCase aliases `commitMessageTemplate` and `prBodyTemplate`:

```yaml
languages:
  plan: Japanese
  pr: English
commit_message_template: "{title} [{session_id}]"
pr_body_template: |
  ## Summary
  {body}
```

The JSON form uses the same keys and value types, for example:

```json
{
  "languages": {"plan": "Japanese", "pr": "English"},
  "commit_message_template": "{title} [{session_id}]",
  "pr_body_template": "## Summary\n{body}"
}
```

Resolve each prompt language independently: a workflow `languages.plan` / `languages.pr` value (or its corresponding legacy `plan_language` / `pr_language` field) takes precedence over project defaults, then user defaults, then the application preference. `CRUISE_LANGUAGE_PLAN` / `CRUISE_LANGUAGE_PR` override configured values; locale inference is used only when neither a configured value nor an environment override applies. Template settings follow workflow > project defaults > user defaults > application settings, then the matching template environment overrides. These preferences and templates do not change the UI language. Built-in templates use the effective values as `{plan.language}` and `{pr.language}`.

<a id="config-hot-reload"></a>
## Config hot-reload

During `cruise run`, the config file is checked for changes between steps. If the file has been modified (detected via mtime), the updated config is reloaded automatically without a restart. This lets you adjust prompts, add steps, or change settings while a session is running.

> **Note:** Hot-reload applies only to sessions started from an external config file, not an embedded built-in workflow. The current step must still exist in the new config for reload to take effect. Newly declared flags absent from the session's saved values are off.

<a id="rate-limit-retry"></a>
## Rate Limit Retry

Without a jcode SDK fallback policy, cruise retries the same model with exponential
backoff when command stderr contains rate-limit wording or a standalone `429`
token (not incidental `429` substrings). The jcode SDK also treats `usage limit`,
`session limit`, and `overloaded` as limits:

- Initial delay: 2 seconds
- Maximum delay: 60 seconds
- Default retry count: 5 (override with `--rate-limit-retries`)

The jcode SDK additionally supports a fallback policy through an optional
`retry:` block or a workflow-level model array with fallback entries. An
explicit `retry:` block can configure the policy:

```yaml
retry:
  base_delay_ms: 500        # default: 500
  max_delay_ms: 300000      # default: 300000
  model_fallback: true      # default: true
  devin_prompt_limit_resend: false  # default: false
  fallback_chains:
    default:
      - provider-a/model-a
      - provider-b/model-b
    "provider-a/*":
      - provider-c/*
```

With a jcode retry policy, a 429, 5xx, other 4xx, or network failure switches to the next fallback immediately; the same model is retried only when no usable fallback remains. Declaring `retry:` enables this classification and backoff even with `model_fallback: false` or empty chains. To keep historical behavior, omit `retry:` and use scalar or unset model fields. Workflow-level model arrays with fallback entries enable model fallback. A legacy command-only workflow retains historical behavior and ignores `retry:`. For candidate lists with Devin, an explicit `model_fallback: false` disables switching after failure without disabling proven same-model retries. See the [Devin ACP SDK reference](sdk.md#devin-usage-limit-retry).

**Devin ACP usage limits.** After `session/prompt` is sent, a usage-limit refusal permits proven retry only for a fresh, quiet turn with an explicit zero-effect report (zero tool calls, changed files, and commands run), a verified unchanged working tree, and a reaped process. Cruise first switches to the next usable candidate when fallback is permitted and retry budget remains. Otherwise it retries the same model in a fresh session only with an explicit positive reset hint whose full duration is at most `retry.max_delay_ms` and with retry budget remaining. It does not clamp the hint or substitute exponential backoff.

The default-off `retry.devin_prompt_limit_resend` is a separate compatibility opt-in for a fresh, quiet usage-limit refusal without proof of zero effects. It still requires a verified unchanged tree and a reaped process. It can switch only to a different eligible candidate, never wait to resend to the same model. The original prompt may have run silently, so enable this only if duplicate execution is acceptable. Observed activity, a changed or unverifiable tree, uncertain cleanup, resumed sessions, cancellation, authentication errors, and generic `unavailable` do not qualify.

With an effective retry policy, a classified rate limit on a named model records a 30-minute cooldown shared across sessions in the same process, even when a replay barrier prevents retry. Later policy-enabled requests and explicit candidate lists can skip cooling models at selection. An ordinary scalar without retry policy is not cooldown-gated. Cooldown is independent of the provider reset hint and does not prevent a proven same-model retry after the allowed wait.
