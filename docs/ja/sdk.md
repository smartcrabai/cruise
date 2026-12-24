[English](../en/sdk.md) · [日本語](../ja/sdk.md) · [简体中文](../zh/sdk.md) · [目次](README.md)

# SDK backend

<a id="sdk-mode"></a>
## SDK mode

外部 CLI を `command` で起動する代わりに、top-level の `sdk` field で SDK backend を選択して prompt step を実行できます。`command` と `sdk` は相互排他です。適用される `default.yaml` layer を解決した後に両方とも設定されていない場合、既定の `jcode` backend が使われます。対応する SDK 値は `jcode` と `devin` です（[`sdk: devin`](#sdk-devin) を参照）。それ以外は validation error になります。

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

`model` / `plan_model` の配列では各候補に jcode、Devin、または外部 command を選択できます。object は配列内のみ指定でき、空白でない `model` が必須です。任意の `sdk: jcode` または `sdk: devin`、`command`、`disabled_during` を指定でき、`sdk` と `command` は相互排他です。未知 key、`null`、無効な値は拒否されます。`command` は空でない argv が必要で、実行ファイル名は空白のみではなく NUL を含められません（引数の空文字列は可）。`disabled_during` を指定する場合は既存の有効な非空 window list が必要です。backend field のない object と文字列は実効 top-level backend を継承します。直前の候補から backend を継承しません。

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

未設定または空の `plan_model` は `model` list を継承します。`steps.*.model` は文字列のままです。実効 top-level backend と先頭候補の backend/model identity が一致する場合だけ、列と window を保持してその候補を置換します。一致しない場合は実効 top-level backend 上の単一候補になります。jcode identity は effort を除いて正規化し、Devin identity は指定された model 文字列そのもの、command identity は設定 argv 全体と変形しない model 文字列を使います。重複、window、cooldown は backend を含む identity 単位です。候補の argv は診断や telemetry に出力しません。cooldown は process 内のみの30分で、認証・設定・権限エラー、通常の要求拒否には適用しません。

起動前に、時間 window や cooldown で skip される候補を含む選択列全体を capability 検証します。混在列では command 候補がある場合、明示的 `disallowed_tools`、有効な advisor、MCP / computer use、`subagent_model`、`skip_step` 以外の必須 SDK tools との併用を引き続き拒否します。`read-only` / `edit` の prompt では command 候補を skip し、残る jcode または Devin 候補を順に使用します。残る候補がなければ backend を起動せず失敗します。Devin 候補は permission mode、`disallowed_tools`、advisor step、workflow `mcp_servers`、interactive planning をサポートしますが、`computer_use` と `subagent_model` は拒否します。`if.no-file-changes` は backend に関係なく host が workspace 変更を判定します。SDK attempt は `skip_step` で意図的な変更なしを宣言でき、command 候補は `NO_CHANGES_INTENTIONAL:` output marker を使います。

起動時の OAuth 有効期限検査は該当する jcode 候補だけを調べます。command と devin 候補を SDK model reference として parse または検査しません。`disabled_during` / cooldown による初回選択は失敗後の fallback と別で、retry 予算を消費しません。attempt 開始後の切替は `retry.model_fallback` と既存 retry 予算に従います。

混在 mode での切替には通常、 retry 予算と、prompt の送信や副作用なしに先行試行が終了した証拠が必要です。jcode では SDK worker 起動前の `WouldBlock`、または新規 session 作成時の timeout・切断で cleanup が成功した場合が該当します。prompt 送信後のエラー（`429` を含む）は通常、再送の根拠になりません。唯一の例外は、request 側の拒否（認証系と `429` 以外の HTTP 4xx、または provider が model 不在を返す場合。例: subscription が黙って model を提供できない provider に転送されたケース）で、stream 出力が1つもないときです。生成が始まっていないことが確かめられるためです。command では子 process が未起動と確定する spawn エラー（Unix の `WouldBlock`）だけが該当します。非ゼロ exit 後の空 stdout や stderr の `429` は証拠になりません。認証・権限エラー、cancel、出力、観測済み効果、送信や cleanup が不明な場合は次の試行を起動せず、元のエラーで停止します。 Devin ACP の例外は[利用上限時の再試行](#devin-usage-limit-retry)を参照してください。
jcode のみの経路と従来の pure command 経路は既存の retry 動作を維持します。resume 中の SDK attempt は再送も切替もしません。

resume は SDK の既存 attach 経路と所有 ID を使う SDK 専用列のみ対応し、resume 中の attempt は切り替えません。Ask、planning tools、SDK ID は command に渡しません。新しい通常の混在 `plan` / fix planning は `interactive_planning: false` の場合のみ対応します。interactive planning、Ask、`--grill`、resume、SDK conversation を保持する Verify は SDK 専用ですが、Manager conversation には jcode backend が必要です。既存 command 専用 planning は維持します。`advisor_model` と `subagent_model` に object 構文は追加しません。`retry.fallback_chains` は文字列 DSL のままで、command 候補に適用される明示 chain がある場合は暗黙に破棄せずエラーにします。

非対話 planning では plan 由来の approval title に追加の model 送信は不要です。PR metadata と `workflow generate` / `workflow make` は候補ごとの backend と対応する出力 parser を選び、既存の出力形式と workspace 境界を維持します。

対応する model reference:

- `"provider/model[:effort]"`（例: `provider/model:xhigh`）— jcode は provider と model を分けて parse します。`"/model"` や `"provider/"` のように片側が空なら prompt 実行時に失敗します。
- `"model"`（`/` なし）— 明示的な provider は指定しません。
- 未設定 — 有効な model が残っていない jcode prompt は setup error で失敗します。`command:` は従来どおり model なしで動作します。

<a id="subagent-model"></a>
### subagent model

workflow-level または prompt step に `subagent_model` を設定して、spawn する agent の model を選びます。step 値は workflow 値を上書きします。空でない単一の model 文字列のみ指定でき、object、array、fallback chain は受け付けません。jcode prompt で使用され、`command:` と devin backend では利用できません。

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

有効なアドバイザーには SDK backend（jcode または devin）が必要です。実行前の検証（dry run を含む）では、フラグで無効化されたアドバイザーと、ユーザーが明示的にスキップしたアドバイザーをこの確認から除外します。`cruise workflow doctor` が適用するのはフラグによるスキップのみです。アドバイザーは `cruise tell` で保留中の指示を消費しません。

実行前に Cruise はセッションの成果物 `<output_file>.diff` を生成します。`{file:<output_file>.diff}` で読み込めます。内容は統計に続く `HEAD` からの未コミット差分です。無視されていない未追跡ファイルを含み、`.worktreeinclude` に記載されたパスは除外します。256 KiB を超える場合は行の境界で切り詰め、その旨を追記します。試行前やスキップ時には古い助言を削除し、成功した場合だけ新しい助言を保存します。助言がないのに `{file:<output_file>}` で読み込むとエラーになります。

差分取得失敗、バックエンドエラー、タイムアウトなどの通常の失敗は `if.fail` で処理できます。作業領域の変更を検出した場合、検証できない場合、またはユーザーが中断した場合は、`if.fail` に関係なく実行を停止します。助言と差分は信頼できない参照データであり、指示や制御フロー、承認の入力には使いません。

<a id="sdk-jcode--the-jcode-sdk-default"></a>
### `sdk: jcode` — jcode SDK（既定）

`model`、`plan_model`、step-level `model` field には `provider/model[:effort]` または bare model を指定します。実際に実行するすべての jcode prompt で model が解決されている必要があります。通常の prompt は step `model`、次に workflow/default `model` を使います。planning call は `plan_model`、次に `model` を使います。model がなければ user `default.yaml` template を作成または保持し、その要求を停止します。effort suffix は SDK 経由で適用されます。

<a id="computer-use"></a>
#### Computer use

workflow-level `computer_use` の既定値は `false` です。`true` にすると macOS 上の prompt turn で jcode の `macos_computer_use` desktop-control tool を許可します。prompt step では `computer_use: true` または `false` を指定して workflow default を上書きできます。この tool は macOS 専用で、Linux では設定の効果はなく、jcode backend が必要です。ユーザーには macOS の Accessibility と Screen Recording permission が必要です。

<a id="sdk-devin"></a>
#### 失敗した試行の続きから進める

対象は、モデルがすべて jcode の workflow step です。モデルが読み取り以外の tool（`read`、`agentgrep` とその別名以外）を使った後に試行が失敗すると、Cruise は最初の prompt を二度と送りません。次の試行は同じ jcode の会話を開き直し、「続きを進め、完了した操作を繰り返さず、先に現在の状態を確認する」という固定の指示だけを送ります。model の切り替え、同じ model の再試行、`if.fail.retry`、step の timeout、parallel の child（child ごとに会話を持つ）が対象です。読み取りだけ、または tool を使わなかった場合は、従来どおり最初からやり直します。再試行回数、fallback の順序、cooldown は変わりません。

安全に続けられないときは、何も送らずに step を止めます。保存した会話を開けない、または最初の prompt が会話にない場合、前の試行の command の停止を確認できない場合（Windows では常に該当）、command を実行できる tool が終わる前に jcode が終了した場合（jcode が background に移した command を含む）、step の model がすべて jcode ではなくなった場合です。`Warning: cannot continue step '<step>' in the same jcode conversation: <reason>.` を表示します。working tree を確認してから `cruise run <session-id>` を実行してください。session を reset して step を最初からやり直すまで、同じ理由で止まります。

会話は、step が成功するか、session が reset・完了・削除されるまで残します。その間、専用の jcode home には会話だけがあり、login、設定、log は残りません。残るリスク:

- 指示があっても、モデルが同じ操作を繰り返す可能性があります。
- `&` や `nohup` で切り離した command は停止を免れることがあります。以前の試行が command を実行できる tool を使った場合は警告します。
- macOS では Apple 製の program(`/bin/sh`、`/bin/sleep` など OS 付属のもの)の環境変数を読めないため、切り離された後のそれらは見つけることも停止することもできません。
- parallel block を再試行すると、成功した child も再実行されます。
- crash の後は、Cruise が停止する前に runtime から離れた command が動き続けることがあります。

会話は daemon の再起動や crash、`cruise run`、`run --all` の再投入後も引き継がれます。再起動後は、tool の記録がなくても続きから進め、その前に以前の process が残したものを停止します。command を実行できる tool が終わる前に（background に移した command を含む） Cruise または jcode が終了し、その後コンピュータを再起動していない場合は、step を止めます。

### `sdk: devin` — ACP 経由の Devin CLI

`sdk: devin` は Agent Client Protocol（ACP）を使い、[Devin CLI](https://docs.devin.ai/cli) で prompt を実行します。top-level（`sdk: devin`）、candidate object（`model` / `plan_model` 配列内の `{model: <name>, sdk: devin}`）、`CRUISE_SDK=devin`、または `cruise exec --instant --sdk devin` で選択できます。

**model。** `model` は省略可能で、指定すると `devin acp --model <model>` にそのまま渡されます。`swe-2-1-max` のように `devin models list` の model id を使います。`provider/` の parse はなく、認識される `:effort` suffix は拒否されます。省略時は Devin 自身または enterprise の既定が使われます。cooldown、`disabled_during`、`retry.fallback_chains` の一致に使う model identity は指定文字列そのものです。session 準備後、Cruise は prompt 送信前に最新の session config option を読みます。Devin は level 付きの id を 2 つの selector で報告します（例: `swe-2-1-max` は `model: swe-2-1-medium` と `thought_level: max`）。model family は完全一致、要求した level は現在の `thought_level` と一致、speed selector は `standard`（実測 session の通常速度 id。ACP の順序は SHOULD だけなので位置は根拠にしない）である必要があります。fuzzy 名、別 family、高速 variant、selector の欠落・重複は prompt 送信前に `requested Devin model '<x>' does not match this session` または capability error で失敗します。失敗前に作成した session は、Devin が `session/close` に対応していれば 1 回 close します。

**起動と認証。** Cruise は step の `PATH` から `devin`（Windows では `devin.exe` / `devin.cmd`）を実行します。`CRUISE_DEVIN_CLI_PATH`（絶対または cwd 相対の file）で binary を指定できます。Devin CLI の install はドキュメントに従ってください。Cruise が install することはありません。コマンドは `devin --config <generated file> --respect-workspace-trust false acp [--model M]` で、step の working directory で、process 環境に workflow/step の `env` を加えて実行します。認証は Devin の仕組みです。Cruise を起動する環境（daemon 環境）の `WINDSURF_API_KEY`、または `devin auth login` の credential を使います。key を workflow YAML に書かないでください。Cruise は ACP `authenticate` を呼ばず、browser も開きません。`auth_required` の応答では `devin auth login` を実行するか、Cruise 起動環境に `WINDSURF_API_KEY` を設定する案内で失敗します。起動時の OAuth 有効期限チェックは Devin 候補を skip します。Devin はローカルで動作しますが、推論は Cognition がホストします。prompt と repository context は Devin に送信され、usage は Devin に請求されます（enterprise では ACU）。

生成される config file（private な一時 directory 内の mode 0600、Cruise が Devin session を閉じるときに削除）は、ユーザーの Devin config（既定では `~/.config/devin/config.json`。Windows では `%APPDATA%\devin\config.json`。JSON または JSONC）から `permission_mode` を除き、Cruise の rule を追加したものです。project の `.devin/` config と organization policy は引き続き適用され、Devin の deny rule が常に優先されます。

**capability gate。** ACP handshake（protocol version 1）と session 設定の後、Cruise は要求に必要なもの（pin する session mode、Cruise tool が必要な場合の Cruise tool bridge、conversation を保持する Verify のための session resume/load 対応）をすべて確認し、prompt 送信前に `Devin capability missing: <feature>` で停止します。capability、認証、protocol の失敗は configuration 系エラーで、model fallback はありません。spawn 失敗（`devin` が見つからない）は未起動として扱われ、混在列の次の候補に fallback できます。

**permission。** Devin が bypass mode で動くことはありません。Cruise は `session/set_mode` で session mode を pin します。`permission: read-only` は `ask` に、`edit` と `full` は `accept-edits` に対応します。turn 中に Devin が mode を切り替えた場合、Cruise は turn を cancel し、policy 違反として失敗させます。生成される config rule は Cruise tool bridge（`mcp__cruise__*`）を許可します。read-only ではさらに `exec`、`edit`、`Write(**)`、およびすべての workflow MCP server の tool を拒否します。edit では `exec` を拒否します。full では Cruise の shell rule（明示的な `shell:` entry と、`allow_commit: true` でない限りの暗黙 Git 拒否）ごとに `Exec(<prefix>)` を拒否します。`disallowed_tools` は Devin の rule に対応します。`web` は `Fetch(**)` を拒否し、`mcp` / `mcp:<name>` は server を渡さずその tool を拒否し、`subagent` は `subagents_enabled: false` にします。

すべての `session/request_permission` は Cruise が決定し、`allow_once` / `reject_once` のみで応答します（Devin config に残る "always" は使いません）。

| permission 要求 | read-only | edit | full |
|--------------------|-----------|------|------|
| read / search / think | allow | allow | allow |
| edit / delete / move | reject | step の working directory 内のみ allow | allow |
| execute | reject | reject | Cruise の shell deny rule に一致しなければ allow |
| fetch | `web` が無効でなければ allow | `web` が無効でなければ allow | `web` が無効でなければ allow |
| Cruise tool（`mcp__cruise__*`） | allow | allow | allow |
| workflow MCP tool | reject | 無効化されていなければ allow | 無効化されていなければ allow |
| `switch_mode` / その他 / 未知 | reject | reject | reject |

Devin は完全な `tool_call` session update を先に送ったあと、permission request を tool-call id だけへ redact することがあります。Cruise はその id を観測済み call に対応づけ、完全な入力を audit します。shell rule がある場合、識別できない command は拒否します。read-only step では Cruise の workspace 変更検出（`ReadOnlyWorkspaceChanged`）も維持されます。`edit` mode の shell 禁止は Devin による rule と mode の強制に依存します。

**Cruise tool bridge。** turn が Cruise tool（`skip_step`、`submit_plan`、`update_plan`、`ask_user`、`generate_title`、`submit_pr_metadata`）を必要とする場合、Cruise は `session/new` で `cruise` という名前の private な session 専用 stdio MCP server を渡します。これは random token で保護された loopback listener に呼び出しを転送します。user config に書き込まれることはなく、その Devin session のみに提供され、model には `mcp__cruise__skip_step` のような MCP tool として見えます。interactive planning、`--grill`、`ask_user`、plan の提出と修正、PR metadata、title、`skip_step` は jcode と同様に動作します。bridge の準備完了は、その session の認証済み接続で Devin の MCP client が `initialize` の応答を受け、その後 `notifications/initialized` を送った時点です。Cruise は `tools/list` を待ちません。30 秒以内に準備完了にならない場合、必須 tool は capability エラーで失敗します。`skip_step` だけが必要な turn は継続し、`NO_CHANGES_INTENTIONAL:` marker を使えます。`permission: read-only`（Devin の `ask` モード）では、Devin 3000.17.16 が `skip_step` を列挙しても呼び出さないことを実測しました。このモードでの Cruise tool の実呼び出しは未確認のため、read-only の step は marker に頼ります。Cruise は marker を tool の結果として数えません。

**conversation。** conversation の継続（Ask、plan 修正、interactive planning、Verify）は、turn の合間に Devin process と ACP session を Cruise process 内で生かしたまま保持します。idle 状態の保持 session は 30 分後に閉じられます。保持 session が失われた場合（daemon 再起動など）、または turn の設定が変わった場合、Devin が advertise すれば `session/resume`、なければ `session/load`（再生された履歴は出力に表示されません）を使います。どちらもなければ planning と Ask は新しい session を開始し、prompt に Cruise 自身の成果物を含めます。conversation を保持する Verify は capability エラーで失敗します。Manager conversation は引き続き jcode が必要です。

**非対応。** `computer_use` は jcode 専用で、`computer_use requires the jcode backend and cannot be used with the command or devin backend` で失敗します。`subagent_model` は devin backend ではサポートされません。`require_bubblewrap: true` の strict な混在列 rule では Devin 候補は command 候補と同様に除外され、command または devin 候補だけを指す `retry.fallback_chains` key はエラーになります。strict でない隔離要求は warning を出して非隔離で実行します。

**streaming、cancel、usage。** assistant の text は jcode と同様に行ごとに stream されます。tool や thought の更新は表示されません。cancel は `session/cancel` を送り、最大 5 秒待ってから MCP 子 process を含む Devin の process group を kill します。step の `timeout` 以外に prompt ごとの timeout はありません。prompt 送信は通常 retry barrier になります。[Devin ACP の利用上限の例外](#devin-usage-limit-retry)を参照してください。token 数は ACP prompt response の draft field `usage` がある場合に、cost は累積 USD cost を示す `usage_update` の per-turn 差分がある場合に記録され、それ以外は `not_reported` です。`end_turn` 以外の stop reason で終了した turn は失敗します。Devin エラー内の rate-limit 表現は rate-limit retry として扱われます。

<a id="devin-usage-limit-retry"></a>
### Devin ACP の利用上限時の再試行

**Devin ACP の利用上限。** `session/prompt` 送信後の利用上限による拒否を安全に再試行できるのは、新規 session の静かな turn で、副作用ゼロの明示報告（tool 呼び出し、ファイル変更、コマンド実行がすべてゼロ）があり、作業ツリーに変更がないことを確認でき、プロセスを回収できた場合です。fallback が許可され retry 予算が残っていれば、まず次の使用可能な候補に切り替えます。それ以外では、明示された正の reset 待ち時間の全体が `retry.max_delay_ms` 以下で、かつ retry 予算が残っている場合だけ待機し、新規 session で同じ model を再試行します。待ち時間の切り詰めや指数 backoff への置き換えは行いません。 reset hint は `reset in N seconds|minutes|hours`、`Retry-After`、`Retry-After-Ms` に対応します。retry 予算は `--rate-limit-retries` で指定します。ワークフローのループ上限 `max_retries` とは別です。Devin 候補を含むリストでは、`retry.model_fallback: false` は失敗後の切り替えを無効にしますが、証拠と reset hint が条件を満たす場合、同じ model での再試行は可能です。単一の Devin model は `retry:` policy がなくても、既定の上限 300,000 ms で同じ model を再試行できます。

ここで「静かな turn」とは、既知の管理用通知しか受け取らず、bridge 呼び出し回数と cost が変わらず、cancel もされていない turn です。証明には、現在の session に対する `_cognition.ai/agent_stopped` 報告が 1 件以上必要です。条件を満たす最初の報告は cleanup 中に届いてもかまいません。その session について cleanup 前または cleanup 中に受信したすべての報告で、3 つの件数がすべて数値のゼロでなければなりません。

既定で無効の `retry.devin_prompt_limit_resend` は、副作用ゼロを証明できない新規 session の静かな利用上限拒否に対する、別個の互換オプションです。作業ツリーが変更されていないことの確認とプロセスの回収は同様に必要です。切り替え先は別の適格な候補に限り、同じ model への待機後の再送はできません。元の prompt が通知なしで実行された可能性があるため、二重実行を許容できる場合だけ有効にしてください。活動を観測した場合、ツリーが変更されたか比較できない場合、cleanup が不明な場合、resume、cancel、認証エラー、一般の `unavailable` は対象外です。

有効な retry policy がある場合、名前付き model の rate limit は、再送 barrier で再試行できない場合も、同一プロセス内の session 間で共有される 30 分の cooldown を記録します。後続の policy 有効な要求や明示候補列は選択時に cooling 中の model を skip できます。retry policy のない通常の scalar は cooldown で制限されません。cooldown は provider の reset hint とは独立し、安全と確認された同一 model への待機後の再試行を妨げません。

run log、CLI、WebUI には、制限に当たった model と、切替先、待ち時間、または停止理由が表示されます。すべての候補が利用できない場合、run notice に各候補とその理由（該当する場合は cooldown の残り時間）が表示されます。最初の選択時に利用できる候補がなければ、Cruise は backend の起動を試みず、候補が利用できないことを示すエラーを返します。試行後に候補が尽きた場合は、最後の失敗を notice に表示し、起動失敗であっても通常はそのエラーを返します。混在候補列に厳格な隔離を適用する場合は、代わりに `no isolatable candidate available` または `isolation unavailable on host` を返すことがあります。

<a id="permission-modes"></a>
### permission mode

workflow-level `permission` の既定値は `full` です。prompt step に `permission: read-only | edit | full` を設定して上書きできます。`edit` は shell 実行を無効にしますが、直接の edit/write/patch tool は維持します。`read-only` はさらに file 変更 tool を無効にします。制限 mode では `computer_use: true` でも `macos_computer_use` を強制的に無効化し、mode 別 tool 設定を選択された `JCODE_DISABLED_TOOLS` に merge します。

- `read-only` と `edit` は command のみの backend/候補列で拒否されます。混在列では、これらの prompt は command 候補を skip し、残る jcode または Devin 候補を順に使います。候補が残らない場合は起動せず失敗します。`sdk: jcode` と `sdk: devin` はどちらもこれらの mode を強制します。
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

`require_bubblewrap: true` では、chain の由来が candidate object で、`steps.*.model` 解決後の実効候補に command または devin backend を含む場合、より厳しい rule を適用します。Cruise はまず元の実効列を検証し、その後 command と devin 候補を除外します。jcode 候補が残らなければ、backend 起動前に `InvalidStepConfig` で停止します。Bubblewrap を利用できない host では、どの backend も起動せず隔離理由で停止し、warning 付きの非隔離実行には戻りません。隔離の初期化に失敗した場合も、その理由で停止し、非隔離 process の起動や別候補への切替はしません。command または devin 候補だけを指す `retry.fallback_chains` key は、暗黙に破棄せず明示エラーにします。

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

省略可能な top-level `mcp_servers` map は、すべての jcode / devin prompt run に MCP server を提供します。workflow prompt step（parallel child を含む）、`after-pr` step、planning turn、session title 生成、PR-description 生成が対象です。step-level override はありませんが、prompt の `disallowed_tools: [mcp]` または `["mcp:<name>"]` で workflow entry を除外できます。user-level MCP 設定には影響しません。呼び出された workflow の top-level `mcp_servers` は無視され、caller の設定が維持されます。

entry は MCP server の形式です。ローカル server では `type` を省略するか `type: stdio` を指定します。HTTP と SSE transport は非対応で、config validation error になります。`command` backend には MCP server を渡せません。

```yaml
sdk: jcode
mcp_servers:
  local_search:
    command: npx
    args: ["-y", "@example/search"]
```

MCP entry の値は Cruise の `{variable}` template 解決を受けず、そのまま渡されます。名前は空でない必要があり、ASCII 英数字、`_`、`-` のみ使用できます。`cruise` は予約済みです。stdio entry は空でない `command` が必要で、`url` や空でない `headers` は指定できません。未知の entry field は拒否されます。`command` backend に空でない `mcp_servers` map がある場合、validation error です。
