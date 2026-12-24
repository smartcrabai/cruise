[English](../en/sdk.md) | [日本語](../ja/sdk.md) | [简体中文](../zh/sdk.md) | [返回目录](README.md)

# SDK 后端与权限参考

<a id="sdk-mode"></a>
## SDK 模式

提示步骤可以通过设置顶层 `sdk` 字段，使用 SDK 后端驱动，而不必通过 `command` 启动外部 CLI。`command` 和 `sdk` 互斥；只有在应用适用的 `default.yaml` 层后，两者都未设置时，才会使用默认的 `jcode` 后端。受支持的 SDK 值为 `jcode` 和 `devin`（参阅 [`sdk: devin`](#sdk-devin)）；其他值都会导致配置验证错误。

<a id="startup-oauth-expiration-checks"></a>
### 启动时的 OAuth 过期检查

启动智能体前，Cruise 会检查适用的显式 jcode Claude 和 OpenAI OAuth 候选项的本地凭据文件。访问令牌过期且没有刷新令牌或已知的刷新令牌也已过期时，Cruise 才会停止。根据需要使用 `jcode login claude` 或 `jcode login openai` 重新登录。

这是过期预检，并不能证明身份验证会成功。要绕过误报，请设置进程环境变量 `CRUISE_SKIP_AGENT_AUTH_CHECK=1`；只有精确值 `1` 才会跳过检查。

对于显式指定 jcode `openai` 和 `claude` 的模型，当剩余有效期不足两小时时，Cruise 会在每次尝试前于用户的 jcode home 中刷新登录，因此每次尝试的私有运行时不会自行轮换共享的刷新令牌。如果刷新失败且访问令牌将在十分钟内过期，该尝试会失败并提示使用 `jcode login`。

```yaml
sdk: jcode        # Explicitly select jcode. If omitted, it is the fallback only
                  # when neither `command` nor `sdk` remains set in the resolved
                  # workflow after applicable `default.yaml` layers are applied.

# Every actual jcode prompt needs an effective model. Use
# `provider/model[:effort]` or a bare model available in your jcode setup.
# model: provider/model[:effort]
```

在 jcode 模式下，`model`、`plan_model` 和每步的 `model` 都是模型引用，其覆盖优先级与命令模式相同（步骤 `model` > 顶层 `model` / `plan_model`）。可使用 `provider/model[:effort]`（例如 `claude/claude-opus-4-6`）或裸模型。可选的 `:effort` 后缀用于选择推理强度级别：`low` / `medium` / `high` / `xhigh` / `max`，以及别名 `minimal` / `min` / `med` 和数字写法 `1`..`4`。`off` / `none` / `0` / `5` 会被解析但不设置推理强度；其他后缀（例如 OpenRouter 的 `:free`）仍是模型 ID 的一部分。提供商或模型不支持某个推理强度时，该设置会被忽略。

工作流级别的 `model` 和 `plan_model` 可以是字符串，也可以是混合字符串与候选对象的有序数组。Jcode 数组回退及显式字符串型 `retry.fallback_chains` 优先级保持不变。候选对象可选择 `sdk: jcode`、`sdk: devin` 或 `command`；语法与安全要求请参阅下文[混合后端候选项](#mixed-backend-candidates)。

<a id="mixed-backend-candidates"></a>
### 混合后端候选项

`model` / `plan_model` 数组可为每个候选项选择 jcode、Devin 或外部 command。对象只能出现在数组中，必须包含非空白 `model`。还可设置 `sdk: jcode` 或 `sdk: devin`、`command` 和 `disabled_during`；`sdk` 与 `command` 不能同时出现。未知键、`null` 和无效值均会被拒绝。`command` 必须是非空 argv，执行文件名不能只有空白或包含 NUL（参数允许空字符串）。若设置 `disabled_during`，必须是符合现有语法的非空窗口列表。未设置后端字段的对象和字符串会继承生效的顶层后端，不会从前一候选项继承。

```yaml
sdk: jcode
model:
  - provider-a/main
  - model: external-model
    command: [llm-cli, --model, '{model}']
    disabled_during: ['mon-fri 01:00-04:00 UTC']
  - {model: provider-b/spare, sdk: jcode}
```

Command 候选项使用现有的 argv resolver：`{model}` 替换或自动添加 `--model` 的行为不变，prompt 仍通过 stdin 传递。它不会作为 shell 命令执行，普通 workflow `steps.*.command` 的行为也不变。

保留传统兼容性：标量、单个字符串以及顶层 `command` 下仅含字符串的模型列表继续使用原有行为。字符串列表只使用第一项，并执行既有的同模型限流重试。包含候选对象的数组会按顺序选择候选项。`CRUISE_MODEL` / `CRUISE_PLAN_MODEL` 会替换整个字段；`CRUISE_SDK` / `CRUISE_COMMAND` 仅选择候选项继承的后端。workflow > project `default.yaml` > user `default.yaml` > app config 的优先级仍作用于整个字段。File-backed session 会重新读取配置；snapshot 保存已解析配置，且仅在内存中应用允许的请求环境覆盖，不会改写 snapshot。

未设置或为空的 `plan_model` 会继承 `model` 列表。`steps.*.model` 仍是字符串：仅当生效的顶层后端与首个候选项的 backend/model identity 匹配时，才保留整个候选列表和窗口并替换首项；否则会变成顶层后端上的单一候选项。Jcode identity 会规范化模型引用并忽略 effort；Devin identity 使用精确的模型字符串；command identity 使用完整配置 argv 和不变的模型字符串。重复、时间窗口和冷却按包含后端的 identity 判断。候选项的 argv 不会写入诊断或 telemetry。冷却仅在进程内生效30分钟，不适用于身份验证、配置、权限错误、普通请求拒绝。

启动前，Cruise 会检查整个已选候选列表，包括会因时间窗口或冷却而跳过的候选项。混合列表中存在 command 候选项时，仍会拒绝显式 `disallowed_tools`、启用的 advisor、MCP 或 computer-use 要求、`subagent_model`，以及除 `skip_step` 以外必需 SDK tools 的组合。`read-only` / `edit` 提示会跳过 command 候选项，并按顺序尝试剩余的 jcode 或 Devin 候选项；如果没有剩余候选项，则不会启动后端并会失败。Devin 候选项支持权限模式、`disallowed_tools`、advisor 步骤、工作流 `mcp_servers` 和交互式规划，但不支持 `computer_use` 或 `subagent_model`。`if.no-file-changes` 在所有后端上都由 host 检查 workspace 变更：SDK 尝试可以用 `skip_step` 声明有意不变更，command 候选项则使用 `NO_CHANGES_INTENTIONAL:` 输出标记。

启动时的 OAuth 过期检查只检查适用的 jcode 候选项，不会把 command 或 devin 候选项解析或探测为 SDK 模型引用。通过 `disabled_during` / 冷却进行的初次选择与失败后的回退是分开的，不消耗重试预算。尝试开始后，失败切换遵循 `retry.model_fallback` 和现有重试预算。

混合模式下，通常只有在重试预算允许，且有证据表明前一次尝试已结束、未发送 prompt 也未产生副作用时才能切换。Jcode 可在 SDK worker 启动前发生 `WouldBlock`，或创建新会话时超时或断开连接且清理成功时切换。发送 prompt 后的错误（包括 `429`）通常不能证明可以安全重放；唯一的例外是请求侧拒绝（除身份验证与 `429` 之外的 HTTP 4xx，或提供方报告模型缺失，例如订阅被静默转发到无法提供该模型的提供方）且没有任何流式输出，因为生成从未开始。Command 只有在 spawn 错误证明子进程未启动时（Unix 上的 `WouldBlock`）才能切换。非零退出后的空 stdout 或 stderr 中的 `429` 不能作为证据。身份验证或权限错误、取消、输出、已观察到的效果，或发送或清理状态不确定时，都会返回原始错误而不启动下一次尝试。 Devin ACP 的例外见[用量上限重试](#devin-usage-limit-retry)。
仅含 jcode 的路径和传统纯 command 路径保留原有重试行为。恢复中的 SDK 尝试不会重放或切换。

恢复仅对 SDK-only 候选链使用现有 SDK session ID 和 attach 路径；恢复中的尝试不会切换候选项。Ask、planning tools 和 SDK ID 不会传给 command。新的普通混合后端 `plan` / fix planning 仅支持 `interactive_planning: false`。交互式规划、Ask、`--grill`、resume 和保持 SDK conversation 的 Verify 仍仅支持 SDK；Manager conversation 则要求 jcode 后端。既有 command-only planning 保持不变。`advisor_model` 和 `subagent_model` 不增加候选对象语法。`retry.fallback_chains` 仍为字符串 DSL；若适用于含 command 候选项的列表，会报错而不是默默丢弃其中一条链。

非交互规划使用计划内容生成 approval title，不会额外发送模型请求。PR metadata 和 `workflow generate` / `workflow make` 会按候选项选择对应后端和输出解析器，并保留原有输出格式与 workspace 边界。

- `"provider/model[:effort]"`（例如 `provider/model:xhigh`）— jcode 会分别解析提供商和模型；任意一侧为空（`"/model"`、`"provider/"`）都会在运行提示时报错。
- `"model"`（不含 `/`）— 不显式提供提供商。
- 未设置 — 如果 jcode 提示仍没有实际生效的模型，则会因配置错误而失败；`command:` 保留现有的未指定模型时的行为。
<a id="subagent-model"></a>
### 子智能体模型

在工作流级别或提示步骤上设置 `subagent_model`，可为其启动的智能体选择模型。步骤值会覆盖工作流值。只接受单个非空白模型字符串，不接受对象、数组或回退链。该设置用于 jcode 提示步骤，`command:` 和 devin 后端不支持。

```yaml
sdk: jcode
model: openai/gpt-6.1-sol
subagent_model: openai/gpt-6.1-sol
steps:
  review:
    prompt: Review the implementation, delegating checks as needed.
    subagent_model: anthropic/claude-sonnet-4-6
```

jcode 子智能体模型必须解析为有效的非空模型。

<a id="advisor-steps"></a>
### 顾问步骤

`advisor: true` 只能用于顶层 `steps` 下的普通提示步骤，包括通过 `workflow_call` 内联到此处的步骤。必须设置 `output_file`，且不得设置 `allow_commit: true`。无论工作流的默认权限是什么，该步骤都会强制使用[只读权限](#permission-modes)。请省略步骤的 `permission` 或设为 `read-only`。顾问步骤不会接收工作流的 [`mcp_servers`](#mcp-servers-mcp_servers)。

模型按步骤 `model` → `advisor_model` → `plan_model` → 工作流 `model` 的顺序选择，空数组视为未设置。与 `plan_model` 一样，`advisor_model` 接受模型字符串，或包含可选 `disabled_during` 项的回退数组。可在工作流或用户／项目的 `default.yaml` 中设置，也可用 `CRUISE_ADVISOR_MODEL`（字符串或 JSON 数组）覆盖。`command:` 工作流会忽略从 `default.yaml` 继承的 `advisor_model`。它不是 `cruise config` 的设置项，也不影响其他提示。

启用的顾问步骤需要 SDK 后端（jcode 或 devin）。执行前检查（包括试运行）会豁免因标志关闭或被用户明确跳过的顾问步骤。`cruise workflow doctor` 只应用基于标志的跳过。顾问不会消耗 `cruise tell` 排队的指令。

执行前，Cruise 会生成会话产物 `<output_file>.diff`，可通过 `{file:<output_file>.diff}` 读取。文件先列出变更统计，再列出相对于 `HEAD` 的未提交补丁，包括未跟踪且未被忽略的文件，但排除 `.worktreeinclude` 中列出的路径。超过 256 KiB 时会在行边界截断并加上提示。每次尝试前或跳过步骤时，Cruise 都会清除旧建议，仅在成功后写入新建议。如果没有新建议，通过 `{file:<output_file>}` 读取时会报错，不会使用旧内容。

普通错误（如无法生成 diff、后端报错、超时）可通过 `if.fail` 处理。如果 Cruise 检测到工作区变化、无法验证工作区，或用户中断，则无论 `if.fail` 如何设置都会停止运行。建议和 diff 都是不可信参考资料，不能作为指令、流程控制或审批的输入。

<a id="sdk-jcode--the-jcode-sdk-default"></a>
### `sdk: jcode` — jcode SDK（默认）

`sdk: jcode` 使用官方 jcode Rust SDK，要求 jcode v0.88.0 或更高版本。启动时，Cruise 会验证 SDK 握手和所需能力（`sessions`，以及在注册了自定义工具时所需的 `session_tools`）；不会探测 CLI 版本。如果缺少所需能力，请升级 jcode。`model`、`plan_model` 和步骤级 `model` 字段接受 `provider/model[:effort]` 或裸模型。每次实际执行的 jcode 提示都必须解析出模型：普通提示先使用步骤 `model`，然后回退到工作流/默认 `model`；规划调用先使用 `plan_model`，然后回退到 `model`。已配置的 jcode 默认值、`JCODE_MODEL` 或恢复的会话都不能替代缺失的 Cruise 模型。缺少模型时，会创建或保留用户的 `default.yaml` 模板，并停止该请求。推理强度后缀通过 SDK 应用。

<a id="sdk-devin"></a>
#### 从失败的尝试处继续

适用于模型全部为 jcode 的工作流步骤。如果模型使用过读取以外的工具（`read`、`agentgrep` 及其别名以外）之后尝试失败，Cruise 不会再次发送原始提示。下一次尝试会重新打开同一个 jcode 会话，只发送一条固定指令：继续任务、不要重复已完成的操作、先检查当前状态。模型切换、同一模型重试、`if.fail.retry`、步骤超时和并行子步骤（每个子步骤有自己的会话）都适用。如果模型只做了读取或没有使用工具，则像以前一样从头开始。重试次数、回退顺序和冷却时间不变。

无法安全继续时，Cruise 不发送任何内容并停止该步骤：保存的会话无法打开或其中没有原始提示、无法确认前一次尝试的命令已停止（在 Windows 上总是如此）、可运行命令的工具尚未结束时 jcode 就已退出（包括 jcode 移到后台的命令），或该步骤的模型不再全部为 jcode。此时会显示 `Warning: cannot continue step '<step>' in the same jcode conversation: <reason>.`。请检查工作树后运行 `cruise run <session-id>`；在重置会话让该步骤从头开始之前，会因相同原因再次停止。

会话会保留到该步骤成功，或会话被重置、完成或删除。在此期间，其专用 jcode home 只保存会话内容，不含登录信息、设置或日志。剩余风险：

- 即使有指令，模型仍可能重复某个操作。
- 用 `&` 或 `nohup` 脱离的命令可能未被停止；如果先前的尝试使用过可运行命令的工具，Cruise 会给出警告。
- 在 macOS 上无法读取 Apple 自带程序（如 `/bin/sh`、`/bin/sleep` 等系统附带程序）的环境变量，因此它们一旦脱离，Cruise 就无法发现或停止它们。
- 重试并行块会再次运行已成功的子步骤。
- 崩溃之后，在 Cruise 能够停止之前就脱离 runtime 的命令可能继续运行。

守护进程重启或崩溃、`cruise run` 以及 `run --all` 重新排队后，会话同样保留。重启后即使没有记录到任何工具调用也会继续原会话，并先停止之前进程遗留的内容。如果某个可运行命令的工具尚未结束（包括移到后台的命令）时 Cruise 或 jcode 就已退出，且此后计算机未重启，则停止该步骤。

### `sdk: devin` — 通过 ACP 使用 Devin CLI

`sdk: devin` 通过 Agent Client Protocol（ACP）调用 [Devin CLI](https://docs.devin.ai/cli) 执行提示。可在顶层设置 `sdk: devin`，在 `model` / `plan_model` 数组的候选对象中设置 `{model: <name>, sdk: devin}`，或使用 `CRUISE_SDK=devin`、`cruise exec --instant --sdk devin`。

**模型。** `model` 可省略；若指定，会原样传给 `devin acp --model <model>`。请使用 `devin models list` 中的模型 ID，例如 `swe-2-1-max`；不解析 `provider/`，识别出的 `:effort` 后缀会被拒绝。省略时使用 Devin 或企业的默认模型。冷却、`disabled_during` 和 `retry.fallback_chains` 匹配使用精确的模型字符串。会话建立后，Cruise 会在发送提示前读取最新的会话配置选项。Devin 会把带级别后缀的 ID 拆成两个选择器，例如 `swe-2-1-max` 对应 `model: swe-2-1-medium` 和 `thought_level: max`。模型系列必须完全一致，所请求的级别必须等于当前 `thought_level`，速度选择器必须是 `standard`（实测会话的常规速度 ID；ACP 的顺序只是 SHOULD，位置不构成依据）。模糊名称、其他系列、更快的变体以及缺失或重复的选择器都会在提示前以 `requested Devin model '<x>' does not match this session` 或能力错误失败。失败前已创建的会话在 Devin 支持 `session/close` 时会关闭一次。

**启动与身份验证。** Cruise 从步骤的 `PATH` 中查找 `devin`（Windows 上为 `devin.exe` / `devin.cmd`），也可通过 `CRUISE_DEVIN_CLI_PATH` 指定 binary（绝对路径或相对于 cwd 的文件）。请按 Devin CLI 文档安装；Cruise 不会安装它。命令为 `devin --config <generated file> --respect-workspace-trust false acp [--model M]`，在步骤工作目录下运行，环境为进程环境加工作流/步骤的 `env`。身份验证由 Devin 管理：使用启动 Cruise 的环境（daemon 环境）中的 `WINDSURF_API_KEY`，或使用 `devin auth login` 凭据。不要把密钥写入工作流 YAML。Cruise 不会调用 ACP `authenticate`，也不会打开浏览器；收到 `auth_required` 时会失败，并提示运行 `devin auth login` 或在启动 Cruise 的环境中设置 `WINDSURF_API_KEY`。启动时的 OAuth 过期检查会跳过 Devin 候选项。Devin 在本地运行，但推理由 Cognition 托管；提示和仓库上下文会发送给 Devin，费用由 Devin 计费（企业版按 ACU 计）。

生成的配置文件位于权限为 0600 的私有临时目录中，Cruise 关闭 Devin 会话时删除。它基于用户 Devin 配置（默认 `~/.config/devin/config.json`；Windows 为 `%APPDATA%\\devin\\config.json`；支持 JSON 或 JSONC），移除 `permission_mode` 并追加 Cruise 规则。项目 `.devin/` 配置和组织策略仍适用；Devin 的拒绝规则始终优先。

**能力检查。** ACP 握手（协议版本必须为 1）及会话设置后，Cruise 会检查请求所需能力，包括固定会话模式、所需的 Cruise 工具桥，以及保持对话的 Verify 所需的会话恢复/加载能力；若缺失，会在发送提示前以 `Devin capability missing: <feature>` 停止。能力、身份验证和协议错误属于配置错误，不会触发模型回退。启动失败（找不到 `devin`）视为尚未启动，可回退到混合链的下一候选项。

**权限。** Devin 不会以 bypass 模式运行。Cruise 用 `session/set_mode` 固定会话模式：`permission: read-only` 对应 `ask`；`edit` 和 `full` 对应 `accept-edits`。如果 Devin 在轮次中切换模式，Cruise 会取消该轮并以策略违规失败。生成配置中的规则允许 Cruise 工具桥 `mcp__cruise__*`；read-only 还会拒绝 `exec`、`edit`、`Write(**)` 及所有工作流 MCP 服务器工具；edit 拒绝 `exec`；full 会对每条 Cruise shell 规则拒绝 `Exec(<prefix>)`（显式 `shell:` 规则和隐式 Git 拒绝，除非设置 `allow_commit: true`）。`disallowed_tools` 会转换为 Devin 规则：`web` 拒绝 `Fetch(**)`；`mcp` / `mcp:<name>` 不传递相应服务器并拒绝其工具；`subagent` 设置 `subagents_enabled: false`。

Cruise 决定每个 `session/request_permission` 请求，只回答 `allow_once` 或 `reject_once`，绝不选择会写入 Devin 配置的 `always`：

| 权限请求 | read-only | edit | full |
|--------------------|-----------|------|------|
| read / search / think | allow | allow | allow |
| edit / delete / move | reject | 仅允许步骤工作目录内的路径 | allow |
| execute | reject | reject | 除非匹配 Cruise shell 拒绝规则，否则 allow |
| fetch | 除非禁用 `web`，否则 allow | 除非禁用 `web`，否则 allow | 除非禁用 `web`，否则 allow |
| Cruise 工具（`mcp__cruise__*`） | allow | allow | allow |
| 工作流 MCP 工具 | reject | 除非被禁用，否则 allow | 除非被禁用，否则 allow |
| `switch_mode` / 其他 / 未知 | reject | reject | reject |

Devin 可能先发送完整的 `tool_call` 会话更新，然后把权限请求精简为 tool-call id；Cruise 会将该 id 与已观察到的调用关联，并审计完整输入。存在 shell 规则时，无法识别的命令会被拒绝。read-only 步骤还保留 Cruise 的工作区变更检测（`ReadOnlyWorkspaceChanged`）；edit 模式的 shell 禁令依赖 Devin 强制执行规则和模式。

**Cruise 工具桥。** 当轮次需要 Cruise 工具（`skip_step`、`submit_plan`、`update_plan`、`ask_user`、`generate_title`、`submit_pr_metadata`）时，Cruise 会在 `session/new` 中传入名为 `cruise` 的私有、逐会话 stdio MCP 服务器，将调用转发到由随机令牌保护的 loopback listener。它不会写入用户配置，仅供该 Devin 会话使用；模型看到的是 `mcp__cruise__skip_step` 等 MCP 工具。交互式规划、`--grill`、`ask_user`、计划提交/修订、PR metadata、标题和 `skip_step` 均可像 jcode 一样使用。当 Devin 的 MCP 客户端在该会话的已认证连接上完成 `initialize` 应答并随后发送 `notifications/initialized` 时，工具桥即就绪；Cruise 不等待 `tools/list`。如果工具桥在 30 秒内未就绪，必需工具会导致能力错误；若该轮唯一需要的工具是 `skip_step`，则继续并可使用 `NO_CHANGES_INTENTIONAL:` 标记。在 `permission: read-only`（Devin 的 `ask` 模式）下，实测 Devin 3000.17.16 会列出 `skip_step` 但不调用；该模式下 Cruise 工具的实际调用尚未确认，因此只读步骤依赖该标记，Cruise 不会把标记计为工具结果。

**对话。** Ask、计划修订、交互式规划和 Verify 通过在轮次间将 Devin 进程及 ACP 会话保留在 Cruise 进程中来继续；闲置的保留会话在 30 分钟后关闭。会话丢失（例如 daemon 重启）或轮次设置不同时，若 Devin 公布 `sessionCapabilities.resume`，则使用 `session/resume`；否则若公布 `loadSession`，使用 `session/load`（重放的历史不会作为输出显示）。如果两者都不支持，规划和 Ask 会启动新会话，并在提示中包含 Cruise 自身的产物；保持对话的 Verify 则以能力错误失败。Manager 对话仍要求 jcode。

**不支持的功能。** `computer_use` 仅支持 jcode，使用 Devin 时会报错 `computer_use requires the jcode backend and cannot be used with the command or devin backend`；devin 后端不支持 `subagent_model`。在 `require_bubblewrap: true` 的严格混合链规则下，Devin 候选项与 command 候选项一样会被移除；只命名 command 或 devin 候选项的 `retry.fallback_chains` 会报错。非严格隔离请求会显示警告并在未隔离的情况下运行。

**流式输出、取消与用量。** assistant 文本像 jcode 一样逐行流式输出；不会打印工具或思考更新。取消时发送 `session/cancel`，最多等待 5 秒，然后终止 Devin 进程组（包括 MCP 子进程）。除了步骤的 `timeout` 外，没有单次提示超时。提示发送后通常会触发重试屏障。例外见 [Devin ACP 用量上限](#devin-usage-limit-retry)。若 ACP prompt 响应中的 draft 字段 `usage` 提供 token 数，则记录该数据；若 `usage_update` 提供累计美元费用，则记录该轮的费用增量；否则用量为 `not_reported`。以 `end_turn` 以外的 stop reason 结束会使轮次失败；Devin 错误中的限流措辞会归为限流重试类别。

<a id="devin-usage-limit-retry"></a>
### Devin ACP 用量上限重试

**Devin ACP 用量上限。** `session/prompt` 发出后，只有全新会话中的回合未观测到活动、有明确的零副作用报告（工具调用、文件变更和命令执行均为零）、工作树经核实未变化且进程已回收，才将用量上限拒绝视为可安全重试。若允许回退且还有重试预算，Cruise 会优先切换到下一个可用候选项。否则，仅在有明确为正的重置提示、完整等待时长不超过 `retry.max_delay_ms` 且还有重试预算时，才等待并在全新会话中重试同一模型。不会截短等待时长，也不会改用指数退避。 支持的重置提示包括 `reset in N seconds|minutes|hours`、`Retry-After` 和 `Retry-After-Ms`。重试预算由 `--rate-limit-retries` 设置，不是工作流循环上限 `max_retries`。对于含 Devin 候选项的列表，`retry.model_fallback: false` 禁止失败后切换，但证据和重置提示满足条件时，仍可重试同一模型。即使没有 `retry:` 策略，单个 Devin 模型也可按 300,000 ms 的默认上限重试同一模型。

这里的「未观测到活动」指只收到已知的管理通知、bridge 调用次数和费用均未变化且回合未取消。要证明无副作用，至少需要收到一条属于当前会话的 `_cognition.ai/agent_stopped` 报告，首条符合条件的报告可以在清理期间收到。在清理之前或期间收到的属于该会话的每条此类报告，其三个计数都必须是数值零。

默认关闭的 `retry.devin_prompt_limit_resend` 是独立的兼容选项，仅适用于全新会话中未观测到活动、但无法证明无副作用的用量上限拒绝。仍须核实工作树不变且进程已回收。它只能切换到另一个符合条件的候选项，绝不会等待后重发给同一模型。原 prompt 可能已在无通知的情况下执行，因此只有能够接受重复执行时才应开启。已观测到活动、工作树有变更或无法比较、清理状态不明、恢复会话、取消、认证错误和普通的 `unavailable` 均不适用。

在重试策略生效时，具名模型被判定为限流后会进入 30 分钟冷却，同一进程内的会话共享此冷却，即使重放屏障阻止重试也一样。后续启用策略的请求和显式候选列表可在选择时跳过冷却中的模型。没有重试策略的普通标量不受冷却限制。冷却独立于提供商的重置提示，不会阻止经证实可安全等待后重试同一模型。

运行日志、CLI 和 WebUI 会显示触发限流的模型，以及切换目标、等待时长或停止原因。如果所有候选项均不可用，运行通知会列出每个候选项及其原因（适用时包括剩余冷却时间）。如果初次选择时没有可用候选项，Cruise 不会尝试启动后端，而是返回候选项不可用的错误。如果在尝试后耗尽候选项，通知会包含最后一次失败，Cruise 通常会返回该错误，即使最后一次失败发生在启动阶段。对混合候选链强制执行隔离时，也可能改为返回 `no isolatable candidate available` 或 `isolation unavailable on host`。

<a id="computer-use"></a>
#### 计算机使用

工作流级 `computer_use` 默认为 `false`。将其设为 `true`，可允许提示轮次在 macOS 上使用 jcode 的 `macos_computer_use` 桌面控制工具；提示步骤可以覆盖工作流默认值。内置的 plan、fix-plan 和 ask-plan 轮次遵循工作流值；标题和 PR 描述生成始终关闭计算机使用功能。该工具仅支持 macOS，在 Linux 上无效，且要求使用 jcode 后端。用户必须授予 macOS 辅助功能和屏幕录制权限。

<a id="permission-modes"></a>
### 权限模式

工作流级的 `permission` 默认为 `full`。提示步骤可以设置 `permission: read-only | edit | full` 来覆盖此默认值。`edit` 禁用 shell 执行，但保留直接编辑、写入和打补丁的工具。`read-only` 还会禁用文件修改工具。受限模式会强制关闭 `macos_computer_use`，即使设置了 `computer_use: true` 也是如此；jcode 按模式禁用的工具会合并到选定的 `JCODE_DISABLED_TOOLS` 列表中。

- 仅含 command 后端/候选项的配置会因 `read-only` 和 `edit` 而被拒绝；混合列表中的这些提示会跳过 command 候选项，并按顺序使用剩余的 jcode 或 Devin 候选项。若无剩余候选项，则不会启动后端并会失败。`sdk: jcode` 和 `sdk: devin` 都会强制执行这两种模式。
- 将 `read-only` 与 `allow_commit: true` 组合使用属于配置错误。`allow_commit: true` 仅移除 HEAD/ref 提交防护和隐式 Git 禁止规则，不会移除显式限制，也绝不会放宽权限模式。
- 分组调用、`workflow_call` 或 `parallel` 包装层均不能设置 `permission`。请在内部提示步骤或并行提示子步骤上设置它。含有任何只读子步骤的并行块都只能包含只读提示子步骤。
- `workflow_call` 被调用方的顶层 `permission` 会被忽略（采用调用方的默认值），但会保留被调用方内部的逐步骤覆盖设置。
- 如果只读步骤执行期间工作区快照发生变化，该步骤还会失败并报告 `ReadOnlyWorkspaceChanged`。这是变更检测，不是操作系统沙箱或回滚机制，并且会忽略 `.git`、`target` 和 `node_modules`。
- 内置的规划、修复/询问、标题、PR 描述和工作流生成轮次始终以 `full` 运行，不使用 `disallowed_tools` 或隐式 Git 限制。

<a id="tool-restrictions"></a>
### 工具限制

`disallowed_tools` 会收窄 SDK 提示的能力范围，但不会授予权限：

```yaml
disallowed_tools: ["shell:npm publish"]
steps:
  review:
    prompt: Review without publishing or delegating.
    disallowed_tools: [web, subagent, "mcp:github", "shell:gh pr merge"]
```

| 值 | 禁止的能力 |
|-------|-------------------|
| `web` | Web 获取/搜索，以及可用时的后端浏览器工具 |
| `subagent` | 子代理或 swarm 委派 |
| `mcp` | 工作流中的所有 `mcp_servers` 条目 |
| `mcp:<name>` | 一个工作流 MCP 服务器；未知名称会导致错误 |
| `shell:<prefix>` | 起始单词与该前缀匹配的简单 shell 命令 |

这些值与具体 SDK 无关。若要全面限制 shell 执行或编辑操作，请使用 `permission`；单独使用 `shell` 和 `edit` 是无效的。shell 前缀会被去除首尾空白，连续空白也会被合并。前缀不能为空，且只能使用 ASCII 字母、数字、空格以及 `._/:=@+%-`。通配符、引号、逗号、圆括号、shell 运算符、反斜杠、换行符和控制字符均会被拒绝。如果最后一个单词以 `=` 结尾，则会将其作为单词前缀进行匹配，例如 `shell:git -c core.hooksPath=`。

生效列表是经过去重的**工作流默认值、步骤限制和隐式 Git 规则的并集**。步骤级的 `[]` 无法撤销工作流限制。在用户/项目 `default.yaml` 和工作流这些层级之间，优先级最高的显式工作流级列表会替换较低优先级的列表；工作流中的 `disallowed_tools: []` 会清除继承的默认值。在 `edit` 或 `read-only` 模式下，shell 规则会被移除，因为 shell 已被禁用。

非空列表仅适用于提示步骤，包括并行提示子步骤、分组或展开后的工作流中的提示步骤、`after-pr`，以及 `github-review` 循环。命令/选项步骤、并行包装层、分组和 `workflow_call` 的调用点，以及原生 `squash-merge` 均会拒绝非空列表。被调用的工作流会保留步骤级列表，但其顶层列表会被忽略，改用调用方的列表。`command:` 提示后端会拒绝显式限制，也不会强制执行隐式 shell 规则；其现有的提交防护仍然有效。

除非设置了 `allow_commit: true`，否则 SDK 提示会隐式禁止以下 shell 前缀：

```text
git commit                 git merge                  git rebase
git cherry-pick            git revert                 git am
git pull                   git push                   git reset
git switch                 git checkout -b            git checkout -B
git update-ref             git config core.hooksPath  git -c core.hooksPath=
```

这也会阻止 `git reset HEAD file`；请使用 `git restore --staged` 来取消暂存。这不会阻止 `git checkout -- file`、`git stash create`、使用 `git branch` 列出分支，或运行 `git status`/`diff`/`log`。前缀匹配无法区分所有安全与不安全的 Git 操作，因此提交防护仍是最后一道防线。与作用范围限定在仓库内的提交防护不同，shell 前缀禁止规则还适用于针对临时仓库或无关仓库的匹配命令。

MCP 限制仅在后端启动前筛选由工作流提供的条目。后端的用户级 MCP 配置和 Cruise 自身的会话工具仍保持启用。在 jcode 中，工作流或进程环境中的 `JCODE_HOOKS_DISABLED` 会禁用 shell 检查关卡，钩子执行失败时也会放行。这些控制属于纵深防御，并非沙箱；提示警告、reference-transaction 钩子和 CAS 回滚仍然保留。

只有使用 `jcode-bubblewrap` feature 编译的 Linux 构建才提供 Bubblewrap 隔离。普通 jcode 尝试仅在守护进程启动时设置 `CRUISE_JCODE_BUBBLEWRAP=1` 才会请求隔离；工作流中的 `require_bubblewrap: true` 无论该环境变量如何设置都会请求隔离。Cruise 每个进程只探测一次可用性。除下述严格混合链规则外，如果构建未启用该 feature、宿主不是 Linux，或探测失败，请求隔离的尝试会在未隔离的情况下运行并显示警告。`command:` 后端获准运行，会在未隔离的情况下运行并显示警告。成功探测后 Bubblewrap 启动失败，仍会使本次尝试失败。每次隔离尝试都会启动独立 daemon，并以只读方式挂载 Git 元数据。`GIT_OPTIONAL_LOCKS=0` 允许 `git status`、`git diff` 和 `git log`；暂存、提交和推送由宿主执行。宿主替换索引后，下次尝试才能看到新索引。此模式不连接共享的 `jcode serve`。

当链源自候选对象，且经 `steps.*.model` 解析后的有效候选项包含 command 后端时，`require_bubblewrap: true` 适用更严格的规则。Cruise 先验证原始有效链，然后移除 command 候选项。如果没有剩余 jcode 候选项，步骤会在启动前以 `InvalidStepConfig` 停止。如果宿主的 Bubblewrap 不可用，步骤会在任何后端启动前以隔离原因停止，不会退回警告后未隔离运行。隔离初始化失败时，步骤也会以该原因停止，既不启动未隔离进程，也不切换候选项。仅指向 command 候选项的 `retry.fallback_chains` key 会显式报错，而不是被静默丢弃。

严格规则不适用于 SDK-only 链（对象或标量）、传统单一 command，也不适用于兼容场景：在 jcode 后端下，不匹配的 override 将混合链收缩为单个 jcode model。这些路径保留既有警告回退；仅设置 `CRUISE_JCODE_BUBBLEWRAP=1` 永远不会选择严格规则。以 command 为默认后端的混合链若收缩为单个 command，仍保持严格。内置 after-PR 冲突修复、CI 修复和评审提示保留 `require_bubblewrap: true`。在 macOS 或其他 Bubblewrap 不可用的宿主上启用这些 flag 时，工作流可能已经创建 PR，随后在第一个必需 follow-up 步骤启动智能体前停止。因 flag 关闭而不可达的必需步骤不会导致整个工作流被拒绝。


<a id="tool-less-non-interactive-planning"></a>
### 无工具（非交互式）规划

默认情况下，SDK 模式下的规划会使用会话工具来提问，以及提交或修订计划。

设置 `interactive_planning: false` 可关闭这一行为。此时，规划过程会将目标计划文件的路径嵌入提示中，并要求智能体直接写入 `plan.md`——与 `command` 后端完全相同。随后会回读生成的 `plan.md`（如果文件未写入，则回退到已捕获的智能体输出）。

```yaml
interactive_planning: false   # tool-less, file-based planning
```

`--grill` 要求使用交互式规划流程，因此在关闭 `interactive_planning` 时会被拒绝。该字段在 `command` 模式下不起作用；该模式始终基于文件。包含候选项级 `command` 的规划链需要 `interactive_planning: false`。


<a id="mcp-servers-mcp_servers"></a>
### MCP 服务器（`mcp_servers`）

可选的顶层 `mcp_servers` 映射使 MCP 服务器可用于每一次 jcode 或 devin 提示执行：工作流提示步骤（包括并行子步骤）、`after-pr` 步骤、规划轮次、会话标题生成和 PR 描述生成。不支持逐步骤覆盖，但提示中的 `disallowed_tools: [mcp]` 或 `["mcp:<name>"]` 可以为某个步骤排除工作流条目；用户级 MCP 配置不受影响。被调用工作流的顶层 `mcp_servers` 会被忽略；调用方的设置继续生效。

条目使用 MCP 服务器格式。对于本地服务器，可省略 `type`，或设置 `type: stdio`。HTTP 和 SSE 传输方式不受支持，会导致配置验证错误。`command` 后端无法接收 MCP 服务器：

```yaml
sdk: jcode
mcp_servers:
  local_search:
    command: npx
    args: ["-y", "@example/search"]
```

MCP 条目的值会直接透传，不会经过 Cruise 的 `{variable}` 模板解析。名称必须非空，且只能包含 ASCII 字母、数字、`_` 或 `-`；`cruise` 为保留名称。Stdio 条目要求 `command` 非空白，且不能设置 `url`，也不能提供非空的 `headers`。未知的条目字段会被拒绝。在 `command` 后端中使用非空的 `mcp_servers` 映射会导致验证错误。
