[English](../en/sdk.md) · [日本語](../ja/sdk.md) · [简体中文](../zh/sdk.md) · [目次](README.md)

# SDK backend

<a id="sdk-mode"></a>
## SDK mode

外部 CLI を `command` で起動する代わりに、top-level の `sdk` field で jcode SDK を選択して prompt step を実行できます。`command` と `sdk` は相互排他です。適用される `default.yaml` layer を解決した後に両方とも設定されていない場合、既定の `jcode` backend が使われます。対応する SDK 値は `jcode` のみです。それ以外は validation error になります。

<a id="startup-oauth-expiration-checks"></a>
### 起動時の OAuth 有効期限チェック

agent 起動前に、Cruise は該当する明示的な jcode Claude / OpenAI OAuth candidate の credential file を確認します。access token が期限切れで refresh token がないか、既知の refresh token 有効期限も切れている場合に停止します。再ログインには `jcode login claude` または `jcode login openai` を使います。

これは有効期限の事前検査であり、認証成功の証明ではありません。誤検知を回避するには process 環境変数 `CRUISE_SKIP_AGENT_AUTH_CHECK=1` を設定してください。正確な値 `1` のみが回避し、`true` や空白付き値では回避されません。

jcode の `openai` と `claude` を明示した model では、残り有効期限が2時間を切ると、Cruise は各 attempt の前にユーザーの jcode home で login を refresh します。これにより、attempt ごとの private runtime が共有 refresh token を自分で回転させることはありません。refresh に失敗し、access token が10分以内に期限切れになる場合、attempt は `jcode login` の案内付きで失敗します。

```yaml
sdk: jcode        # Explicitly select jcode. If omitted, it is the fallback only
                  # when neither `command` nor `sdk` remains set in the resolved
                  # workflow after applicable `default.yaml` layers are applied.

# Every actual jcode prompt needs an effective model. Use
# `provider/model[:effort]` or a bare model available in your jcode setup.
# model: provider/model[:effort]
```

`model`、`plan_model`、step-level `model` は jcode の **model reference** です。優先順位は command mode と同じです（step `model` > top-level `model` / `plan_model`）。`provider/model[:effort]`（例: `claude/claude-opus-4-6`）または bare model を指定します。省略可能な `:effort` suffix は推論 effort tier を選択します。`low` / `medium` / `high` / `xhigh` / `max`、alias の `minimal` / `min` / `med`、数値表記 `1`..`4` が使えます。`off` / `none` / `0` / `5` は effort 未設定として扱われ、それ以外の suffix（例: OpenRouter の `:free`）は model ID の一部として残ります。provider または model が未対応の effort は無視されます。

workflow-level `model` と `plan_model` は文字列、または文字列と candidate object を混在させた順序付き array にできます。jcode 配列の fallback と明示的な文字列 `retry.fallback_chains` の優先順位は維持されます。object による backend 選択と安全条件は次の[混在 backend 候補](#mixed-backend-candidates)を参照してください。

<a id="mixed-backend-candidates"></a>
### 混在 backend 候補

`model` / `plan_model` の配列では各候補に jcode または外部 command を選択できます。object は配列内のみ指定でき、空白でない `model` が必須です。任意の `sdk: jcode`、`command`、`disabled_during` を指定でき、`sdk` と `command` は相互排他です。未知 key、`null`、無効な値は拒否されます。`command` は空でない argv が必要で、実行ファイル名は空白のみではなく NUL を含められません（引数の空文字列は可）。`disabled_during` を指定する場合は既存の有効な非空 window list が必要です。backend field のない object と文字列は実効 top-level backend を継承します。直前の候補から backend を継承しません。

```yaml
sdk: jcode
model:
  - provider-a/main
  - model: external-model
    command: [llm-cli, --model, '{model}']
    disabled_during: ['mon-fri 01:00-04:00 UTC']
  - {model: provider-b/spare, sdk: jcode}
```

command 候補は既存の argv resolver を使います。`{model}` の置換または `--model` の自動追加、prompt を stdin に渡す動作は変わりません。shell command として実行せず、通常の workflow `steps.*.command` の動作にも変更はありません。

従来互換性を維持します。scalar、単一文字列、top-level `command` 配下の文字列のみの model 配列は以前の動作を保ちます。文字列の配列は先頭 entry のみを使用し、従来の同一 model rate-limit retry を行います。candidate object を含む array は順序付き候補選択になります。`CRUISE_MODEL` / `CRUISE_PLAN_MODEL` は field 全体を置換し、`CRUISE_SDK` / `CRUISE_COMMAND` は候補が継承する backend のみ選択します。workflow > project `default.yaml` > user `default.yaml` > app config の優先順位は field 全体に適用されます。File-backed session は設定を再読込し、snapshot は解決済み設定を保持します。許可された request 環境 override のみ、snapshot を書き換えずメモリ上で適用されます。

未設定または空の `plan_model` は `model` list を継承します。`steps.*.model` は文字列のままです。実効 top-level backend と先頭候補の backend/model identity が一致する場合だけ、列と window を保持してその候補を置換します。一致しない場合は実効 top-level backend 上の単一候補になります。jcode identity は effort を除いて正規化し、command identity は設定 argv 全体と変形しない model 文字列を使います。重複、window、cooldown は backend を含む identity 単位です。候補の argv は診断や telemetry に出力しません。cooldown は process 内のみの30分で、認証・設定・権限エラー、通常の要求拒否、不明な外部実行には適用しません。

起動前に、時間 window や cooldown で skip される候補を含む選択列全体を capability 検証します。混在列では command 候補がある場合、明示的 `disallowed_tools`、有効な advisor、MCP / computer use、`subagent_model`、`skip_step` 以外の必須 SDK tools との併用を引き続き拒否します。`read-only` / `edit` の prompt では command 候補を skip し、残る jcode 候補を順に使用します。残る候補がなければ backend を起動せず失敗します。`if.no-file-changes` は backend に関係なく host が workspace 変更を判定します。SDK attempt は `skip_step` で意図的な変更なしを宣言でき、command 候補は `NO_CHANGES_INTENTIONAL:` output marker を使います。

起動時の OAuth 有効期限検査は該当する jcode 候補だけを調べます。command 候補を SDK model reference として parse または検査しません。`disabled_during` / cooldown による初回選択は失敗後の fallback と別で、retry 予算を消費しません。attempt 開始後の切替は `retry.model_fallback` と既存 retry 予算に従います。

混在 mode での切替には retry 予算と、prompt の送信や副作用なしに先行試行が終了した証拠が必要です。jcode では SDK worker 起動前の `WouldBlock`、または新規 session 作成時の timeout・切断で cleanup が成功した場合が該当します。prompt 送信後のエラー（`429` を含む）は再送の根拠になりません。command では子 process が未起動と確定する spawn エラー（Unix の `WouldBlock`）だけが該当します。非ゼロ exit 後の空 stdout や stderr の `429` は証拠になりません。認証・権限エラー、cancel、出力、観測済み効果、送信や cleanup が不明な場合は次の試行を起動せず、元のエラーで停止します。
SDK-only および pure command の従来経路は既存の retry 動作を維持します。ただし、resume 中の SDK attempt は再送も切替もしません。

resume は SDK の既存 attach 経路と所有 ID を使う SDK 専用列のみ対応し、resume 中の attempt は切り替えません。Ask、planning tools、SDK ID は command に渡しません。新しい通常の混在 `plan` / fix planning は `interactive_planning: false` の場合のみ対応します。interactive planning、Ask、`--grill`、resume、SDK conversation を保持する Verify、Manager conversation は SDK 専用です。既存 command 専用 planning は維持します。`advisor_model` と `subagent_model` に object 構文は追加しません。`retry.fallback_chains` は文字列 DSL のままで、command 候補に適用される明示 chain がある場合は暗黙に破棄せずエラーにします。

非対話 planning では plan 由来の approval title に追加の model 送信は不要です。PR metadata と `workflow generate` / `workflow make` は候補ごとの backend と対応する出力 parser を選び、既存の出力形式と workspace 境界を維持します。

対応する model reference:

- `"provider/model[:effort]"`（例: `provider/model:xhigh`）— jcode は provider と model を分けて parse します。`"/model"` や `"provider/"` のように片側が空なら prompt 実行時に失敗します。
- `"model"`（`/` なし）— 明示的な provider は指定しません。
- 未設定 — 有効な model が残っていない jcode prompt は setup error で失敗します。`command:` は従来どおり model なしで動作します。

<a id="subagent-model"></a>
### subagent model

workflow-level または prompt step に `subagent_model` を設定して、spawn する agent の model を選びます。step 値は workflow 値を上書きします。空でない単一の model 文字列のみ指定でき、object、array、fallback chain は受け付けません。jcode prompt で使用され、`command:` backend では利用できません。

```yaml
sdk: jcode
model: openai/gpt-6.1-sol
subagent_model: openai/gpt-6.1-sol
steps:
  review:
    prompt: Review the implementation, delegating checks as needed.
    subagent_model: anthropic/claude-sonnet-4-6
```

jcode の subagent model は有効な空でない model に解決される必要があります。

<a id="advisor-steps"></a>
### アドバイザーステップ

`advisor: true` は `steps` 直下の通常の prompt step（`workflow_call` でそこに展開されたステップを含む）に指定できます。`output_file` が必須で、`allow_commit: true` は指定できません。ワークフローの既定値に関係なく[読み取り専用](#permission-modes)になります。ステップの `permission` は省略するか `read-only` にしてください。アドバイザーの実行にはワークフローの [`mcp_servers`](#mcp-servers-mcp_servers) は渡されません。

モデルはステップの `model` → `advisor_model` → `plan_model` → ワークフローの `model` の順で選択します。空のロール配列は未設定として扱います。`advisor_model` は `plan_model` と同様、モデル文字列または `disabled_during` を含められるフォールバック配列を指定できます。ワークフローやユーザー／プロジェクトの `default.yaml` に設定し、`CRUISE_ADVISOR_MODEL`（文字列または JSON 配列）で上書きできます。`command:` ワークフローは `default.yaml` から継承した `advisor_model` を無視します。`cruise config` の設定項目ではなく、他の prompt には影響しません。

有効なアドバイザーには jcode が必要です。実行前の検証（dry run を含む）では、フラグで無効化されたアドバイザーと、ユーザーが明示的にスキップしたアドバイザーをこの確認から除外します。`cruise workflow doctor` が適用するのはフラグによるスキップのみです。アドバイザーは `cruise tell` で保留中の指示を消費しません。

実行前に Cruise はセッションの成果物 `<output_file>.diff` を生成します。`{file:<output_file>.diff}` で読み込めます。内容は統計に続く `HEAD` からの未コミット差分です。無視されていない未追跡ファイルを含み、`.worktreeinclude` に記載されたパスは除外します。256 KiB を超える場合は行の境界で切り詰め、その旨を追記します。試行前やスキップ時には古い助言を削除し、成功した場合だけ新しい助言を保存します。助言がないのに `{file:<output_file>}` で読み込むとエラーになります。

差分取得失敗、バックエンドエラー、タイムアウトなどの通常の失敗は `if.fail` で処理できます。作業領域の変更を検出した場合、検証できない場合、またはユーザーが中断した場合は、`if.fail` に関係なく実行を停止します。助言と差分は信頼できない参照データであり、指示や制御フロー、承認の入力には使いません。

<a id="sdk-jcode--the-jcode-sdk-default"></a>
### `sdk: jcode` — jcode SDK（既定）

`model`、`plan_model`、step-level `model` field には `provider/model[:effort]` または bare model を指定します。実際に実行するすべての jcode prompt で model が解決されている必要があります。通常の prompt は step `model`、次に workflow/default `model` を使います。planning call は `plan_model`、次に `model` を使います。model がなければ user `default.yaml` template を作成または保持し、その要求を停止します。effort suffix は SDK 経由で適用されます。

<a id="computer-use"></a>
#### Computer use

workflow-level `computer_use` の既定値は `false` です。`true` にすると macOS 上の prompt turn で jcode の `macos_computer_use` desktop-control tool を許可します。prompt step では `computer_use: true` または `false` を指定して workflow default を上書きできます。この tool は macOS 専用で、Linux では設定の効果はありません。ユーザーには macOS の Accessibility と Screen Recording permission が必要です。

<a id="permission-modes"></a>
### permission mode

workflow-level `permission` の既定値は `full` です。prompt step に `permission: read-only | edit | full` を設定して上書きできます。`edit` は shell 実行を無効にしますが、直接の edit/write/patch tool は維持します。`read-only` はさらに file 変更 tool を無効にします。制限 mode では `computer_use: true` でも `macos_computer_use` を強制的に無効化し、mode 別 tool 設定を選択された `JCODE_DISABLED_TOOLS` に merge します。

- `read-only` と `edit` は command のみの backend/候補列で拒否されます。混在列では、これらの prompt は command 候補を skip し、残る jcode 候補を順に使います。候補が残らない場合は起動せず失敗します。
- `read-only` と `allow_commit: true` の併用は設定エラーです。`allow_commit: true` は HEAD/ref commit guard と暗黙の Git 拒否だけを解除します。明示的制限は解除せず、permission mode を広げません。
- group call、`workflow_call`、parallel wrapper には `permission` を設定できません。内側の prompt または parallel prompt child に設定してください。read-only child が1つでもある parallel block は、read-only prompt child のみで構成する必要があります。
- read-only step は step 実行中に workspace snapshot が変わると `ReadOnlyWorkspaceChanged` で失敗します。これは変更検出であり、OS sandbox や rollback ではありません。`.git`、`target`、`node_modules` は対象外です。

<a id="tool-restrictions"></a>
### tool の制限

`disallowed_tools` は権限を付与せずに SDK prompt の機能を狭めます。

```yaml
disallowed_tools: ["shell:npm publish"]
steps:
  review:
    prompt: Review without publishing or delegating.
    disallowed_tools: [web, subagent, "mcp:github", "shell:gh pr merge"]
```

| 値 | 拒否される機能 |
|-------|-------------------|
| `web` | Web fetch/search、および利用可能な backend browser tool |
| `subagent` | subagent または swarm への委譲 |
| `mcp` | workflow の全 `mcp_servers` entry |
| `mcp:<name>` | 指定した workflow MCP server。未知の名前はエラー |
| `shell:<prefix>` | 先頭の単語が prefix と一致する単純な shell command |

これらは SDK 中立の値です。shell/edit 全体を制限するには `permission` を使います。裸の `shell` と `edit` は無効です。shell prefix は trim され、連続する空白は1つにまとめられます。空でないことが必要で、ASCII 英字、数字、空白、`._/:=@+%-` のみ使用できます。wildcard、quote、comma、括弧、shell operator、backslash、改行、制御文字は拒否されます。最後の単語が `=` で終わる場合、その単語の先頭部分に一致します。例: `shell:git -c core.hooksPath=`。

有効な list は workflow default、step 制限、暗黙の Git rule の**重複を除いた union**です。step の `[]` では workflow 制限を解除できません。user/project `default.yaml` と workflow layer 間では、最も優先度の高い明示 workflow-level list が下位 list を置き換えます。workflow の `disallowed_tools: []` は継承 default を解除します。`edit` または `read-only` では shell は既に無効なので shell rule は除去されます。

空でない list は prompt のみに適用されます。parallel prompt child、group 内または展開された workflow 内 prompt、`after-pr`、`github-review` loop を含みます。command/option step、parallel wrapper、group と `workflow_call` の call site、native `squash-merge` には設定できません。呼び出された workflow の step list は保持されますが、top-level list は無視され caller の設定が使われます。`command:` prompt backend は明示制限を拒否し、暗黙 shell rule も強制しません。既存の commit guard は引き続き動作します。

`allow_commit: true` でない限り、SDK prompt には次の shell prefix が暗黙に拒否されます。

```text
git commit                 git merge                  git rebase
git cherry-pick            git revert                 git am
git pull                   git push                   git reset
git switch                 git checkout -b            git checkout -B
git update-ref             git config core.hooksPath  git -c core.hooksPath=
```

これには `git reset HEAD file` も含まれます。unstage には `git restore --staged` を使ってください。`git checkout -- file`、`git stash create`、`git branch` による一覧表示、`git status`/`diff`/`log` は拒否されません。prefix matching では安全な Git 操作と危険なものすべてを区別できないため、最後の防御として commit guard も残ります。repository に限定された commit guard と異なり、shell prefix 拒否は一時 repository や無関係な repository を対象とする一致 command にも適用されます。

MCP 制限が filter するのは backend 起動前の workflow 提供 entry のみです。user-level backend MCP 設定と Cruise 独自 session tool は有効なままです。jcode では workflow または process 環境変数 `JCODE_HOOKS_DISABLED` で shell gate を無効化でき、hook の実行失敗時も fail-open になります。これらの制御は多層防御であり sandbox ではありません。prompt warning、reference-transaction hook、CAS rollback も引き続き適用されます。

Bubblewrap による隔離は `jcode-bubblewrap` feature を有効にした Linux build でのみ利用できます。通常の jcode 試行は daemon 起動時に `CRUISE_JCODE_BUBBLEWRAP=1` が設定された場合に要求し、workflow の `require_bubblewrap: true` はこの環境変数に関係なく要求します。Cruise は process ごとに一度、利用可否を probe します。下記の strict な混在列ルール以外では、feature がない build、Linux 以外の host、または probe の失敗時に、要求された attempt は隔離なしで実行され warning が表示されます。`command:` backend も許可され、隔離なしで実行され warning が表示されます。probe 成功後に実際の起動が失敗した場合は attempt が失敗します。隔離された各 attempt は専用 daemon を起動し、Git metadata を読み取り専用にします。`GIT_OPTIONAL_LOCKS=0` で `git status` / `git diff` / `git log` は使用可能。stage、commit、push はホストが行います。ホスト側で index を置換した場合、変更が見えるのは次の attempt です。共有 `jcode serve` には接続しません。

`require_bubblewrap: true` では、chain の由来が candidate object で、`steps.*.model` 解決後の実効候補に command backend を含む場合、より厳しい rule を適用します。Cruise はまず元の実効列を検証し、その後 command 候補を除外します。jcode 候補が残らなければ、backend 起動前に `InvalidStepConfig` で停止します。Bubblewrap を利用できない host では、どの backend も起動せず隔離理由で停止し、warning 付きの非隔離実行には戻りません。隔離の初期化に失敗した場合も、その理由で停止し、非隔離 process の起動や別候補への切替はしません。command 候補だけを指す `retry.fallback_chains` key は、暗黙に破棄せず明示エラーにします。

この strict rule は、SDK-only 列（object / scalar）、従来の単一 command、および jcode backend で非一致 override が混在列を単一 jcode model に縮退させる互換 case には適用しません。これらの経路は既存の warning fallback を維持し、`CRUISE_JCODE_BUBBLEWRAP=1` 単独では strict rule を選択しません。command default の混在列が単一 command に縮退した場合は strict のままです。組み込み after-PR の競合解消・CI 修復・レビュー prompt は `require_bubblewrap: true` を維持します。macOS など Bubblewrap を利用できない host でこれらの flag を有効にすると、workflow は PR を作成済みの状態で、最初の必須 follow-up step が agent を起動する前に停止することがあります。flag off で到達しない必須 step は workflow 全体の拒否理由になりません。


<a id="tool-less-non-interactive-planning"></a>
### tool を使わない（非対話）planning

SDK mode の planning は既定で session tool を使い、質問、plan の提出／修正を行います。

`interactive_planning: false` を設定すると、その動作を無効にします。planning prompt に対象 plan file path を埋め込み、agent に `plan.md` を直接書かせます。これは `command` backend と同じ方式です。完了後に `plan.md` を読み込み、file が作成されていなければ agent が捕捉した output を fallback として使います。

```yaml
interactive_planning: false   # tool-less, file-based planning
```

`--grill` には interactive planning flow が必要であり、`interactive_planning` が無効なら拒否されます。常に file-based の `command` mode ではこの field の効果はありません。candidate-level `command` を含む planning chain では `interactive_planning: false` が必要です。


<a id="mcp-servers-mcp_servers"></a>
### MCP server (`mcp_servers`)

省略可能な top-level `mcp_servers` map は、すべての jcode prompt run に MCP server を提供します。workflow prompt step（parallel child を含む）、`after-pr` step、planning turn、session title 生成、PR-description 生成が対象です。step-level override はありませんが、prompt の `disallowed_tools: [mcp]` または `["mcp:<name>"]` で workflow entry を除外できます。user-level MCP 設定には影響しません。呼び出された workflow の top-level `mcp_servers` は無視され、caller の設定が維持されます。

entry は MCP server の形式です。ローカル server では `type` を省略するか `type: stdio` を指定します。HTTP と SSE transport は非対応で、config validation error になります。`command` backend には MCP server を渡せません。

```yaml
sdk: jcode
mcp_servers:
  local_search:
    command: npx
    args: ["-y", "@example/search"]
```

MCP entry の値は Cruise の `{variable}` template 解決を受けず、そのまま渡されます。名前は空でない必要があり、ASCII 英数字、`_`、`-` のみ使用できます。`cruise` は予約済みです。stdio entry は空でない `command` が必要で、`url` や空でない `headers` は指定できません。未知の entry field は拒否されます。`command` backend に空でない `mcp_servers` map がある場合、validation error です。
