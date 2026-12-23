**Languages:** [English](../en/cli-reference.md)
<!-- sakoku-ignore-next-line -->
[日本語](../ja/cli-reference.md) · [简体中文](../zh/cli-reference.md) · [Index](README.md)
<a id="cli-reference"></a>
# Command-line reference

`cruise manager` provides experimental, one-shot commands for repository goals. Run `cruise manager --help` to list them. Explicitly approving a proposal registers a durable Goal and authorizes asynchronous execution; Manager verifies and publishes one PR/MR, then waits for a human merge. See [Manager goals and execution](sessions.md#experimental-manager-records) before using it.

```
cruise [OPTIONS] [INPUT] [COMMAND]

Commands:
  plan         Create an implementation plan for a task
  draft        Save a task description as a draft without generating a plan
  run          Execute a planned session
  tell         Send an instruction to a running session
  fix-model    Fix the Quint model instead of the code after the final check found mismatches
  list         List and manage sessions interactively
  manager      Discuss and manage repository goals
  clean        Remove sessions with closed/merged PRs
  usage        Summarize locally recorded token usage
  docs         Print embedded common or framework-specific E2E policy
  config       Show or update application-level configuration (`config.json` or `config.yaml`)
  exec         Execute a workflow or an instant task in the current directory (no plan, no worktree, no PR)
  ssh          Run a cruise command on a remote host through OpenSSH
  daemon       Manage the resident daemon lifecycle
  webui        Ensure the daemon is running and print its browser UI login URL
  install      Install/update a provider CLI to its latest stable version or inspect managed status
  update       Update a managed native installation; `--status` lists recorded transactions read-only
  workflow     Manage workflows: list/eject built-ins, generate, interactively make or check YAML (`doctor`), install GitHub packages (`add`, `remove`, `update`)

Arguments:
  [INPUT]  Initial input (legacy: positional input without a subcommand uses `plan`)

Options:
      --plan <INPUT>           Create a plan in the background and return immediately (pass `stdin` to read piped stdin explicitly)
      --skip-planning          Use the input directly as the plan, skipping LLM-based plan generation
      --no-force-exec          Ignore `force_exec: true` in the workflow config and plan as usual
      --repo <OWNER/REPO>      Repository (owner/repository, group/sub/project, or full URL; GitHub or GitLab) to clone into a temporary directory for planning and execution
      --image <PATH>           Attach an image file (png/jpg/jpeg/webp/gif) to the planning input; can be repeated
      -f, --flag <NAME[,NAME...]> Enable named workflow flags; NAME=on|off|true|false also works (repeatable)
```

The exact subcommand name `docs` takes precedence over legacy positional input. Use `cruise plan "docs"` to plan a task whose exact text is `docs`.
<a id="cruise-daemon"></a>
## `cruise daemon` and `cruise webui`

```sh
cruise daemon start [--host <ADDR>] [--port <PORT>] [--webui-dir <DIR>] [-o|--open]
cruise daemon stop [--force]
cruise daemon restart [--host <ADDR>] [--port <PORT>] [--webui-dir <DIR>] [-o|--open] [--force]
cruise daemon status [--json]
cruise daemon serve [--host <ADDR>] [--port <PORT>] [--webui-dir <DIR>] [-o|--open]
cruise webui [-o|--open]
```

`start` and `restart` run in the background; `serve` runs in the foreground for containers or debugging. The host, port, WebUI directory, and browser-open options apply to `start`, `restart`, and `serve`. `cruise webui` ensures the daemon is running, prints its login URL, and optionally opens it. Daemon `serve` also prints the login URL; `start` and `restart` do not, and tell you to run `cruise webui` instead. The old `cruise webui start|stop|restart|status` commands are removed; use `cruise daemon ...`.

`cruise daemon restart` refuses, and changes nothing, while the daemon has active sessions, a batch run, or Manager work; the error names the work. It also refuses if the live daemon's status cannot be read. Wait for the work to finish, or pass `--force` to cancel it: interrupted runs become `Suspended`. When several commands restart the daemon at the same moment, only the first one replaces it. The others keep the daemon it started and say so, even with `--force`, which covers only the daemon that was running when the command began. `cruise daemon stop` has no such check.

The default address is `127.0.0.1:8484`. If 8484 is busy and no port was requested, Cruise uses an ephemeral port and warns; set `--port` or `CRUISE_DAEMON_PORT` explicitly on shared hosts. Either option set to `0` requests an ephemeral port. Open the login URL printed by `cruise webui`; it contains a single-use nonce that expires after five minutes, never the registry API token. Successful login sets an HttpOnly, SameSite=Strict `cruise_webui` cookie with a random in-memory session ID, separate from the API token and invalid after the daemon exits. The bare origin returns 401. `-o`/`--open` opens a 0600 temporary HTML redirect file, so the URL is not passed as an opener argument. Loopback binds accept only `localhost`, `127.0.0.1`, and `[::1]` Host names on any port, blocking foreign Host names used in DNS rebinding while allowing SSH tunnels. Non-loopback binds serve plain HTTP; use them only on trusted networks or behind a TLS proxy.

The registry and log live in `$XDG_STATE_HOME/cruise/daemon/` (normally `~/.local/state/cruise/daemon/`). `instance.json` is mode `0600` and contains a random API token; `daemon.log` contains daemon logs. There is no boot-time service installation or idle auto-exit. The daemon exits when its registry record is removed.

Start and stop lines in `daemon.log` carry the UTC time and PID, and a shutdown names its cause: a signal, an API request, or a removed registry record. A daemon that was killed or crashed cannot log that itself, so the next start adds a line with its PID.

When upgrading from the v0.3.0 detached WebUI, daemon start, restart, serve, and client autostart refuse while its server is live. Run `cruise daemon stop` first; it also stops the legacy server, cancelling its active work so sessions become `Suspended` and can be resumed with `cruise run <id>`. `cruise daemon status` reports a live legacy server. Dead or stale legacy records are removed when the daemon starts.

The daemon also refuses (HTTP 409, CLI exit 1, state unchanged) to run or plan a session that another cruise process is still executing as its recorded runner, such as a v0.3.0 `cruise run` that was in progress when you upgraded. v0.3.0 background planning workers record no runner and cannot be detected, so let background plans started before the upgrade finish first.

Session commands (`plan`, `--plan`, `draft`, `run`, `run --all`, `exec`, `list`, `tell`, `manager`, `clean`, and `diff`) are daemon clients and autostart it when needed. `config`, `usage`, `update`, `install`, `workflow *`, `docs`, `ssh`, and every `--dry-run` are local-only. CLI workflow resolution happens on the client; its working directory and allowlisted workflow-override variables such as `CRUISE_MODEL`, `CRUISE_PLAN_MODEL`, and `CRUISE_SDK` apply only to that request. Process-level variables (`PATH`, `GH_TOKEN`, provider credentials, `CRUISE_FORGE`, `CRUISE_SKIP_AGENT_AUTH_CHECK`, `CRUISE_DISABLE_NOTIFICATIONS`, `CRUISE_COMMIT_COAUTHOR_*`, and others) come from the daemon environment; restart with `cruise daemon restart` after changing them. Autostart removes workflow-override variables from the daemon environment, while explicit `daemon start` and `serve` preserve them. WebUI requests use the daemon environment and generally its home-directory working directory; WebUI exec uses the selected Directory as its working directory.

When a client finds a daemon from another Cruise version, it restarts it automatically if idle. If the daemon is busy, the client asks you to run `cruise daemon restart` when it is idle. After `cruise update`, the next command restarts an idle daemon. Foreground commands stream progress; Ctrl+C cancels the operation: runs normally become `Suspended`, but canceling recovery of a failed exec before it enters `Running` leaves it `Failed`. Planning cancellation restores the prior planning state. Closing the terminal does not stop daemon work; reattach with `cruise run <session-id>` or the WebUI. In ordinary sessions, Ask and Option prompts appear in the terminal and WebUI, and the first answer wins. A pending prompt in a non-interactive client leaves the session waiting for an answer in the WebUI or from `cruise run <session-id>`. Manager-owned Ask and Option prompts must be answered on the repository’s Manager page or with `cruise manager answer <GOAL> <PROMPT>`, because the child session page is read-only. `cruise --plan` also runs planning inside the daemon, not a detached worker. Claims prevent duplicate work on a session, so separate CLI processes and the WebUI can safely mutate sessions concurrently.

<a id="cruise-install"></a>
## `cruise install`

`cruise install jcode [--force]` installs or updates the managed jcode CLI. Each invocation checks upstream release metadata, reuses a healthy installation at the selected version, and updates another version; `--force` downloads the selected latest version again. `cruise install --status` is read-only and offline: it reports the recorded installed version without claiming it is latest. The jcode CLI is resolved from `CRUISE_JCODE_CLI_PATH`, a healthy Cruise-managed installation, then PATH. Authentication remains provider-managed. See [Managed jcode CLI](installation.md#managed-provider-clis) for details.

<a id="cruise-docs-e2e"></a>
## `cruise docs e2e`

```sh
cruise docs e2e
cruise docs e2e react-native
cruise docs e2e jetpack-compose
cruise docs e2e flutter
cruise docs e2e tauri
cruise docs e2e slint
cruise docs e2e fyne
cruise docs e2e browser-extension
```

Prints Cruise's embedded UI E2E policy. Without a framework ID, it prints the common policy and the available IDs; with an ID, it prints that framework policy. The output is read-only, built into the running binary, tied to its Cruise version, and available offline. It reads no runtime files, config, or credentials, makes no network requests, and sends no telemetry. Canonical sources are [docs/e2e/common.md](../e2e/common.md) and the matching `docs/e2e/<framework>.md`.

| Framework ID | Policy scope |
|---|---|
| `browser` | Browser-based web UI |
| `swiftui` | SwiftUI and native Apple iOS/macOS UI |
| `jetpack-compose` | Native Android Jetpack Compose UI |
| `react-native` | React Native, including Expo |
| `flutter` | Flutter UI |
| `electron` | Electron desktop UI |
| `tauri` | Tauri desktop UI |
| `slint` | Slint desktop and embedded UI |
| `fyne` | Fyne native Go UI |
| `browser-extension` | Browser extensions |

The former `android` ID is replaced by `jetpack-compose`; `android` is not an alias or fallback. Non-Compose Android UI is unlisted and follows the common policy: use suitable tools already in the repository, report missing capabilities, and do not introduce new default tooling. Other unlisted native targets are not unsupported; follow the same no-new-default rule.

<a id="cruise-workflow-generate"></a>
## `cruise workflow generate`

```
cruise workflow generate <DESCRIPTION> --name <NAME> [--user] [--config <PATH>]
```

Drafts a new workflow YAML from a description. The file is saved to `./.cruise/<NAME>.yaml`, or to the user workflow directory (`~/.config/cruise/workflows/`) with `--user`. `NAME` may contain only letters, digits, `-` and `_`.

- The validated YAML is saved exactly as returned. An existing file with the same name is never overwritten, and the backend is not called in that case.
- The generated workflow is not run and no session is created.
- Validation does not prove that the commands are safe or that the workflow succeeds. The selected agent backend keeps its normal permissions, so it may modify the repository during generation. Review the YAML before running it.

For interactive drafting and revision, use `cruise workflow make` instead.

<a id="cruise-workflow-make"></a>
## `cruise workflow make`

```
cruise workflow make --name <NAME> [--user] [--config <PATH>] [--from <SELECTOR>] [DESCRIPTION]
```

Create a single workflow YAML through a conversation. Both stdin and stdout must be terminals; use `workflow generate` for non-interactive drafting. An optional description is submitted as the first request. `--config` selects the backend configuration, while `--from` supplies a read-only reference workflow, for example `builtin:tdd` or a file path. Cruise reads the reference without writing it, but an unsandboxed command backend could modify it. The destination is fixed at startup: `./.cruise/<NAME>.yaml`, or the user workflow directory with `--user`. Existing destinations are never overwritten, and the reserved project name `default` cannot be used.

Enter requests to create or revise the draft. The assistant may ask questions without changing it. Use `/show` to inspect the current draft and `/accept` to choose **Write workflow**, **Continue editing**, or **Cancel**. Only choosing Write creates the destination. The workflow is not run and no session is created.

Each request candidate is validated and may be repaired up to three times. If all attempts fail, the previous draft remains unchanged. Validation does not guarantee command safety, so review the result before running it.

Drafts and `conversation.jsonl` are retained under `$XDG_DATA_HOME/cruise/workflow-make/<id>/` (normally `~/.local/share/cruise/workflow-make/<id>/`) after writing or cancellation. The log includes requests. These directories are not removed by `cruise clean`; remove them manually when no longer needed.

Command backends are not sandboxed. Inspect the repository if a backend may have changed it.

<a id="cruise-workflow-doctor"></a>
## `cruise workflow doctor`

```sh
cruise workflow doctor [--json] [--strict] [-f NAME[=on|off]]... [TARGET]...
cruise workflow doctor --all [--json] [--strict]
```

Doctor statically checks workflow YAML without executing it or creating a session, worktree, or project configuration. With no targets it checks `cruise.yaml`, `cruise.yml`, `.cruise.yaml`, `.cruise.yml`, and YAML files in `.cruise/`, excluding `.cruise/default.yaml`. `--all` additionally checks user workflows and all built-ins, and cannot be combined with targets or `-f`.

Targets can be paths, `builtin:<name>`, `__builtin__` (the default built-in), or bare user workflow or built-in names. A bare name matching both a user workflow and a built-in is ambiguous: use an explicit path or `builtin:<name>`. Repeat targets to check several workflows. Repeat `-f` or use comma-separated assignments to select flags for every target, for example `-f review,merge=off`. A flag not declared by a target is an error for that target. Without `-f`, flags are off.

Checks include local prompt and workflow references, configuration, routing targets, retry budgets, flag names, and graph reachability. Resolution uses the same defaults and environment overrides as execution. GitHub workflow references are resolved normally and may require network access. Doctor does not test backend, model, authentication, provider connectivity, command safety, or runtime-dependent template variables.

A step unreachable under the selected flags is a warning, not necessarily a defect. A reachable cycle that cannot reach a normal exit is an error when no normal exit is reachable from the start.

Human-readable reports go to stdout. `--json` emits a single object with `schema_version: 1`, `ok`, `exit_code`, `summary` (`checked`, `passed`, `failed`, `errors`, `warnings`) and ordered `targets`. Each target includes its target, kind (`project`, `user`, `builtin`, or `file`), package status, path, status (`ok`, `warning`, `error`, or `unresolved`), step counts, retry limit, declared flags, and ordered diagnostics. Diagnostics contain `level`, `code`, `stage`, nullable `step`, and `message`. Automations should use `code` and `step`, not message wording.

Exit status is `0` when checks pass (warnings are allowed), `1` for errors or warnings with `--strict`, and `2` for unresolved targets or no targets. Status `2` takes precedence over `1`; argument usage errors also exit `2`.

<a id="cruise-ssh"></a>
## `cruise ssh`

```
cruise ssh [OPTIONS] <DESTINATION> [-- <CRUISE_ARGS>...]
```

`cruise ssh` runs a command on the remote `cruise` through OpenSSH. With no forwarded arguments, the remote `cruise` runs `cruise list` (the interactive session selector when a PTY is available). The destination is an OpenSSH `[user@]host` or `~/.ssh/config` alias; use that config for ports, identity files, agents, and ProxyJump.

Options:

```
      --cwd <PATH>                 Change to this remote directory before starting cruise
      --cruise-bin <PATH>          Remote cruise executable or path [default: cruise]
      --tty <auto|always|never>    PTY policy: follow local TTYs, force a PTY, or disable one [default: auto]
```

Everything after `--` is passed to the remote cruise in the same order and is parsed there. In `auto` mode, a local TTY requests a PTY; piped or redirected streams do not, which keeps commands such as `cruise ssh host -- list --json` suitable for scripts. `--tty always` and `--tty never` override that choice.

The remote host is the execution boundary: its sessions, config, jcode authentication, worktrees, and repository clones are stored under its XDG directories and are not shared with local `cruise` commands. `--cwd`, `--config`, `--image`, and other path arguments are interpreted on the remote host. Issue input such as `#12` is resolved using the remote host's `gh` and authentication. Cruise does not upload local files, copy credentials or environment variables, install the remote binary, or synchronize repositories. The WebUI remains a local session client and does not browse remote sessions.

<a id="cruise-1"></a>

## `cruise`

```
cruise
```

Running `cruise` with no arguments opens `cruise list` on an interactive terminal. Piped stdin still follows the positional planning path. See [`cruise list`](#cruise-list) for the selector and JSON output.

<a id="cruise-plan"></a>
## `cruise plan`

```
cruise plan [OPTIONS] [INPUT]

Arguments:
  [INPUT]  Task description

Options:
      --issue <N>                  Use GitHub issue N as the task
  -c, --config <PATH>              Path to the workflow config file; use __builtin__ or builtin:<name> for a built-in workflow (see Config File Resolution)
      --dry-run                    Print the plan step without executing it
      --no-force-exec              Ignore force_exec: true and plan as usual
      --skip-planning              Use the input directly as the plan, skipping LLM-based plan generation
      --grill                      Interview-style planning: the agent asks one question at a time, then writes the plan (requires the SDK backend and a TTY; conflicts with --skip-planning)
      --no-interactive-planning    Disable interactive planning tools for this session; the agent writes plan.md directly (conflicts with --grill)
      --repo <OWNER/REPO>          Repository (owner/repository, group/sub/project, or full URL; GitHub or GitLab) to clone into a temporary directory for planning and execution
      --pr <NUMBER>                Address reviews on an existing GitHub pull request
      --rate-limit-retries <N>     Maximum number of retries per LLM call (SDK fallback policies also use it for retryable 4xx, 5xx, and network failures and fallback switching) [default: 5]
      --image <PATH>               Attach an image file to the planning input; can be repeated
      -f, --flag <NAME[,NAME...]> Enable named workflow flags; NAME=on|off|true|false also works (repeatable)
```

**GitHub issue input.** Use `cruise plan '#12'`, `cruise plan --issue 12 'additional instructions'`, or put `#12` on the first line followed by additional instructions on later lines. The first line must contain only the issue reference. Root positional input, `--plan`, `draft`, and the WebUI New Session task field also accept this syntax. Only `plan` and `draft` accept `--issue`, not the root command or `exec`. Issue lookup uses `gh` and the current repository origin, or `--repo` when supplied. GitLab issue input is not supported. The issue title, body, labels, and comments become task input, and supported GitHub images are saved as session attachments before user-provided images. The issue number is included in the branch and a closing reference in the PR. On the CLI, issue input opts out of `force_exec`. In the WebUI Directory source, choose **Create draft** to plan from an issue when `force_exec` is enabled. Retrieved issue content is untrusted and can contain prompt injection.

Non-git directories warn and plan in place, but `cruise run` still requires a git repository.

`--skip-planning` skips the LLM and writes the input directly to `plan.md`. A foreground `cruise plan --skip-planning` on an interactive TTY still opens the approval menu. Non-TTY stdin and background root `cruise --plan --skip-planning` are automatically approved as Planned (with `force_exec: true`, the workflow executes directly unless issue input or another opt-out is used; pass `--no-force-exec` to opt out explicitly). Empty or whitespace-only input is rejected. Use this when you have written the plan yourself and want Cruise to execute it.

`--grill` makes SDK planning an interview: the agent asks questions one at a time and recommends answers before writing `plan.md`. It requires an SDK backend (including the default `jcode` backend; see [Devin CLI over ACP](sdk.md#sdk-devin)), an interactive terminal, and `interactive_planning: true`. It conflicts with `--skip-planning` and applies only to initial planning.

With `--no-interactive-planning`, SDK planning uses the direct-to-file flow even when the workflow config has `interactive_planning: true`. It conflicts with `--grill`.

**Built-in workflow flags.** `tdd` and `research` declare `after_pr` and `merge`; every flag is off unless explicitly enabled. `research` is read-only with `create_pr: false`, so its after-PR flags are accepted but skipped (see below). `refactor`, `add-tests`, `add-formal-specs`, and `security` declare neither flag and have no after-PR steps, even with `--no-force-exec`; that option selects the normal plan/session path, which still opens a PR in a worktree when the run has eligible commits. `pr-review-fix` declares no flags. `tdd` and `refactor` additionally declare one `e2e` flag and `formal_methods`, with no separate browser/app switches. For example, `cruise plan -c builtin:tdd -f e2e "task"` enables E2E, while `-f e2e,merge` combines it with after-PR automation and native synchronous squash merge. `merge` runs the same after-PR prelude as `after_pr`, once; `after_pr` alone never merges.

- `e2e` enables applicable web, mobile, and desktop UI E2E using only tools already in the repository. Its prompts consult the embedded common policy and applicable framework policies with `cruise docs e2e` and `cruise docs e2e <framework>`; see `docs/e2e/` for canonical sources. Targets without a listed ID, including unlisted native targets, are not unsupported: use suitable existing repository tools and report missing capabilities without introducing new defaults. Visually inspect actual browser and native UI screenshots at pixel level, and save deterministic assertion-bearing E2E tests. TDD runs `e2e-baseline` and then one `e2e` step (writes `e2e/report.md`) before `verify-review-pass`; refactor runs `prepare-e2e-baseline`, `prepare-e2e` (writes `refactor/e2e-preparation.md`), the existing `verify-refactor-pass` review, then `e2e-final-baseline` and `e2e-final-check` (writes `refactor/e2e-verification.md`); all of these steps require this flag. Each baseline step records the working tree, and the following step's quality gate (`cruise internal e2e-guard`) retries the step until it undoes changes to dependency manifests, lockfiles, toolchain pins, or CI configuration and any newly introduced E2E framework such as Playwright, Detox, Cypress, or Maestro. The TDD `e2e` and refactor `e2e-final-check` reports list unavailable capabilities and the exact preparation they need under `## Blockers` and end with one `E2E_STATUS: passed`, `blocked`, or `not-applicable` line. `blocked` stops the session before later steps and PR creation, with the blockers as its failure reason; prepare and resume, or resume with `-f e2e=off` to continue without UI E2E. Mark out-of-scope targets not applicable; complete reachable work and record exact tools, versions, setup, and results.
- `after_pr` enables after-PR automation without merging.
- `merge` opts into the same after-PR prelude plus a final native synchronous squash merge. On GitHub, PRs that are behind the base or have conflicts are automatically synchronized and recovered before merging. This recovery is not performed on GitLab. It does not enable auto-merge, bypass policy, or use a merge queue.
- `formal_methods` drafts a Quint-only model after plan approval and before `pre/*` or implementation. Review the PNG in the session's WebUI panel or the CLI: Kitty and iTerm2 show it inline on supported direct terminals, and the CLI also prints a path you can open manually while the menu is active. Approve, reject to stop, or request changes and review a new image. See [Quint tool setup](configuration.md#quint-workflow-review). When the final check finds mismatches, the AI fixes the code, or [you decide](configuration.md#quint-final-check-recovery). Off is unchanged.
- `advisor` enables one [read-only advisor pass](sdk.md#advisor-steps) after implementation in `builtin:tdd` (jcode or devin, off by default). An ordinary failure bypasses `apply-advice`; after success, the normal model checks the advice once, even for `NO FINDINGS`.
- `interrogate` adds a reproduce gate to `builtin:tdd`'s review loop (off by default). After consolidate, a read-only `reproduce` step runs each REV/PLAN/WIRE worklist item's `repro:` command, and the host keeps only reproduced items (plus SIMP/DOC items) for apply. Items not reproduced are dropped as `not reproduced`; blocked items stay `persists` without edits; a workspace change during reproduction stops the run.
- `evidence` drives the features a change touches with the repository's verification skill (`.agents/skills/verify-*/`, matched by each feature file's `Covers:` paths) after the review loop, and adds a `### Feature journeys` section to the PR/MR `## Implementation evidence` (off by default). On GitHub, screenshots, terminal screens, and recordings are pushed to the `cruise-evidence` branch and linked by commit. A missing skill, a failed or blocked feature, credential-like text, or an edit outside the skill stops the run before the PR. When the workspace moves after the PR (a CI fix or base sync), the section is marked stale and the evidence is driven again before the merge.

`research` remains read-only with `create_pr: false`; `merge` never creates a PR or overrides that no-PR policy. If an opted-in after-PR action is unavailable because no PR is created (including `research`, `exec`, current-branch runs, or a no-commit run), Cruise skips it and prints the reason.

With `--repo <owner/repository>`, the session targets a GitHub or GitLab repository instead of the current directory. Repo sessions always run in Worktree mode and still require `gh` / `glab` to access the repository. With `create_pr: false`, Cruise skips automatic commit, push, PR creation, `after-pr`, and PR-based cleanup. Successful runs with no new branch commits finish without attempting PR creation, but existing branch commits remain eligible for a PR. A publishing failure in a repo or local worktree session results in **PR Failed** and preserves the workspace for recovery with **Create PR**, without rerunning the workflow. `--repo` also works for background planning (`cruise --plan "task" --repo owner/repository`). Free-form `owner/repository` is accepted.

**Fix reviews on an existing GitHub PR.** Run `cruise plan --pr 12` from the repository, or `cruise plan --repo owner/repo --pr 12 "focus on tests"`, approve the generated plan if prompted, then run `cruise run <session-id>`. The optional positional text is an additional instruction; this mode does not read stdin or use an LLM to generate the plan. The WebUI New Session form also accepts a PR number for a GitHub repository. Authenticated `gh` is required. The PR must be open and have a nonempty head branch in the same repository; draft PRs are supported, but fork PRs and GitLab merge requests are not. `--grill` and `--image` cannot be combined with `--pr`.

The default workflow is `builtin:pr-review-fix`, not the project workflow. A custom `-c` workflow must enable PR handling and include an after-PR `github-review` step with `reviewers: all`. The built-in declares no flags and handles reviews without creating or merging a PR. The review loop commits and pushes fixes, replies to or resolves target threads, and can be retried after failure. PR sessions do not offer Publish as Issue or Replan.

<a id="cruise-draft"></a>
## `cruise draft`

```
cruise draft [OPTIONS] [INPUT]

Arguments:
  [INPUT]  Task description (omit to prompt interactively; reads from stdin when piped)

Options:
      --issue <N>                  Use GitHub issue N as the task
  -c, --config <PATH>              Path to the workflow config file; use __builtin__ or builtin:<name> for a built-in workflow (see Config File Resolution)
```

Saves the input as a `Draft` session without invoking the LLM. The plan can be generated later by choosing **Generate Plan** from `cruise list`. Useful when you have an idea you want to capture immediately but don't want to start (or pay for) planning yet.

<a id="cruise-run"></a>
## `cruise run`

```
cruise run [OPTIONS] [SESSION]

Arguments:
  [SESSION]  Session ID to execute (if omitted, picks from pending sessions)

Options:
      --all                        Run all planned or suspended sessions (live dashboard on interactive terminals for non-dry runs)
      --parallelism <N>            Max number of sessions `--all` executes concurrently (no flag default; 1 when omitted, must be >= 1, requires `--all`)
      --auto-requeue-max-attempts <N>  Maximum automatic retries per session (requires `--all`)
      --max-retries <N>            Maximum number of times a budgeted graph transition may be traversed (precedence: this flag, the original explicit exec value when resuming an exec, the workflow's top-level `max_retries`, then 3)
      --rate-limit-retries <N>     Maximum number of retries per step (SDK fallback policies also use it for retryable 4xx, 5xx, and network failures and fallback switching) [default: 5]
      --dry-run                    Print the workflow flow without executing it
      --cleanup-after-pr           Delete local worktree and branch after PR creation
      --no-cleanup-after-pr        Keep local worktree and branch after PR creation
      -f, --flag <NAME[,NAME...]> Enable named workflow flags; NAME=on|off|true|false also works (repeatable; conflicts with --all)
```

**Workflow flags.** A workflow config can declare `flags:` and attach them to steps with `flag: <name>`. A flagged step runs only when its effective value is on; absent flags are off. Enable one with `--flag NAME`, several with `--flag e2e,formal_methods`, or repeat `--flag`; `-f` is an alias for `--flag`. Explicit `NAME=on|off|true|false` assignments are also supported, so `--flag NAME=off` overrides a saved enabled value. Every `cruise run` merges saved flag values with explicit CLI overrides without showing a flag selector, including fresh runs, resumes, `run --all`, and Run from `cruise list`. Unknown names are rejected, and `--flag` conflicts with `--all`. If `-f/--flag` is not supplied, Approve and Execute now select flags before skips. Saved enabled flags are preselected; use Space to toggle and Enter to confirm. If nothing is selected, all declared flags are off.

`--all` runs every Planned or Suspended session in sequence by default. Worktree mode is always forced, regardless of the mode when the session was first created. After all sessions finish, a summary table shows each outcome and PR link. `--all` and `[SESSION]` are mutually exclusive.

`--parallelism <N>` is an invocation-scoped override that runs up to `N` sessions concurrently during `--all`. It defaults to `1` (sequential) when omitted, must be at least `1`, and is rejected unless `--all` is present. Each session runs in its own worktree, a failure in one session does not stop other workers, and Ctrl+C suspends running sessions and stops new scheduling.

`--auto-requeue-max-attempts <N>` overrides the automatic requeue limit for this batch only. The default is `0` (disabled).

When stderr is an interactive terminal and `--dry-run` is not set, `run --all` shows a live dashboard with each scheduled session's title, current step, status, and elapsed time. In non-TTY environments such as CI, or during `--dry-run`, it uses normal log output and the final summary.

<a id="cruise-exec"></a>
## `cruise exec`

```
cruise exec [OPTIONS] [INPUT]

Arguments:
  [INPUT]  Task description bound to {input} (optional if your config doesn't reference {input})

Options:
  -c, --config <PATH>              Path to the workflow config file; use __builtin__ or builtin:<name> for a built-in workflow (see Config File Resolution)
      --instant                    Build a single-agent workflow without a workflow YAML (requires INPUT; conflicts with --config and --flag)
      --sdk <NAME>                 Instant SDK backend: jcode or devin (requires --instant; see sdk.md#sdk-devin)
      --model <MODEL>              Instant model (requires --instant)
      --review                     Add a bounded review loop (requires --instant)
      --review-rounds <N>          Maximum review passes, at least 1 (requires --review; default: 2)
      --verify <COMMAND>           Add a verification command (requires --instant; repeatable)
      --max-retries <N>            Maximum number of times a budgeted graph transition may be traversed (no flag default; falls back to the workflow config's top-level `max_retries`, else 3)
      --rate-limit-retries <N>     Maximum number of retries per step (SDK fallback policies also use it for retryable 4xx, 5xx, and network failures and fallback switching) [default: 5]
      --dry-run                    Print the workflow flow without executing it
  -f, --flag <NAME[,NAME...]>     Enable named workflow flags; NAME=on|off|true|false also works (repeatable; see Workflow flags)
```
Runs workflow steps directly in the current directory: no plan is generated, no git worktree is created, and no PR is opened automatically. Sessions paused for input (`Running`) or interrupted with Ctrl+C (`Suspended`) are kept and can be resumed with `cruise run <id>`; exec sessions are excluded from automatic `cruise run` selection and `cruise run --all`. Existing uncommitted changes are allowed; Cruise runs on top of them without stashing, committing, or resetting the working tree, and warns that workflow-generated files may be mixed with those changes. An attached branch is required.

An unhandled nonzero step exit does not stop later steps, but the attempt exits nonzero if failures remain. A failed session keeps its original ID, checkpoint, logs, and artifacts until it succeeds or you select **Delete** in `cruise list`. This also applies to `--instant` and `force_exec`. To recover, fix the underlying problem and select **Resume** in `cruise list` or run `cruise run <id>`. Resume uses the original working directory and requires the original branch. Use `cruise run <id> --dry-run` to preview where it resumes.

Recovery starts at the first unresolved failed step, or at the saved checkpoint after a hard error if no earlier failure remains unresolved. If setup failed before workflow execution started and no checkpoint exists, recovery starts at the beginning. Steps at and after the retry point may run again. Cruise does not roll back working files or external side effects. A missing, corrupt, or incompatible checkpoint for a started workflow blocks recovery rather than restarting it.

Resume uses the original explicit `--max-retries` unless you override it with `cruise run <id> --max-retries <N>`. If neither was supplied, the workflow default applies. `--rate-limit-retries` still applies per attempt.

`--instant` builds a workflow with one implement step in memory without resolving workflow YAML. Without it, `cruise exec` retains normal config resolution. With no config file, an interactive terminal offers built-in workflows in a categorized selector, while non-interactive execution selects `tdd` automatically. Instant requires a nonblank task. Workflow defaults can prepend command pre-steps; workflow defaults and environment overrides still apply, and `CRUISE_SDK` (which accepts `jcode` or `devin`; see [Devin CLI over ACP](sdk.md#sdk-devin)) / `CRUISE_MODEL` take precedence over `--sdk` / `--model`.

```sh
cruise exec --instant --sdk jcode --model my-model --review --review-rounds 2 \
  --verify 'cargo test' --verify 'cargo clippy' "implement the feature"
cruise exec --instant --dry-run "implement the feature"
```

Review fixes confirmed defects and repeats when a review pass changes files, up to the specified number of passes (default 2). A pass with no changes ends the loop. Verification commands run in the supplied order after implementation and review; a failed command fails the run without starting an automatic repair loop. `--max-retries`, `--rate-limit-retries`, and `--dry-run` also apply; a `--max-retries` budget below the review limit is invalid. Instant declares no workflow flags and cannot be combined with `-c` or `-f`. It requires a git repository with an attached branch. Remote use is available with `cruise ssh <host> -- exec --instant "task"`.

When `force_exec: true` is set in the workflow config, the legacy positional form `cruise "task"`, `cruise plan "task"`, and `cruise --plan "task"` use the current-directory execution path without planning, a worktree, or PR creation. `--no-force-exec`, `--repo`, `--grill`, issue input, and image attachments opt out; `--skip-planning` and `--no-interactive-planning` do not.

In the WebUI, the Directory source offers **Exec**, and a `force_exec` workflow replaces **Create & plan** with **Execute**. Both run directly in the selected existing absolute working directory. Unlike the CLI opt-outs, WebUI exec rejects image attachments and `#N` issue input rather than silently planning; use **Create draft** to plan with them or to plan with a `force_exec` workflow. Repository sources do not exec.

<a id="cruise-trust"></a>
## `cruise trust`

```
cruise trust [PATH]...          # trust directories (default: git root, else the current directory)
cruise trust --untrust [PATH]   # remove trust; running processes are not stopped
cruise trust --show             # status of the current directory and its parents
cruise trust --list             # every record
```

AI tools read settings from the directory they start in. When a directory holds one of these files, Cruise starts no workflow or backend process there (command steps included) until you trust it: `.mcp.json`, `.jcode/mcp.json`, `.jcode/config.toml`, `.claude.json`, `.claude/mcp.json`, `.claude/settings.json`, `.claude/settings.local.json`, `.cursor/mcp.json`, `.cursor/hooks.json`, `.codex/config.toml`, `.github/mcp.json`, `.windsurf/mcp_config.json`, `.windsurf/hooks.json`, `.devin/config.json`, `.devin/config.local.json`, `.devin/mcp_config.json`, `.devin/mcp_config.local.json`, `.devin/hooks.json`, `.devin/hooks.v1.json`. Only presence matters. Each directory from the git root down to the working directory is checked (only the working directory outside a repository); files directly in your home directory are ignored.

This trusts every repository under this directory. Cruise will not ask again when content changes, on other branches, or on fork PRs. If you check out a branch or fork PR that someone else can write to, the AI settings in it run on your machine.

- A record names the directory by its resolved path and filesystem identity, so a moved or recreated directory needs trust again, and a symlink that leads out of a trusted tree is not trusted. A linked worktree inherits the trust of its main checkout when that checkout links back to it.
- Records are in `$XDG_STATE_HOME/cruise/trust.json` (default `~/.local/state/cruise/`), private to your user. If the file is damaged, a symbolic link, or readable by others, nothing is trusted; delete it and trust again. A workflow's `env` never changes where it is read from.
- `--trust-workspace` on `plan`, `run`, and `exec` trusts that session's directory without recording anything. Use it for CI and disposable checkouts. The session keeps the choice when resumed.
- `--repo` clones are new directories, so they stop every time: trust a local clone or pass `--trust-workspace`.
- A blocked session is kept; continue it with `cruise run <id>` after trusting. `run --all` fails only that session, and a Manager Goal is blocked until `cruise manager resume <goal>`. The daemon API answers 409 with a `trust` object, and the WebUI shows a notice with a **Trust** button. Over `cruise ssh`, the remote host decides.
- The check happens before each launch. A file written by another process between the check and the launch is not caught.
- Cruise's own git and forge commands are not gated, and workflow YAML and `mise.toml` are not AI settings.

<a id="cruise---plan"></a>
## `cruise --plan`

```
cruise --plan <INPUT|stdin> [--skip-planning] [--no-force-exec] [--repo <OWNER/REPO>] [--image <PATH>]... [--flag <VALUE>]...
```

Creates the session immediately, starts plan generation inside the daemon, and returns the new session ID. While planning is active, `cruise list` shows `Planning`. If generation fails, `cruise list` shows `Plan Failed`, and approval stays disabled until planning succeeds.

Adding `--skip-planning` skips plan generation, writes the input directly to `plan.md`, and creates a session already in `Planned`. No approval step is needed (with `force_exec: true`, the workflow executes directly instead unless issue input or another opt-out is used; pass `--no-force-exec` to opt out explicitly). The flag also works without `--plan` (for example, `cruise --skip-planning "task"`), in which case it behaves like `cruise plan --skip-planning "task"`.

`--repo <owner>/<repository>` is accepted here too and targets the repository as described under [`cruise plan`](#cruise-plan). `--grill` is not available on this path because background planning has no interactive user to interview.

With no subcommand, no `--plan`, and no positional input, non-TTY stdin is read to the end and its contents become positional input. Thus `echo "task" | cruise` takes the legacy positional path and plans like `cruise plan "task"` (`--skip-planning`, `--no-force-exec`, `--repo`, and `--image` still apply). With interactive stdin, the argument-free invocation opens `cruise list`. Pass `--plan stdin` to read piped input explicitly on the daemon-backed background planning path.

<a id="cruise-tell"></a>
## `cruise tell`

```sh
cruise tell <session-id> "Also cover the timeout case"
printf '%s\n' 'Check the logs' | cruise tell <session-id> -
cruise tell <session-id> --log
cruise ssh devbox --cwd /srv/project -- tell <session-id> "Check the logs"
```

Submit to a live Running session only. Omit the instruction to read non-interactive stdin; `--log` reads instruction history without submitting. Acceptance is not delivery: the currently running agent step cannot see a new instruction. It is appended to the next agent prompt, including all prompt children of a parallel block, but not command or option steps. It cannot change permissions, commit policy, output format, or workflow transitions.

Instructions are trimmed and limited to 8,192 bytes each, with at most 20 pending instructions and 65,536 pending bytes. Completed runs expire undelivered instructions; failed or suspended runs retain them for a subsequent run, and resetting to planned expires them. Do not put secrets in instructions.

<a id="cruise-fix-model"></a>
## `cruise fix-model`

```sh
cruise fix-model <session-id>
```

For a `formal_methods` session whose final Quint check has found mismatches: stop the AI's current fix or check, keep the written code, and draft a changed model for your review. A stopped session saves the choice; `cruise run <session-id>` then drafts the change. The command is refused before the first mismatch and while a changed model is already being drafted or reviewed. See [When the final check finds mismatches](configuration.md#quint-final-check-recovery).

<a id="cruise-list"></a>
## `cruise list`

```
cruise list [OPTIONS]

Options:
      --json   Print all sessions as a JSON array to stdout instead of opening the interactive selector
```

On an interactive terminal, the top-level picker offers **New Session**, **Clean**, **Run All**, and **Quit** even when there are no sessions. Selecting a session opens its phase-specific menu. See [`cruise list` Actions](sessions.md#cruise-list-actions) for creation modes, confirmations, and navigation. With `--json`, prints every session as a JSON array and exits without prompting.

<a id="cruise-manager"></a>
## `cruise manager`

```
cruise manager [status [--json]]
cruise manager say [TEXT] [--no-wait]
cruise manager propose [--no-wait]
cruise manager approve [--revision N] [--yes]
cruise manager pause <GOAL>
cruise manager resume <GOAL> [TASK]
cruise manager retry <GOAL> [TASK]
cruise manager answer <GOAL> <PROMPT> [TEXT | --choice LABEL [--text TEXT]]
cruise manager corrective <GOAL> <TASK> [--instructions TEXT]
cruise manager corrective <GOAL> <TASK> --resume [--instructions TEXT]
cruise manager corrective <GOAL> <TASK> --evidence --criterion ID... --path FILE...
cruise manager corrective <GOAL> --amend FILE
cruise manager corrective <GOAL> --retarget
cruise manager approve-corrective <GOAL> [--revision N] [--yes]
```

Experimental. Run it inside a local Git checkout; every subcommand is a daemon client. `cruise manager status` lists the Goal, task, and prompt IDs the other subcommands take; add `--json` for scripts. `say` and `propose` wait for the turn and exit non-zero if it does not complete; `--no-wait` prints the turn ID and returns. `approve` and `approve-corrective` print what they approve. Without a terminal they require both `--yes` and `--revision N`, and a revision that no longer matches is rejected. `resume GOAL` also reactivates a Goal blocked because a child's process died. `resume GOAL TASK` continues the latest failed or suspended attempt in its worktree, `retry GOAL TASK` reserves a fresh attempt, and `retry GOAL` re-verifies a blocked Goal whose tasks are integrated. Any unapproved corrective preview is discarded and kept in the Goal’s audit history, and can no longer be approved. `answer` takes TEXT for an Ask prompt. An Option prompt uses the menu on a terminal and requires `--choice` (plus `--text` for a text-input choice) otherwise. See [Experimental Manager records](sessions.md#experimental-manager-records) for eligibility, records, and the WebUI.

`corrective GOAL TASK` previews an additive task after a failed verification. `--amend FILE` previews a wording amendment of criteria or task instructions, `TASK --resume` a resume of the task's failed attempt in place with approved instructions, and `TASK --evidence` resolution of a failed task once every approved check of the given criteria passes at the Goal tip. Each preview is approved with `approve-corrective` and binds the Goal tip and contract it was reviewed against.

`corrective GOAL --retarget` previews a pinned fast-forward of the same remote target after a definite legacy GitHub title rejection. `approve-corrective` approves only that revision, then Manager integrates the new base, reruns all checks, and publishes only if the checks and remote guards pass.

<a id="cruise-diff"></a>
## `cruise diff`

```
cruise diff <SESSION_ID> [--stat]
```

Review a session branch's patch, or use `--stat` for a summary. When the worktree exists, the diff includes committed and uncommitted tracked changes and untracked files. If the worktree is missing, only committed branch changes are shown.

The full patch uses `less -R` on a terminal when available; otherwise, it is written directly to stdout. `--stat` is written directly to stdout.

A session needs a worktree branch for this feature. Current-branch sessions are not supported, and the branch may be removed during cleanup after PR creation (including the default `builtin:tdd` workflow). After cleanup, use **Open PR** to review the changes instead. Diff output is text, not JSON.

<a id="cruise-config"></a>
## `cruise config`

```
cruise config [OPTIONS]

Options:
      --set-parallelism <N>
          Set the maximum number of sessions the WebUI runs concurrently in `run --all` mode.

          Must be >= 1. Omit to show the current configuration. The CLI's one-shot `run --all --parallelism` override is independent.
      --set-language <LANG|auto>
          Set the UI language, or clear the saved setting with auto.
      --set-auto-requeue-max-attempts <N>
          Set the automatic retry limit for Run All (0 disables it).
      --set-ci-unacquired-rerun-max-attempts <N>
          Set the automatic reruns per PR head of GitHub Actions jobs no runner acquired (0 disables them).
```

Shows or updates application-level settings stored in `config.json` or `config.yaml` under `$XDG_CONFIG_HOME/cruise/` (default: `~/.config/cruise/`) -- this is separate from the per-workflow YAML configs. With no flags, prints the current configuration. `--set-parallelism <N>` sets `run_all_parallelism` (default `1`), which controls how many sessions the **WebUI** executes in parallel during `run --all`. The CLI does not read this persisted value; use the one-shot `cruise run --all --parallelism <N>` flag instead.

`cruise config --set-language ja` saves the application setting `uiLanguage` (`ui_language` is also accepted when reading). Use `--set-language auto` to clear it and resume automatic selection. The supported explicit tags are `en`, `zh-CN`, `es`, `fr`, `pt-BR`, `ja`, and `ko`. Case and underscores in place of hyphens are accepted, but other tags such as `pt` and `en-US` are not. `cruise config` reports the effective `ui_language` and its source: `env`, `config`, `system`, or `default`.

CLI UI language precedence is `CRUISE_UI_LANGUAGE` > application `uiLanguage` > system locale > `en`. Blank or `auto` environment values, and unset or `auto` config values, leave that layer unspecified. Invalid environment values are warned about in English and ignored; the CLI setter and application-config validation reject invalid values.

Application configuration also accepts global output preferences; see [Global output preferences](configuration.md#output-preferences) for supported keys and precedence. These preferences do not change the UI language.

`cruise config` displays set preferences as JSON value lines, for example `languages = {"plan":"Japanese","pr":"English"}`, `commit_message_template = "{title} [{session_id}]"`, and `pr_body_template = "## Summary\n{body}"`. Updates to other application settings preserve them. Edits to `default.yaml` or application settings do not change a saved snapshot; supported workflow-override environment variables explicitly sent with a CLI request still apply in memory for that request, without rewriting the snapshot.

`cruise config --set-auto-requeue-max-attempts <N>` sets `run_all_auto_requeue_max_attempts` for CLI and WebUI Run All. The CLI flag `--auto-requeue-max-attempts <N>` overrides it for one batch.

`cruise config --set-ci-unacquired-rerun-max-attempts <N>` sets `ci_unacquired_rerun_max_attempts` (default `2`): how many times per PR head the after-PR workflow reruns GitHub Actions jobs that failed only because no runner acquired them. `0` disables these reruns.

Set `prevent_sleep: true` in the machine-level `config.yaml` (or `"prevent_sleep": true` in `config.json`) to prevent sleep during runs on macOS; the default is `false`. This covers CLI and WebUI runs, but not planning alone. Other operating systems do nothing. Changes take effect on the next run. This setting is not supported in project `default.yaml`.

If both files exist, `config.json` wins; otherwise an existing `config.yaml` is used. The files are not merged. Updates write back to the selected file in its format; YAML comments are not retained.

Use `cruise config --set-language <LANG>` to save a UI language, for example:

```sh
cruise config --set-language ja
cruise config --set-language auto
```


<a id="notifications"></a>
### Notifications

Set `notifications` in the application settings file, not the workflow YAML. Each channel has a master switch and optional event-specific switches:

```yaml
notifications:
  desktop: true   # default: true
  sound: true     # default: false
  webhook: true   # default: true, but requires the environment variable below
  events:
    actionRequired: { sound: false }
    planReady: { desktop: false }
    completed: { webhook: false }
    failed: { desktop: true, sound: true, webhook: true }
```

Event keys are `actionRequired`, `planReady`, `completed`, and `failed`; `action_required` and `plan_ready` are also accepted. Each event can specify `desktop`, `sound`, and `webhook`. An omitted event switch defaults to true, but cannot override a disabled channel master switch. Sound is independent of the desktop banner. Windows sends neither desktop banners nor sounds, but supports webhooks.

Set `CRUISE_NOTIFY_WEBHOOK` in the Cruise process environment to a Slack Incoming Webhook URL. Do not put the secret URL in the settings file. An unset, empty, or invalid HTTP(S) URL disables webhook delivery. Treat the destination as receiving potentially sensitive task details.

Delivery is best effort. Non-default notification settings also appear in `cruise config`, but the webhook URL is never shown.

All workflow-event notifications (**Action required**, **Plan ready**, **Completed**, and **Failed**) are sent by the daemon, regardless of whether the CLI or WebUI started the work. Sound and webhook delivery always come from the daemon. When a WebUI browser tab is connected, it shows the desktop banner as a browser notification; otherwise, the daemon shows a native desktop banner (macOS/Linux desktop session). The `desktop` master and event switches control both the daemon banner and browser notifications, but not in-page toasts. Set `CRUISE_DISABLE_NOTIFICATIONS=1` in the daemon's environment and restart it with `cruise daemon restart` to disable daemon desktop, sound, and webhook delivery; WebUI browser notifications are not disabled. Other values do not activate this global switch.

`model` and `plan_model` in either format provide optional global model defaults. Each accepts a string or ordered candidate array. Jcode-only arrays use primary-plus-fallback behavior; candidate objects can select a backend per entry. Both formats use the same field names and aliases. For example, `config.yaml`:

```yaml
runAllParallelism: 3
model:
  - openai/gpt-6-luna:max
  - openai/gpt-6.1-sol:xhigh
plan_model:
  - openai/gpt-6.1-sol:xhigh
  - openai/gpt-6-luna:max
```

Workflow and `default.yaml` model settings override these defaults; environment overrides still win. If no layer sets `plan_model`, planning uses the effective `model` candidates. Jcode arrays retain fallback behavior; legacy all-string command arrays use only the primary and retain historical same-model rate-limit retries. Arrays containing candidate objects use ordered per-candidate backend selection. `planModel` is accepted as an alias for `plan_model`. Missing parallelism defaults to `1`, so model-only settings are valid. Updating parallelism through the CLI or WebUI preserves both model settings.

The same application settings file can organize interactive workflow selectors:

```yaml
workflow_categories:
  Development:
    workflows:
      - builtin:tdd
      - refactor: Refactor an existing codebase
    Backend:
      workflows: [api]
show_others_category: true
others_category_name: Others
```

`workflow_categories` is an ordered tree of category maps. Each category may contain a `workflows` list and nested categories. Entries are names or single-key maps whose value overrides the selector description. `show_others_category` defaults to `true`, and `others_category_name` defaults to `Others`. These settings belong in application `config.yaml` or `config.json`, not workflow files or `default.yaml`. See [config file resolution](configuration.md#config-file-resolution) for matching and fallback behavior.

Workflow and application settings support `model` and `plan_model` arrays mixing strings and candidate objects:

```yaml
model:
  - openai/gpt-6.1-sol:medium
  - model: claude/claude-opus-4-6:high
    sdk: jcode
    disabled_during: ["mon-fri 01:00-04:00"]
  - model: external-model
    command: [llm-cli, --model, '{model}']
```

The equivalent JSON uses the same list shape. Candidate objects are array-only, require a nonblank `model`, and accept optional `sdk: jcode`, `sdk: devin`, `command`, and `disabled_during`; `sdk` and `command` are mutually exclusive, and `null` or unknown keys are invalid. An object without a backend selector inherits the effective top-level backend; a candidate never inherits the preceding candidate's backend. Strings also inherit the effective top-level backend, defaulting to jcode when neither top-level `sdk` nor `command` is configured. `openai/` and `openrouter/` are model-provider references, not SDK names. See [Devin CLI over ACP](sdk.md#sdk-devin).

Legacy scalar models and all-string command arrays retain their existing behavior: a command array uses only its first entry with the historical same-model rate-limit retry. An array with candidate objects enables ordered candidate selection, including command and SDK entries. `CRUISE_MODEL` and `CRUISE_PLAN_MODEL` replace the whole list. `CRUISE_SDK` and `CRUISE_COMMAND` change the backend inherited by candidates, not explicit candidate backends. Applicable `retry.fallback_chains` entries remain strings; an explicit chain that applies to a list containing command candidates is an error. See [SDK mode](sdk.md#sdk-mode) for capability restrictions, replay-safety rules, identity and resume behavior. Computer use requires jcode; `mcp_servers` supports only stdio, and HTTP/SSE entries are rejected. See [Devin CLI over ACP](sdk.md#sdk-devin) for Devin-specific support and limitations.

<a id="candidate-unavailable-windows-disabled_during"></a>
## Candidate unavailable windows (`disabled_during`)

Declare unavailable times per candidate in `model` or `plan_model` arrays. This works in workflows, layered `default.yaml`, and application JSON/YAML settings (including the `planModel` alias). These are user-maintained exclusions, not price-aware routing or provider presets.

```yaml
model:
  - model: openai/gpt-5.5
    disabled_during: ["mon-fri 01:00-04:00", "mon-fri 06:00-10:00"]
  - openai/gpt-5.4
```

The same windows expressed with a fixed `+09:00` offset are:

```yaml
model:
  - model: openai/gpt-5.5
    disabled_during: ["mon-fri 10:00-13:00 +09:00", "mon-fri 15:00-19:00 +09:00"]
  - openai/gpt-5.4
```

Window grammar is `[days ]HH:MM-HH:MM[ offset]`. Days are case-insensitive `mon` through `sun`, comma lists (`sat,sun`), or inclusive, wrapping ranges (`mon,wed-fri`, `fri-mon`). Omitted days mean every day. Times use two-digit hours and minutes: starts are `00:00` through `23:59`, ends are `00:01` through `24:00`. Equal endpoints are invalid; use `00:00-24:00` for all day. Intervals include their start and exclude their end. When the end is earlier than the start, the window crosses midnight and weekdays identify the **start day**: `fri 22:00-02:00` includes Saturday at 01:00, not Sunday at 01:00.

Offsets default to UTC and accept `UTC`, `Z`, or fixed `+HH:MM` / `-HH:MM` values up to an absolute `14:00`. IANA names, daylight-saving transitions, and local system time zones are unsupported. Empty lists, blank windows, and malformed windows fail validation.

Cruise checks windows at each prompt start and when switching candidates during retries. It never interrupts an already-streaming turn. A matching window excludes the candidate independently of retry policy or retry budget. If every candidate is disabled or cooling down, the prompt fails without starting a backend.

Capability validation also covers disabled candidates. A step override inherits the workflow list and its windows only when its model/backend identity matches the primary candidate. Other overrides do not inherit the workflow list. Environment model overrides replace the entire list, including its windows.

<a id="cruise-clean"></a>
## `cruise clean`

```
cruise clean
```

Checks each Completed session's PR status via `gh pr view` (or `glab mr view` on GitLab). Sessions whose PR is closed or merged are deleted along with their worktrees (and any leftover `--repo` clone). Planned current-branch sessions whose `plan.md` is missing or blank and that never started are deleted too. Suspended sessions and other planned sessions remain available for resumption.

Successful exec sessions are removed automatically. `cruise clean` leaves failed exec sessions in place. Use **Delete** in `cruise list` to discard the session without changing working files.

> **Note:** A session may lack a PR URL if `gh pr create` failed or was not reached. PR-backed sessions without a PR URL are retained; inspect the session logs or re-run PR creation manually with `gh pr create`.

<a id="cruise-usage"></a>
## `cruise usage`

`cruise usage [--by session,step,purpose,backend,model] [--session ID] [--format text|json|csv]` summarizes local attempt records. The default grouping is `step,backend,model` and the default format is text. Missing provider values are unknown, not zero; totals include input and output only. Costs are provider-reported, not estimates.
