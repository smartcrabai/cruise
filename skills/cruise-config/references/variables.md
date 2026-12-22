# Variable reference

Variables can be referenced as `{name}` inside `prompt` (including content loaded by
`prompt_file`) / `command` / `env` / `plan` / `instruction` / `when.exists`.
Availability depends on the execution phase and step type. Referencing an undefined
variable is an error.

## Load-time workflow inputs

`{inputs.name}` is a separate config-load namespace, not a runtime variable.
Declare required names in the callee's top-level `inputs` and supply strings in
the call site's `with`. Scope is lexical: no implicit parent/sibling inheritance.
Forward explicitly with `with: {child_name: "{inputs.parent_name}"}`.

Binding applies to prompt text, loaded `prompt_file` contents, instruction,
command strings and array elements, env values, and nested `with` values,
including parallel prompt/command children. Paths, IDs, transitions, flag names,
and models are not parameterized. A prompt file is read relative to its declaring
source before its body is bound.

Inserted strings are not rescanned in the same binding pass. `{input}`, `{plan}`,
`{prev.*}`, `{pr.*}`, and `{file:...}` remain for normal runtime expansion.
Load-time binding preserves escapes: `{{inputs.x}}` is not an input lookup and
becomes literal `{inputs.x}` after one runtime pass. Ordinary `{{...}}` and `}}`
escapes are preserved too. Inputs provide neither secret storage nor automatic
shell quoting. See [steps.md](steps.md#workflow-call-inputs) for complete examples.

## Variable list

### Commit and PR template variables

These templates use a separate allowlist, not the runtime variables below:

| Template | Allowed variables |
|----------|-------------------|
| `commit_message_template` | `{title}`, `{issue}`, `{session_id}`, `{branch}` |
| `pr_body_template` | `{title}`, `{body}`, `{issue}`, `{session_id}`, `{branch}` |

`{title}` is the trimmed generated PR title, or the first non-empty trimmed line of the session input or title when it is empty. `{body}` is the trimmed generated PR body, or empty on generation failure. `{issue}` currently always expands to an empty string; `{session_id}` is the session ID and `{branch}` is the worktree branch name. `{plan}` is not allowed here and retains its normal meaning as a session plan file path. Unknown variables and malformed syntax are rejected at workflow load/compile time. Escape literal braces with `{{` and `}}`; substituted values are not rescanned. See [top-level.md](top-level.md#commit_message_template-and-pr_body_template).

### Runtime variables

| Variable | Description |
|----------|-------------|
| `{input}` | Initial input from the CLI argument or stdin; when empty, the first prompt step with an `instruction:` asks the user interactively and stores the entry here; for `--skip-planning` / input-as-plan sessions (`input_as_plan: true`) it resolves to the current `plan.md` content |
| `{prev.output}` | Previous prompt output (all assistant messages of the turn), or a parallel block's JSON results keyed by child name |
| `{prev.input}` | User text input from the previous option step |
| `{prev.stderr}` | Previous command/prompt stderr, or a parallel block's combined stderr and execution errors prefixed by child name |
| `{prev.success}` | Previous command success, or parallel block success (`"true"` / `"false"` string; skipped children count as successful) |
| `{plan}` | Absolute path of the session's plan file (set automatically by `cruise run` and `cruise exec`) |
| `{file:name}` | UTF-8 contents of a relative session artifact named `name`; prompt fields only, loaded immediately before execution |
| `{plan.language}` | Effective language used for built-in planning prompts (from `CRUISE_LANGUAGE_PLAN`, `languages.plan`, the legacy field, locale inference, or the default); available while resolving planning prompts only |
| `{pr.number}` | PR number, available after a PR has been created |
| `{pr.url}` | PR URL, available after a PR has been created |
| `{pr.language}` | Effective language used for PR title/body generation (from `CRUISE_LANGUAGE_PR`, `languages.pr`, the legacy field, locale inference, or the default) |
| `{cruise.bin}` | Path of the running Cruise executable, as one word for the step shell (single-quoted for `sh`; on Windows a path without spaces, using the 8.3 short name when needed). Built-in steps call `{cruise.bin} internal ...` so they never run a different `cruise` version found on `PATH`. Built-in session snapshots saved before this variable existed get the same treatment for their `cruise internal ...` commands when loaded; user-authored workflows are unchanged |

In a `github-review` step, `{pr.number}` is available in the prompt, and cruise appends the PR head commit OID and the unresolved review threads (JSON) to the prompt automatically.

## Parser behavior

The substitution is done by a hand-written parser, with Rust-`format!`-style brace escaping. Keep these behaviors in mind:

- Variable names are the characters between `{` and `}`.
- Literal braces are escaped like Rust's `format!`: `{{` → `{`, `}}` → `}`. E.g. `"{{input}}"` → the literal string `"{input}"` (not a lookup of `input`).
- An unclosed `{` is an error (`InvalidTemplateSyntax`), not emitted literally.
- A lone `}` (not part of `}}`) is also an error (`InvalidTemplateSyntax`).
- `{}` (empty variable name) is an error (`EmptyVariableReference`).
- Referencing an undefined variable returns `UndefinedVariable`.
- `{file:name}` reads from the session artifact directory, not the workspace. The name must be relative, must not contain `.` or `..`, and the file must be a regular UTF-8 file no larger than 1 MiB.
- File contents are inserted as literal text and are not recursively resolved. `{{file:name}}` is the existing escaped literal `{file:name}`.

## Availability

- `{plan}` is set automatically for every session-backed execution. `cruise run` points it at the session's `plan.md` absolute path; `cruise exec` points it at the same path, but the file is an empty `plan.md` placeholder written when the exec session is created, so `{plan}` resolves without a "No such file" error while carrying no plan content.
- `{file:name}` is available only while resolving a workflow prompt, including a prompt loaded from `prompt_file`. It is read from the same session's `artifacts/` directory at execution time, so a file may be absent when the YAML is loaded but present when a later prompt runs. Artifacts are deleted with their session. Successful exec sessions are removed automatically. Failed, paused, or interrupted exec sessions and suspended ordinary runs keep their artifacts for resume.
- `{plan.language}` is registered for planning-phase prompts, but normal workflow execution (`cruise run` / `cruise exec`) initializes only `{plan}` (plus runtime `{prev.*}` values), so references to `{plan.language}` in execution-step fields fail with `UndefinedVariable`.
- `{pr.number}` / `{pr.url}` are defined only after `gh pr create` (or `glab mr create` on GitLab) succeeds — effectively only inside `after-pr`.
- After a successful prompt step, `{prev.output}` and `{prev.stderr}` are set, `{prev.input}` is cleared, and `{prev.success}` is retained.
- After a completed command step, `{prev.stderr}` and `{prev.success}` are set, while `{prev.output}` and `{prev.input}` are cleared.
- After a parallel block joins, `{prev.output}` is a JSON object in child declaration order, `{prev.stderr}` combines named child errors, `{prev.success}` is the aggregate success flag, and `{prev.input}` is cleared. Each child receives a private copy of the variables from before the block; siblings cannot read each other's results. See [steps.md](steps.md#parallel-step) for the result fields and failure semantics.
- After a non-empty option step, `{prev.output}` is cleared, `{prev.input}` is updated only for a `text-input` choice (a selector leaves the previous value), and `{prev.stderr}` / `{prev.success}` are retained. Skipped steps and empty-option steps leave all `{prev.*}` unchanged.

## `{model}` is not a variable

`{model}` is a special placeholder resolved only inside the top-level `command` array. It cannot be used inside `prompt` / `prompt_file` / `instruction` / `command` step fields (see [top-level.md](top-level.md)). The same brace-escaping rules apply there: `{{model}}` is the literal string `{model}`, and any other unescaped `{name}` (as well as malformed brace syntax) is an error.
