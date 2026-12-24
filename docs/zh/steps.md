[English](../en/steps.md) | [日本語](../ja/steps.md) | [简体中文](../zh/steps.md) | [返回目录](README.md)

# 步骤参考

<a id="step-types"></a>
## 步骤类型

<a id="prompt-step-llm-call"></a>
### 提示步骤（LLM 调用）

提示步骤可以声明 `quality_gates`，在成功尝试结束并继续之前执行验证；参见[质量门](workflow-control.md#quality-gates-quality_gates)。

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
    output_file: initial-state.md # save the final response as a session artifact (optional)
    allow_commit: false           # default: guard this prompt from moving Git HEAD in this repository
    computer_use: true            # optional; jcode only; overrides top-level computer_use
    env:                          # environment variables for this step (optional)
      ANTHROPIC_MODEL: claude-opus-4-5
```

设置 `output_file` 后，Cruise 会将后端完成的响应保存在工作区之外、会话的 `artifacts/` 目录中。后续提示正文可以通过 `{file:initial-state.md}` 读取该文件。

`advisor: true` 将顶层提示步骤设为[只读顾问步骤](sdk.md#advisor-steps)，并要求设置 `output_file`。

`instruction` 是步骤运行前显示给用户的消息，不是系统提示。如果 `{input}` 为空，这条消息会作为多行输入提示，用户提交的文字将成为 `{input}`；否则只会显示消息，不会将其发送给 LLM。

默认情况下，提示步骤受提交保护。SDK 提示还会应用[工具限制](sdk.md#tool-restrictions)中描述的隐式 Git shell 拒绝规则；`allow_commit: true` 会移除这些拒绝规则和提交保护，但不会移除显式的 `disallowed_tools`，也不会授予更广泛的权限。只有提示确实需要创建提交或以其他方式移动 Git `HEAD` 时才设置 `allow_commit: true`；省略该值或设为 `false` 都会保留保护。此保护适用于传统的 `command:` 模式和 `sdk: jcode`，而 command 和 option 步骤不受影响。

应将 `allow_commit: true` 设置在实际提示步骤上，而不是 `group:` 或 `workflow_call:` 调用处。

较长提示可以通过 `prompt_file` 从文件加载提示正文：

```yaml
steps:
  implement:
    prompt_file: prompts/implement.md
```

| `prompt_file` 值 | 解析方式 |
| --- | --- |
| 绝对路径 | 按原路径使用 |
| `~/...`、`~` 或 `~user/...` | 展开为当前用户或指定用户的主目录 |
| `./...`、`../...` 或裸文件名 | 相对于配置文件所在目录 |
| GitHub blob/raw URL | 从 GitHub 获取 |
| 被调用工作流中的相对路径 | 相对于被调用工作流的目录（或远程目录） |

绝对路径和 `~` 路径指向本地文件系统。在 GitHub 托管的工作流中，相对的非 URL 值会作为远程目录中的路径解析；本地 `~` 路径会被拒绝。也可以显式使用直接的 GitHub blob/raw URL。

<a id="command-step-shell-execution"></a>
### 命令步骤（shell 执行）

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

指定 `accepted_exit_codes` 后，普通命令步骤是必需的（不支持 `parallel:` 的子步骤）。列表必须包含 `0`，且不能重复。允许的非零退出码仍使 `{prev.success}` 为 `false`。未列出的退出码、信号、超时或启动失败会停止工作流，不走 `if.fail`。省略此字段会保留原有的失败路由。

<a id="parallel-steps"></a>
### 并行步骤

使用 `parallel:` 可在一个会话中并发运行命名的提示或命令步骤。所有子步骤完成后才会开始下一步。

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

- 所有子步骤都在会话现有工作目录中同时启动。应使用彼此独立的命令或文件编辑；Cruise 不会隔离或合并子步骤的变更。并发编辑相同文件或 Git 状态可能产生冲突。
- 每个子步骤接收相同的输入，以及并行块开始前的 `{prev.*}` 值。环境变量优先级依次为工作流 < 并行块 < 子步骤。子步骤可使用 `model`、`env`、`skip`、`when` 和 `timeout`；提示子步骤还可设置 `instruction`、`computer_use`、`permission`、`disallowed_tools`（父步骤不能设置这些字段）和 `output_file`。并行块中的 `instruction` 不会与用户交互，因此需要非空运行时输入。请提供输入或在此前安排顺序执行的 instruction 步骤；否则执行会在打开输入编辑器前报错。每个子步骤中的命令数组仍按顺序执行。
- 汇合后，`{prev.output}` 是按 YAML 声明顺序以子步骤名称为键的 JSON 对象。每项包含 `output`（提示文本；命令为 `null`）、`stderr`（含执行错误）、`success` 和 `skipped`。所有子步骤都成功或被跳过时，`{prev.success}` 为 true；`{prev.stderr}` 会合并子步骤错误并附上子步骤名称。
- 子步骤失败不会取消兄弟步骤。整个块计为一个步骤，最多计为一次失败，并遵循普通步骤失败语义。在父步骤上设置 `if.fail` 或 `next`；重试会重新运行整个块。
- 子步骤超时只影响该子步骤。父步骤超时会取消尚未完成的子步骤，并等待它们停止后再走失败路径。
- 并行块也可用于 `groups`、`after-pr` 和被调用的工作流中。子步骤必须是提示或命令步骤；不允许子步骤使用 `next`、`if`、`option`、`plan`、`group`、`workflow_call`、嵌套 `parallel`、`flag` 或 `allow_commit: true`。应在父步骤配置流程控制（包括 `flag`），并在后续顺序步骤中执行提交。

<a id="step-timeout"></a>
### 步骤超时

提示、命令和并行步骤可设置 `timeout:`，超时后中止步骤（option 步骤忽略该字段；命令数组中的每条命令分别应用超时；并行块的超时限制整个块）。支持的格式如下：

| 后缀 | 含义 | 示例 |
|--------|---------|---------|
| （无） | 秒 | `timeout: "30"` |
| `m` | 分钟 | `timeout: 5m` |
| `h` | 小时 | `timeout: 1h` |

超时触发时：

- **命令步骤**：终止子进程，并将 `{prev.success}` 设为 `false`。指定 `accepted_exit_codes` 时停止工作流，否则按常规失败路径（`if.fail`）执行。
- **提示步骤**：LLM 调用会中止，步骤被视为失败。

使用 `sdk: jcode` 时，如果某次提示尝试失败、超时或被中断，Cruise 会先停止该尝试启动的命令（包括后台命令），然后再继续。只会停止该尝试专用 jcode runtime 的子孙进程，或带有其专用 `JCODE_HOME` 的进程。成功的尝试遗留的命令不会被停止。脱离进程树且无法再追踪的命令可能继续运行（在 macOS 上包括脱离后的系统二进制文件，它们的环境变量不可读取）。在 Windows 上，Cruise 会停止能找到的进程，并警告无法确认其余进程是否已停止。

无效的超时字符串会在配置校验时被拒绝。group 和 `after-pr` 中定义的步骤也遵守超时设置。

<a id="option-step-interactive-selection"></a>
### 选项步骤（交互式选择）

`option` 中的每个项目可以是 `selector`（菜单选项）或 `text-input`（自由文本提示）。可选的 `plan` 字段解析为文件路径；显示菜单前，会在带边框的面板中展示该文件内容：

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
## PR 创建后的自动化（`after-pr`）

有关主机创建的提交和 PR 正文格式，参见[提交和 PR 模板](configuration.md#commit-and-pr-templates)。

`after-pr` 用于定义 `cruise run` 成功创建 pull request 后自动运行的步骤。`after-pr` 使用与 `steps` 相同的步骤格式，因此也可在其中定义内联或基于文件的提示步骤（`prompt` / `prompt_file`）、命令步骤和分组步骤。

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

只有 PR 创建成功后才会运行 `after-pr` 步骤。它们可以使用所有普通模板变量，以及下文列出的 PR 专用变量。

`after-pr` 中的提示步骤也受相同的默认保护。若某个 after-PR 提示需要推进 `HEAD`，请单独设置 `allow_commit: true`。

内置的 PR 后提示禁止提交、推送和调用代码托管服务。宿主提交经过验证的冲突修复，只向对应的 PR/MR 分支推送。CI 修复以当前 HEAD 的证据为准：宿主验证器能够运行时，会在发布前验证准确的已暂存修复；否则 Cruise 会发出警告，在未经宿主验证的情况下发布，并依赖推送后该 HEAD 的 CI。随后 Cruise 会重新检查 CI、在会话中对符合条件的同一 HEAD 作业重试一次，或者停止且不合并。停止后再次运行该会话时，会重新检查当前 HEAD 的 CI，而不会沿用之前的判定。原生合并步骤仍会独立检查是否可以合并。在 GitHub 上，如果检查仍在排队或运行（例如作业在等待 runner）时 `wait-ci` 已到达 55 分钟期限，原生合并会继续等待：每次轮询看到当前 HEAD 的 CI 仍为 pending，都会重新开始 10 分钟的就绪预算，最多延长到合并步骤开始后 60 分钟。CI 失败、冲突或审查要求仍会像以前一样立即结束等待；其他 pending 状态（可合并性未知、CI 未注册）仍保持 10 分钟上限。

内置 `sync-base` 使用 `git merge --ff --no-edit`，不受 `merge.ff` 设置影响：可以快进时直接快进，分叉时在本地合并，发生冲突时仍会停下来解决冲突。

提交冲突修复之前，宿主会拒绝对记录的冲突路径以外的已跟踪文件所做的修改，以及任何未被忽略的未跟踪路径的新增或删除。被忽略的路径不参与比较：宿主只暂存冲突路径，被忽略的文件不会进入提交，因此解决者的检查可以创建、改写或清理 `node_modules/.vitest-cache`、`tsconfig.tsbuildinfo` 等被忽略的缓存。

如果 `push-after-sync` 失败后又中止了冲突中的合并（`git merge --abort`），再次运行该会话时，after-PR 会从 `sync-base` 重新开始，而不会重试需要已记录 `MERGE_HEAD` 的提交。仅当工作树位于记录的 PR 分支、处于合并前的 HEAD，且没有进行中的合并、未合并路径、已跟踪文件的修改或未被忽略的未跟踪路径时才会这样做；否则会话仍像以前一样失败。新的同步会重新记录冲突，并再次运行解决者。

在 GitHub 上，如果所有失败的检查都是因为没有运行器领取而被 GitHub 取消的 Actions 作业，内置的 `rerun-unacquired-ci` 步骤会重新运行失败的作业（`gh run rerun --failed`），并在不调用修复提示的情况下返回 `wait-ci`。宿主通过 API 逐个确认此类作业：conclusion 为 `cancelled`、未分配运行器、没有步骤，且检查运行带有失败注释 `The job was not acquired by Runner ...`。CI 证据会将其记录为 `Runner unacquired (host-verified)`。如果混有真正的失败，仍由修复提示照常处理，不会自动重新运行：修复会推送新的 HEAD 并重新触发 CI，而 `--failed` 也会重新运行真正的失败作业。每个 PR HEAD 最多重新运行 `ci_unacquired_rerun_max_attempts` 次（默认 `2`，`0` 表示禁用），次数保存在会话中，恢复会话不会重新计数。达到上限后，修复提示会收到证据并返回 `wait`，运行随即停止且不合并，并给出指明该上限的消息。这些重新运行同样消耗工作流 `max_retries` 的边预算。GitLab 不受影响。在此步骤出现之前创建的会话沿用其保存的 after-PR 步骤，不会自动重新运行。

在 GitHub 上，失败的 commit status 或其他应用的检查运行（外部 CI）也会以 `External` 标记进入 CI 证据，并附带名称、状态、描述（检查运行为 output 的 title 和 summary）以及 target 或 details URL。宿主会自行从 PR HEAD 重新查询这些检查，因此只有此类失败的证据仍视为完整。宿主无法读取其日志，也从不重新运行它们：修复提示仅在描述、详情或本地复现表明存在范围内的原因时进行修复，否则返回 `wait`，运行随即停止，并在消息中列出需要在其 CI 服务中修复或重新运行的外部检查。GitLab 不受影响。

**第三次修复前的前提检查。** 宿主统计在同一关卡上失败的修复：宿主提交修复后 `wait-ci` 再次报告失败的 CI 检查，或 TDD apply 轮次处理过但仍为 `persists` 的 findings ledger ID。通过即重置计数（所有 CI 检查通过，或 ID 变为 `resolved` 或 `wont-fix`）。当某个关卡上已有两次修复失败且之后未检验过前提时，`ci-premise-check`（after-PR）或 `verify-review/premise-check`（TDD）会在下一次修复前经过一个只读的 premise 步骤。该步骤写出这些修复共同依赖的前提，运行一个在前提为假时结果会不同的探测，并按关卡在 `premise/ci.md` 或 `premise/review.md` 中记录 `held`、`refuted` 或 `no shared premise`；下一次修复提示会收到该记录。如果该步骤修改了工作区，宿主会停止运行。缺少关卡或字段的报告在 TDD 中作为反馈返回给该步骤，在 after-PR 中则停止运行。该步骤不消耗修复预算。计数保存在会话的 `premise/state.json` 中，跨越恢复和基线重新同步保留。

`require_bubblewrap: true` 和守护进程环境变量 `CRUISE_JCODE_BUBBLEWRAP=1` 会请求使用 Linux jcode Bubblewrap 隔离。Cruise 每个进程只探测一次可用性。通常情况下，如果构建未启用 `jcode-bubblewrap`、宿主不是 Linux，或探测失败，该步骤会在未隔离的情况下运行并显示警告，`command:` 后端也允许未隔离运行。但对于源自候选对象且有效候选项包含 command 后端的严格链，Cruise 只保留可隔离的 jcode 候选项；隔离不可用、没有此类候选项或隔离初始化失败时，会在后端启动前停止。内置冲突修复、CI 修复和评审提示保留 `require_bubblewrap: true`。在 macOS 或其他 Bubblewrap 不可用的宿主上，启用 after-PR 的运行可能已经创建 PR，随后在第一个必需 follow-up 步骤启动智能体前停止；因 flag 关闭而不可达的 after-PR 步骤不会导致整个工作流被拒绝。完整的严格/兼容矩阵见 [SDK 模式](sdk.md#sdk-mode)。

自动提交 CI 修复时，如果 Bubblewrap 可用且设置了 `CRUISE_CI_VERIFY_SCRIPT`，宿主会在提交前验证准确的已暂存修复；否则 Cruise 会发出警告，在未经宿主验证的情况下提交并推送，并依赖推送后该 HEAD 的 CI。已配置的验证器若运行失败，会阻止提交。请在守护进程环境中将 `CRUISE_CI_VERIFY_SCRIPT` 设置为工作树之外可信 shell 脚本的绝对路径。该脚本不能有其他硬链接，组和其他用户不能写入。判定规则不得来自候选树中的脚本。脚本会使用只读挂载的 `/candidate` 和可写的专用 `/tmp`，且无法访问网络或继承的凭据。不支持的树（例如包含符号链接或子模块）不会发布修复。已保存的会话保留原工作流。

在临时合并 SHA 上运行的 GitLab merged-results 流水线不能授权重试或自动修复；必须有源分支 HEAD 的证据。

<a id="review-loop-github-review"></a>
### 评审循环（`github-review`）

显式的 `after-pr` 步骤可以处理 CodeRabbit 等评审机器人。通用内置工作流不会加入该步骤；`builtin:pr-review-fix` 则会对已有 PR 使用它。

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

在机器人模式下，每轮都会等待列出的某个机器人对当前 head commit 提交评审，然后获取该机器人发起的所有未解决线程（包含所有分页）。在全评审者模式下，会立即获取符合条件的未解决线程，不等待新评审。

两种模式都会把线程数据附加到提示中，并只接受 JSON：`{"actions":[{"thread_id":"...","reply":"optional","resolve":true}]}`。此步骤中的 `allow_commit: true` 授权 Cruise 而非提示提交并推送已验证的修改。发布成功或确认无需修改后，Cruise 才通过已认证的 `gh api graphql` 回复和解决线程。该步骤只能直接出现在 `after-pr` 中，失败会将运行标记为 `Failed`。

默认的 `reviewers: bots` 保留上述行为，并要求 `bots` 列表非空且无重复。若要处理已有的人类和机器人反馈，可使用 `github-review: { reviewers: all, max-iterations: 3 }`，并省略 `bots` 或将其设为空列表。此模式不会等待新评审。将线程文本传给智能体之前，Cruise 会检查每位作者在仓库中的协作者权限：只有 `write`、`maintain` 或 `admin` 作者符合条件。当没有符合条件的未解决线程时循环成功；若达到迭代上限时仍有符合条件的线程，则循环失败。

<a id="variable-reference"></a>
## 变量参考

提交和 PR 模板使用单独的[允许变量集合](configuration.md#commit-and-pr-templates)，其中不包括 `{plan}`。下表的 `{plan}` 仍表示会话计划文件路径。

| 变量 | 说明 |
|----------|-------------|
| `{input}` | 来自 CLI 参数或 stdin 的初始输入；对于 `--skip-planning` / input-as-plan 会话（`input_as_plan: true`），解析为当前 `plan.md` 的内容 |
| `{prev.output}` | 上一提示的输出，或按子步骤名称为键的并行块 JSON 结果 |
| `{prev.input}` | 上一选项步骤中的用户文本输入 |
| `{prev.stderr}` | 上一命令/提示的 stderr，或按子步骤名称加前缀合并的并行块 stderr 和执行错误 |
| `{prev.success}` | 上一命令是否成功，或并行块是否成功（`true` / `false`；被跳过的子步骤计为成功） |
| `{plan}` | 会话计划文件路径（由 `cruise run` 自动设置） |
| `{file:name}` | 名称为 `name` 的相对会话工件的 UTF-8 内容；仅提示字段支持，并在执行前立即加载 |
| `{plan.language}` | 内置计划提示实际使用的语言（来自 `CRUISE_LANGUAGE_PLAN`、`languages.plan`、旧字段、区域设置推断或默认值） |
| `{pr.number}` | 创建 PR 后可用的 pull request 编号 |
| `{pr.url}` | 创建 PR 后可用的 pull request URL |
| `{pr.language}` | PR 标题/正文生成实际使用的语言（来自 `CRUISE_LANGUAGE_PR`、`languages.pr`、旧字段、区域设置推断或默认值） |
| `{cruise.bin}` | 正在运行的 Cruise 可执行文件路径，已转为步骤 shell 中的单个词（`sh` 下用单引号；Windows 下为不含空格的路径，必要时使用 8.3 短文件名）。内置步骤调用 `{cruise.bin} internal ...`，因此不会运行 `PATH` 上不同版本的 `cruise`。在该变量出现之前保存的内置会话快照，加载时其 `cruise internal ...` 命令也会同样处理；用户编写的工作流不受影响 |

> **注意：** `{model}` **不是**模板变量，它是仅在顶层 `command` 数组中解析的特殊占位符。它不能用于 `prompt`、`prompt_file`、`instruction` 或 `command` 步骤字段。

字面花括号使用 Rust `format!` 风格转义：`{{` → `{`，`}}` → `}`（例如，`"{{input}}"` 解析为字面字符串 `"{input}"`，不会查找 `input`）。未闭合的 `{`、单独出现的 `}`、空的 `{}` 以及引用未定义变量都会导致模板语法错误。
