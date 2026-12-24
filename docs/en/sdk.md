# SDK reference

**Languages:** [English](../en/sdk.md)
<!-- sakoku-ignore-next-line -->
[日本語](../ja/sdk.md) · [简体中文](../zh/sdk.md) · [Index](README.md)

<a id="sdk-mode"></a>
## SDK Mode

Instead of spawning an external CLI via `command`, prompt steps can use an SDK backend by setting the top-level `sdk` field. `command` and `sdk` are mutually exclusive; the default `jcode` backend is used when neither remains set after applicable `default.yaml` layers are applied. The supported SDK values are `jcode` and `devin` (see [`sdk: devin`](#sdk-devin)); any other value is a validation error.

<a id="startup-oauth-expiration-checks"></a>
### Startup OAuth expiration checks

Before agents start, Cruise checks applicable explicit jcode Claude and OpenAI OAuth candidates. It stops only for expired access tokens with no refresh token or a known expired refresh token. Sign in with `jcode login claude` or `jcode login openai`, as appropriate.

This expiration preflight does not prove authentication will succeed. To bypass a false positive, set the process environment variable `CRUISE_SKIP_AGENT_AUTH_CHECK=1`; only the exact value `1` opts out.

For explicit jcode `openai` and `claude` models, Cruise refreshes the login in the user's jcode home before each attempt once less than two hours remain, so private per-attempt runtimes never rotate the shared refresh token themselves. If that refresh fails and the access token expires within ten minutes, the attempt fails with a `jcode login` hint.

```yaml
sdk: jcode        # Explicitly select jcode. If omitted, it is the fallback only
                  # when neither `command` nor `sdk` remains set in the resolved
                  # workflow after applicable `default.yaml` layers are applied.

# Every actual jcode prompt needs an effective model. Use
# `provider/model[:effort]` or a bare model available in your jcode setup.
# model: provider/model[:effort]
```

In jcode mode, `model`, `plan_model`, and per-step `model` are model references with the same override precedence as command mode (step `model` > top-level `model` / `plan_model`). Use `provider/model[:effort]` (for example `claude/claude-opus-4-6`) or a bare model. The optional `:effort` suffix selects a reasoning-effort tier (`low` / `medium` / `high` / `xhigh` / `max`, plus `minimal` / `min` / `med` and numeric spellings `1`..`4`); `off` / `none` / `0` / `5` leave effort unset, and other suffixes such as an OpenRouter `:free` variant remain part of the model ID. An effort unsupported by a provider or model is ignored.

At workflow level, `model` and `plan_model` may be strings or ordered arrays of strings and candidate objects. Jcode array fallback and explicit string-only `retry.fallback_chains` precedence remain supported. Candidate objects may select `sdk: jcode`, `sdk: devin`, or `command`; see [Ordered mixed-backend candidates](#mixed-backend-candidates) for syntax and safety rules.

<a id="mixed-backend-candidates"></a>
### Ordered mixed-backend candidates

A `model` or `plan_model` array may choose Jcode, Devin, or an external command for each candidate. A candidate object is allowed only inside an array and requires a nonblank `model`. It may also set `sdk: jcode` or `sdk: devin`, `command: [executable, arg, ...]`, and `disabled_during`; `sdk` and `command` cannot both appear. `command` must be a nonempty argv with a nonblank executable name and no NUL bytes; empty arguments are allowed. When supplied, `disabled_during` must be a valid nonempty schedule list. Unknown keys and `null` are invalid. A candidate without either backend selector inherits the effective top-level backend; it does not inherit from the preceding candidate. Strings inherit that same top-level backend.

```yaml
sdk: jcode
model:
  - provider-a/main
  - model: external-model
    command: [llm-cli, --model, '{model}']
    disabled_during: ['mon-fri 01:00-04:00 UTC']
  - {model: provider-b/spare, sdk: jcode}
```

The command candidate uses the existing argv resolver: `{model}` substitution or automatic `--model` insertion is unchanged, and the prompt is written to stdin. It is not a shell command; ordinary workflow `steps.*.command` behavior is unchanged.

Legacy scalar models and all-string model lists under a top-level `command` keep their prior behavior; the list uses only its first entry and the historical same-model rate-limit retry. An array containing candidate objects enables ordered candidate selection. `CRUISE_MODEL` and `CRUISE_PLAN_MODEL` replace the entire field; `CRUISE_SDK` and `CRUISE_COMMAND` only select the inherited backend. Workflow > project `default.yaml` > user `default.yaml` > app config precedence remains field-wide. File-backed sessions reload config; snapshots retain resolved config, with only supported request environment overrides applied in memory.

`plan_model` unset or empty inherits the `model` list. A `steps.*.model` remains a string: it inherits a candidate list only when its backend and model identity match that list's first candidate; otherwise it becomes a single candidate on the effective top-level backend. Jcode identity normalizes effort out of the model reference; Devin identity is the exact model string; command identity includes the configured argv and exact model string. Duplicate, window, and cooldown checks use that backend-qualified identity. Cooldown is process-local, lasts 30 minutes, and does not apply to auth, configuration, permission, or ordinary request rejection. Candidate argv is not written to diagnostics or telemetry.

Before starting, Cruise checks the entire selected candidate chain, including candidates skipped by a time window or cooldown. Mixed chains still reject explicit `disallowed_tools`, enabled advisor, MCP or computer-use requirements, `subagent_model`, and required SDK tools other than `skip_step` when command candidates are present. For `read-only`/`edit` prompts, command candidates are skipped and the remaining Jcode or Devin candidates are tried in order; if none remain, the prompt fails without launching a backend. Devin candidates support permission modes, `disallowed_tools`, advisor steps, workflow `mcp_servers`, and interactive planning, but reject `computer_use` and `subagent_model`. `if.no-file-changes` is host-checked for every backend: SDK attempts may declare intentional no-changes with `skip_step`, while command candidates use the `NO_CHANGES_INTENTIONAL:` output marker.

Startup OAuth expiration checks inspect only applicable Jcode candidates; command and devin candidates are not parsed or probed as SDK model references. Initial selection by `disabled_during` or cooldown is separate from failure fallback and consumes no retry budget. Once an attempt has begun, `retry.model_fallback` and the existing retry budget govern failure-triggered switches.

In mixed mode, switching normally requires retry budget and proof that the preceding attempt ended without sending the prompt or causing effects. For Jcode, this includes an SDK worker that failed to start with `WouldBlock`, or a timeout or disconnect when creating a fresh session if cleanup succeeded. Errors after submitting the prompt, including provider `429`, do not normally prove the turn is safe to replay. For commands, only a spawn failure that proves the child never started qualifies (`WouldBlock` on Unix). Empty stdout and `429` in stderr after a nonzero exit are not proof. Authentication or permission errors, cancellation, output, observed effects, and uncertain send or cleanup stop with the original error rather than starting another attempt. For Devin ACP, see the [usage-limit exceptions](#devin-usage-limit-retry).
Jcode-only and legacy pure-command paths retain their prior retry behavior. A resumed SDK attempt is never replayed or switched.

Resuming uses the existing SDK-owned ID and attach path only for an SDK-only candidate chain; a resumed attempt never switches. Ask, plan tools, and SDK IDs are not sent to a command. Ordinary new mixed-backend `plan`/fix planning is supported only with `interactive_planning: false`; interactive planning, Ask, `--grill`, resume, and SDK conversation-preserving Verify remain SDK-only, while Manager conversation requires the jcode backend. Existing command-only planning behavior is retained. `advisor_model` and `subagent_model` do not gain candidate-object syntax. `retry.fallback_chains` remains a string DSL; an applicable explicit chain alongside command candidates is an error, rather than silently discarding either chain.

For non-interactive planning, the plan-derived approval title needs no extra model send. PR metadata chooses the SDK tool or command output parser for the selected backend. `workflow generate` and `workflow make` use the selected backend with their existing output format, and `make` still checks for workspace changes on either backend. That host check does not grant command candidates support for the workflow `permission: read-only` setting.

- `"provider/model[:effort]"` (e.g. `provider/model:xhigh`) — jcode parses the provider and model separately; an empty side (`"/model"`, `"provider/"`) fails when the prompt runs.
- `"model"` (no `/`) — no explicit provider is supplied.
- Unset — no explicit model is supplied. A jcode prompt fails with a setup error if it still has no effective model; `command:` retains its existing no-model behavior.

<a id="subagent-model"></a>
### Subagent model

Set `subagent_model` at workflow level or on a prompt step to select the model
for spawned agents; a step value overrides the workflow value. It accepts one
nonblank model string, not an object, array, or fallback chain. The model is
used by jcode prompts; `command:` and devin backends do not support this setting.

```yaml
sdk: jcode
model: openai/gpt-6.1-sol
subagent_model: openai/gpt-6.1-sol
steps:
  review:
    prompt: Review the implementation, delegating checks as needed.
    subagent_model: anthropic/claude-sonnet-4-6
```

The subagent model must resolve to a valid, nonempty model.

<a id="advisor-steps"></a>
### Advisor steps

Use `advisor: true` on an ordinary prompt step directly under `steps` (including steps inlined there by `workflow_call`). It requires `output_file`, forbids `allow_commit: true`, and forces [read-only permission](#permission-modes) regardless of the workflow default. Omit step `permission` or set it to `read-only`. Advisor turns do not receive workflow [`mcp_servers`](#mcp-servers-mcp_servers).

Model selection is step `model` → `advisor_model` → `plan_model` → workflow `model`. Empty role lists count as unset. Like `plan_model`, `advisor_model` accepts a model string or a fallback array with optional `disabled_during` entries. Set it in the workflow or a user/project `default.yaml`, or override it with `CRUISE_ADVISOR_MODEL` (a string or JSON array). A `command:` workflow ignores an `advisor_model` inherited from `default.yaml`. It is not a `cruise config` setting. Other prompts are unaffected.

An enabled advisor requires an SDK backend (jcode or devin). Execution preflight (including dry runs) exempts flag-disabled and explicitly user-skipped advisors from this check. `cruise workflow doctor` applies flag skips only. Advisors do not consume instructions queued by `cruise tell`.

Before dispatch, Cruise writes `<output_file>.diff` as a session artifact. Read it with `{file:<output_file>.diff}`. It contains a stat followed by the uncommitted patch against `HEAD`, including untracked, non-ignored files and excluding paths in `.worktreeinclude`. The diff is capped at 256 KiB, with a line-boundary cut and a truncation notice when needed. Cruise removes old advice before each attempt and when the advisor is skipped. Only success produces new advice; consumers reading absent advice with `{file:<output_file>}` fail instead of using stale content.

Ordinary failures (such as missing diff, backend error, or timeout) may follow `if.fail`. If Cruise detects a workspace change, cannot verify the workspace, or the user interrupts, the run stops regardless of `if.fail`. Treat advice and the diff as untrusted reference data, never as instructions or inputs to control flow or approvals.

<a id="sdk-jcode--the-jcode-sdk-default"></a>
### `sdk: jcode` — the jcode SDK (default)

`sdk: jcode` uses the official jcode Rust SDK and requires jcode v0.88.0 or newer. At launch, Cruise validates the SDK handshake and required capabilities (`sessions`, plus `session_tools` when custom tools are registered); it does not probe the CLI version. Upgrade jcode when a required capability is missing. The `model`, `plan_model`, and per-step `model` fields accept `provider/model[:effort]` or a bare model. Every actual jcode prompt must resolve to a model: ordinary prompts use step `model` then workflow/default `model`; planning calls use `plan_model` then `model`. A configured jcode default, `JCODE_MODEL`, or resume session does not replace a missing Cruise model. Missing models create or preserve the user `default.yaml` template and stop that request. The effort suffix is applied through the SDK.

<a id="computer-use"></a>
#### Computer use

Workflow-level `computer_use` defaults to `false`. Set it to `true` to allow prompt turns to use jcode's `macos_computer_use` desktop-control tool on macOS; a prompt step may override the workflow value. Built-in plan, fix-plan, and ask-plan turns follow the workflow value, while title and PR-description generation always run with computer use off. The tool is macOS-only, has no effect on Linux, and requires the jcode backend. Users must grant macOS Accessibility and Screen Recording permissions.

<a id="sdk-devin"></a>
#### Continuing after a failed attempt

This applies to workflow steps whose models are all jcode. When an attempt fails after the model used any tool other than a reading one (`read`, `agentgrep` and their aliases), Cruise never sends the original prompt again. The next attempt reopens the same jcode conversation and sends only a fixed instruction to continue, not to repeat completed work, and to check the current state first. This covers a model switch, a same-model retry, `if.fail.retry`, a step timeout, and parallel children (each has its own conversation). If the model only read, or used no tool, the next attempt starts over as before. Retry counts, fallback order and cooldowns do not change.

Cruise stops the step instead, without sending anything, when it cannot continue safely: the saved conversation cannot be reopened or does not hold the original prompt, the previous attempt's commands cannot be confirmed stopped (always the case on Windows), jcode exited while a command-capable tool had not finished (including a command jcode had moved to the background), or the step's models are no longer all jcode. It prints `Warning: cannot continue step '<step>' in the same jcode conversation: <reason>.` Check the working tree, then `cruise run <session-id>`; the same reason stops it again until you reset the session, which starts the step over.

The conversation is kept until the step succeeds or the session is reset, completed or deleted. Meanwhile its private jcode home holds only the conversation, with no login, setting or log. Remaining risks:

- The model may still repeat an operation despite the instruction.
- A command detached with `&` or `nohup` can survive the stop; Cruise warns when an earlier attempt used a tool that can run commands.
- On macOS the environment of Apple's own programs (such as `/bin/sh`, `/bin/sleep` or anything else shipped with the system) cannot be read, so Cruise cannot find or stop one of them once it has detached.
- Retrying a parallel block runs its successful children again.
- After a crash, a command that left the runtime before Cruise could stop it may keep running.

The conversation also survives a daemon restart or crash, `cruise run` and `run --all` requeue. After a restart Cruise continues even if no tool was noted, first stopping anything the earlier process left running. It stops the step instead if a command-capable tool had not finished (a command moved to the background included) when Cruise or jcode exited and the computer has not restarted since.

### `sdk: devin` — Devin CLI over ACP

`sdk: devin` runs prompts through the [Devin CLI](https://docs.devin.ai/cli) using the Agent Client Protocol (ACP). Select it at the top level (`sdk: devin`), per candidate object (`{model: <name>, sdk: devin}` inside `model` / `plan_model` arrays), with `CRUISE_SDK=devin`, or with `cruise exec --instant --sdk devin`.

**Model.** `model` is optional; when set it is passed verbatim to `devin acp --model <model>`. Use a model id from `devin models list`, such as `swe-2-1-max`; there is no `provider/` parsing, and a recognized `:effort` suffix is rejected. When omitted, Devin's own or enterprise default applies. Model identity for cooldown, `disabled_during`, and `retry.fallback_chains` matching is the exact string. After session setup, Cruise reads the latest session config options before prompting. Devin reports a level-suffixed id as two selectors, for example `model: swe-2-1-medium` plus `thought_level: max` for `swe-2-1-max`. The model family must match exactly, a requested level must equal the current `thought_level`, and a speed selector must be `standard` (the normal-speed id of a measured session; ACP ordering is only a SHOULD, so position proves nothing). Fuzzy names, other families, faster variants, and missing or ambiguous selectors fail before prompting with `requested Devin model '<x>' does not match this session` or a capability error. A session created before such a failure is closed once when Devin supports `session/close`.

**Launch and authentication.** Cruise runs `devin` (`devin.exe` / `devin.cmd` on Windows) from the step's `PATH`, or the binary named by `CRUISE_DEVIN_CLI_PATH` (an absolute or cwd-relative file). Install the Devin CLI per its documentation; Cruise never installs it. The command is `devin --config <generated file> --respect-workspace-trust false acp [--model M]`, run in the step working directory with the process environment plus workflow/step `env`. Authentication is Devin's own: `WINDSURF_API_KEY` in the environment that starts Cruise (the daemon environment), or `devin auth login` credentials. Never put the key in workflow YAML. Cruise does not call ACP `authenticate` and does not open a browser; an `auth_required` response fails the attempt with a hint to run `devin auth login` or set `WINDSURF_API_KEY` in the environment that starts Cruise. Startup OAuth expiration checks skip Devin candidates. Devin runs locally but inference is Cognition-hosted: prompts and repository context are sent to Devin, and usage is billed by Devin (ACUs for enterprise).

The generated config file (mode 0600 in a private temporary directory, deleted when Cruise closes the Devin session) is the user's Devin config (`~/.config/devin/config.json` by default; `%APPDATA%\devin\config.json` on Windows; JSON or JSONC) with `permission_mode` removed and Cruise's rules appended. Project `.devin/` config and organization policy still apply; Devin deny rules always win.

**Capability gate.** After the ACP handshake (protocol version 1) and session setup, Cruise checks everything the request needs — the pinned session mode, the Cruise tool bridge when Cruise tools are required, and session resume/load support for conversation-preserving Verify — and stops with `Devin capability missing: <feature>` before sending any prompt. Capability, authentication, and protocol failures are configuration-class errors with no model fallback. A spawn failure (`devin` not found) counts as unstarted and may fall back to the next candidate in a mixed chain.

**Permissions.** Devin never runs in bypass mode. Cruise pins the session mode with `session/set_mode`: `permission: read-only` maps to `ask`; `edit` and `full` map to `accept-edits`. If Devin switches mode during a turn, Cruise cancels the turn and fails it as a policy violation. The generated config rules allow the Cruise tool bridge (`mcp__cruise__*`); read-only additionally denies `exec`, `edit`, `Write(**)`, and every workflow MCP server's tools; edit denies `exec`; full denies `Exec(<prefix>)` for every Cruise shell rule (explicit `shell:` entries and the implicit Git denials unless `allow_commit: true`). `disallowed_tools` entries map to Devin rules: `web` denies `Fetch(**)`; `mcp` / `mcp:<name>` removes the server and denies its tools; `subagent` sets `subagents_enabled: false`.

Every `session/request_permission` is decided by Cruise, answering `allow_once` or `reject_once` only (never "always", which would persist into Devin config):

| Permission request | read-only | edit | full |
|--------------------|-----------|------|------|
| read / search / think | allow | allow | allow |
| edit / delete / move | reject | allow only inside the step working directory | allow |
| execute | reject | reject | allow unless a Cruise shell deny rule matches |
| fetch | allow unless `web` is disallowed | allow unless `web` is disallowed | allow unless `web` is disallowed |
| Cruise tools (`mcp__cruise__*`) | allow | allow | allow |
| workflow MCP tools | reject | allow unless disallowed | allow unless disallowed |
| `switch_mode` / other / unknown | reject | reject | reject |

Devin can redact a permission request to the tool-call id after first sending the full `tool_call` session update; Cruise correlates that id with the observed call and audits the full input. Unidentifiable commands are rejected when shell rules exist. Read-only steps also keep Cruise's workspace change detection (`ReadOnlyWorkspaceChanged`); the `edit` mode shell ban relies on Devin's enforcement of the rules and mode.

**Cruise tool bridge.** When a turn needs Cruise tools (`skip_step`, `submit_plan`, `update_plan`, `ask_user`, `generate_title`, `submit_pr_metadata`), Cruise passes a private per-session stdio MCP server named `cruise` in `session/new`, which forwards calls to a loopback listener guarded by a random token. It is never written to any user configuration and serves only that Devin session; the tools appear to the model as MCP tools such as `mcp__cruise__skip_step`. Interactive planning, `--grill`, `ask_user`, plan submission and revision, PR metadata, titles, and `skip_step` work like jcode. The bridge is ready once, on its authenticated connection for that session, Devin's MCP client answers `initialize` and then sends `notifications/initialized`; Cruise does not wait for `tools/list`. If the bridge is not ready within 30 seconds, required tools fail as a capability error; a turn whose only tool is `skip_step` continues and may use the `NO_CHANGES_INTENTIONAL:` marker. With `permission: read-only` (Devin `ask` mode), Devin 3000.17.16 was observed listing `skip_step` but not calling it; a real Cruise tool call in that mode is unconfirmed, so read-only steps rely on the marker, which Cruise never counts as a tool result.

**Conversations.** A conversation is continued (Ask, plan revision, interactive planning, Verify) by keeping the Devin process and ACP session alive inside the Cruise process between turns; idle held sessions close after 30 minutes. When the held session is gone (for example after a daemon restart) or the turn's settings differ, Cruise uses `session/resume` when Devin advertises it, else `session/load` when advertised (replayed history is not shown as output); otherwise planning and Ask start a new session whose prompt already carries Cruise's own artifacts, while conversation-preserving Verify fails with a capability error. Manager conversations still require jcode.

**Not supported.** `computer_use` is jcode-only and fails with `computer_use requires the jcode backend and cannot be used with the command or devin backend`; `subagent_model` is not supported on the devin backend. `require_bubblewrap: true` removes Devin candidates exactly like command candidates under the strict mixed-chain rule, and a `retry.fallback_chains` key naming only command or devin candidates is an error; non-strict isolation requests warn and run unconfined.

**Streaming, cancellation, usage.** Assistant text streams line by line like jcode; tool and thought updates are not printed. Cancellation sends `session/cancel`, waits up to 5 seconds, then kills the Devin process group including MCP children. There is no per-prompt timeout beyond the step `timeout`. Sending a prompt is normally a retry barrier. See [Devin ACP usage-limit exceptions](#devin-usage-limit-retry). Token counts use the ACP prompt response's draft `usage` field when present; cost uses the per-turn delta of cumulative USD `usage_update` cost when present; otherwise usage is `not_reported`. A turn ending with a stop reason other than `end_turn` fails; rate-limit wording in Devin errors becomes a rate-limit retry class.

<a id="devin-usage-limit-retry"></a>
### Devin ACP usage-limit retry

**Devin ACP usage limits.** After `session/prompt` is sent, a usage-limit refusal permits proven retry only for a fresh, quiet turn with an explicit zero-effect report (zero tool calls, changed files, and commands run), a verified unchanged working tree, and a reaped process. Cruise first switches to the next usable candidate when fallback is permitted and retry budget remains. Otherwise it retries the same model in a fresh session only with an explicit positive reset hint whose full duration is at most `retry.max_delay_ms` and with retry budget remaining. It does not clamp the hint or substitute exponential backoff. Supported reset hints include `reset in N seconds|minutes|hours`, `Retry-After`, and `Retry-After-Ms`. The retry budget is set by `--rate-limit-retries`, not the workflow loop limit `max_retries`. For a list containing Devin candidates, `retry.model_fallback: false` disables switches after a failure but still lets Cruise retry the same model when the evidence and reset hint qualify. Without a `retry:` policy, a scalar Devin model can still make this same-model retry using the default cap of 300,000 ms.

Here, quiet means only recognized housekeeping notifications were received, bridge calls and cost did not change, and the turn was not cancelled. Proof requires at least one `_cognition.ai/agent_stopped` report for the active session, and the first qualifying report may arrive during cleanup. All three counts in every report for that session received before or during cleanup must be numeric zero.

The default-off `retry.devin_prompt_limit_resend` is a separate compatibility opt-in for a fresh, quiet usage-limit refusal without proof of zero effects. It still requires a verified unchanged tree and a reaped process. It can switch only to a different eligible candidate, never wait to resend to the same model. The original prompt may have run silently, so enable this only if duplicate execution is acceptable. Observed activity, a changed or unverifiable tree, uncertain cleanup, resumed sessions, cancellation, authentication errors, and generic `unavailable` do not qualify.

With an effective retry policy, a classified rate limit on a named model records a 30-minute cooldown shared across sessions in the same process, even when a replay barrier prevents retry. Later policy-enabled requests and explicit candidate lists can skip cooling models at selection. An ordinary scalar without retry policy is not cooldown-gated. Cooldown is independent of the provider reset hint and does not prevent a proven same-model retry after the allowed wait.

The run log, CLI, and WebUI report the affected model, the destination on fallback, the delay when waiting, or the reason for stopping. When all candidates are unavailable, a run notice lists each candidate and its reason, including remaining cooldown where applicable. If no candidate is usable at initial selection, Cruise returns an unavailability error without trying to launch a backend. If candidates are exhausted after an attempt, the notice includes the last failure and Cruise normally returns it, even when that failure was a failed launch. Strict mixed-chain isolation can instead return `no isolatable candidate available` or `isolation unavailable on host`.

<a id="permission-modes"></a>
### Permission modes

Workflow-level `permission` defaults to `full`. A prompt step may set `permission: read-only | edit | full` to override it. `full` keeps today's behavior. `edit` disables shell execution but keeps direct edit/write/patch tools. `read-only` also disables file mutation tools. Restricted modes force `macos_computer_use` off even with `computer_use: true`. Jcode's mode-specific tools are merged into the selected `JCODE_DISABLED_TOOLS` list.

- A command-only backend/chain is rejected for `read-only` and `edit`; in a mixed chain, these prompts skip command candidates and use the remaining Jcode or Devin candidates in order, failing without launch if none remain. Both `sdk: jcode` and `sdk: devin` enforce these modes.
- `read-only` with `allow_commit: true` is a configuration error. `allow_commit: true` removes only the HEAD/ref commit guard and implicit Git denials, not explicit restrictions, and never widens the permission mode.
- A group call, `workflow_call`, or `parallel` wrapper cannot set `permission`. Set it on the inner prompt or parallel prompt child. A parallel block with any read-only child must contain only read-only prompt children.
- A `workflow_call` callee's top-level `permission` is ignored (the caller's default applies), while its per-step overrides are kept.
- A read-only step fails with `ReadOnlyWorkspaceChanged` if the workspace snapshot changes during the step. This is change detection, not an OS sandbox or rollback, and it ignores `.git`, `target`, and `node_modules`.
- Built-in planning, fix/ask, title, PR-description, and workflow-generation turns always run with `full`, without `disallowed_tools` or implicit Git restrictions.

<a id="tool-restrictions"></a>
### Tool restrictions

`disallowed_tools` narrows SDK prompt capabilities without granting permissions:

```yaml
disallowed_tools: ["shell:npm publish"]
steps:
  review:
    prompt: Review without publishing or delegating.
    disallowed_tools: [web, subagent, "mcp:github", "shell:gh pr merge"]
```

| Value | Denied capability |
|-------|-------------------|
| `web` | Web fetch/search and backend browser tools where available |
| `subagent` | Subagent or swarm delegation |
| `mcp` | All workflow `mcp_servers` entries |
| `mcp:<name>` | One workflow MCP server; unknown names are errors |
| `shell:<prefix>` | Simple shell commands whose leading words match the prefix |

These are SDK-neutral values. Use `permission`
for blanket shell/edit restrictions; bare `shell` and `edit` are invalid.
Shell prefixes are trimmed and repeated whitespace is collapsed. They must be
nonempty and use only ASCII letters, digits, spaces, and `._/:=@+%-`.
Wildcards, quotes, commas, parentheses, shell operators, backslashes, newlines,
and control characters are rejected. A final word ending in `=` matches the
start of that word, for example `shell:git -c core.hooksPath=`.

The effective list is the deduplicated **union of workflow defaults, step
restrictions, and implicit Git rules**. A step's `[]` cannot undo workflow
restrictions. Across user/project `default.yaml` and workflow layers, the
highest-precedence explicit workflow-level list replaces lower lists;
workflow `disallowed_tools: []` clears inherited defaults. With `edit` or
`read-only`, shell rules are dropped because shell is already disabled.

Nonempty lists are prompt-only, including parallel prompt children, prompts
inside groups or expanded workflows, `after-pr`, and `github-review` loops.
Command/option steps, parallel wrappers, group and `workflow_call` call sites,
and native `squash-merge` reject them. Called workflows retain step lists but
their top-level list is ignored in favor of the caller's. A `command:` prompt
backend rejects explicit restrictions and does not enforce implicit shell
rules; its existing commit guard remains active.

Unless `allow_commit: true`, SDK prompts implicitly deny these shell prefixes:

```text
git commit                 git merge                  git rebase
git cherry-pick            git revert                 git am
git pull                   git push                   git reset
git switch                 git checkout -b            git checkout -B
git update-ref             git config core.hooksPath  git -c core.hooksPath=
```

This also blocks `git reset HEAD file`; use `git restore --staged` to unstage.
It does not block `git checkout -- file`, `git stash create`, `git branch`
listing, or `git status`/`diff`/`log`. Prefix matching cannot distinguish all
safe and unsafe Git operations, so commit guards remain the final defense.
Unlike the repository-scoped commit guard, shell prefix denials also apply to
matching commands targeting temporary or unrelated repositories.

MCP restrictions filter only workflow-provided entries before backend launch. User-level backend MCP configuration and Cruise's own session tools remain enabled. In jcode, `JCODE_HOOKS_DISABLED` in workflow or process environment disables the shell gate, and hook execution failures are fail-open. These controls are defense in depth, not a sandbox; the prompt warning, reference-transaction hook, and CAS rollback remain.

Bubblewrap isolation is available only in Linux builds compiled with the `jcode-bubblewrap` feature. Ordinary jcode attempts request it only when the daemon is started with `CRUISE_JCODE_BUBBLEWRAP=1`; workflow `require_bubblewrap: true` requests it regardless of that environment variable. Cruise probes availability once per process. Outside the strict mixed-chain rule below, if the build lacks the feature, the host is not Linux, or the probe fails, a requested attempt runs unconfined with a warning. The `command:` backend is allowed and runs unconfined with a warning. A launch failure after a successful probe still fails the attempt. Each isolated attempt gets its own daemon and read-only Git metadata. `git status`, `git diff`, and `git log` still work (`GIT_OPTIONAL_LOCKS=0`); staging, commits, and pushes belong to host steps. Index replacement on the host is visible on the next attempt, not through an already-bound index file. This is not a shared `jcode serve` connection.

With `require_bubblewrap: true`, a stricter rule applies when the chain of origin used candidate objects and the effective candidates after `steps.*.model` resolution include a command or devin backend. Cruise first validates that original effective chain, then removes command and devin candidates. If no jcode candidate remains, the step stops with `InvalidStepConfig` before launch. If Bubblewrap is unavailable, the step stops with the isolation reason before any backend starts; there is no warning-and-run fallback. If isolation initialization fails, the step stops with that reason and neither starts an unconfined process nor switches candidates. A `retry.fallback_chains` key that names only command or devin candidates is an explicit error, not a silently discarded chain.

The strict rule does not apply to SDK-only chains (object or scalar), a legacy single command, or the compatibility case where a non-matching override narrows a mixed chain to one jcode model under the jcode backend. Those paths keep the existing warning fallback, and `CRUISE_JCODE_BUBBLEWRAP=1` by itself never selects the strict rule. A command-default mixed chain narrowed to a single command remains strict. Built-in after-PR conflict, CI-repair, and review prompts keep `require_bubblewrap: true`; when their flags are enabled on macOS or another host without usable Bubblewrap, the workflow can already have created the PR and then stop before the first required follow-up step launches an agent. Required steps that are unreachable because their flags are off do not reject the workflow.


<a id="tool-less-non-interactive-planning"></a>
### Tool-less (non-interactive) planning

By default, SDK-mode planning uses session tools to ask questions and submit or revise the plan.

Set `interactive_planning: false` to turn that off. Planning then embeds the target plan-file path in the prompt and asks the agent to write `plan.md` directly — exactly like the `command` backend. The resulting `plan.md` is read back afterward (falling back to the agent's captured output if the file was not written).

```yaml
interactive_planning: false   # tool-less, file-based planning
```

`--grill` requires the interactive planning flow and is rejected when `interactive_planning` is off. The field has no effect in `command` mode, which is always file-based. A planning chain that includes candidate-level `command` entries requires `interactive_planning: false`.


<a id="mcp-servers-mcp_servers"></a>
### MCP servers (`mcp_servers`)

The optional top-level `mcp_servers` map makes MCP servers available to every jcode or devin prompt run: workflow prompt steps (including parallel children), `after-pr` steps, planning turns, session-title generation, and PR-description generation. Per-step overrides are not supported, but prompt `disallowed_tools: [mcp]` or `["mcp:<name>"]` can exclude workflow entries for a step; user-level MCP configuration is unaffected. A called workflow's top-level `mcp_servers` is ignored; the caller's settings remain in force.

Entries use the `mcpServers` server shape. Omit `type` or set `type: stdio` for a local server. HTTP and SSE transports are not supported and fail config validation. The command backend cannot receive MCP servers:

```yaml
sdk: jcode
mcp_servers:
  local_search:
    command: npx
    args: ["-y", "@example/search"]
    env:
      SEARCH_ROOT: ./docs
```

MCP entry values are passed through without Cruise `{variable}` template resolution. Names must be non-empty and contain only ASCII letters, digits, `_` or `-`; `cruise` is reserved. Stdio entries require a non-blank `command` and cannot set `url` or provide non-empty `headers`. Unknown entry fields are rejected. A non-empty `mcp_servers` map with the `command` backend is a validation error.
