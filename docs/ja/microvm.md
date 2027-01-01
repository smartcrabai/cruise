# MicroVM 隔離 (experimental)

MicroVM 隔離は `microvm-experimental` build feature の実験的な未完成機能です。release した build には含まれません。専用の試験環境で AWS 上を端から端まで動かした実績があります。検証済みの内容と未検証の内容はこのページの終わりにあります。

## 状態

`runner: microvm` は session の prompt step と command step を MicroVM 内で実行します。run ごとに launch を 1 つ起動し、driver が決着させ、結果は `refs/microvm/<session>/<launch>` として取り込まれます (launch ごとに 1 つの reference。re-run が前回の attempt と衝突しません)。pull request を作る run は、取り込んだ結果を公開します。host の worktree は最後まで base commit のままです。host に依存する step は run の開始前に[拒否されます](#拒否される-run)。

この経路は、AWS と VM の代役を使った test に加えて、AWS 上でも端から端まで検証しています。

## 設定

runner は、アプリ設定の最上位で指定します。`microvm` は `microvm-experimental` feature を含む build でだけ使えます。`microvm:` 節は operator の設定で、workflow からは設定できません。camelCase と snake_case のどちらの表記も受け付けます。

| キー | 意味 |
| --- | --- |
| `profile` | AWS CLI profile。省略時は既定の credential chain を使います。 |
| `region` | AWS region (例: `us-east-1`)。`runner: microvm` で必須です。 |
| `image_arn` | `cruise microvm build-image` で build した guest image の ARN。必須です。 |
| `image_version` | image の version。省略時は image の既定 version を使います。 |
| `egress_connector_arn` | 隔離された egress connector。外への経路も DNS もありません。必須です。 |
| `network.mode` | `limited` (既定): 組み込みの一覧と `allow`。`none`: 何も許さない。`full`: すべての公開 address と全 method。 |
| `network.default_domains` | 組み込みの allow 一覧を適用するかどうか。既定は `true`。 |
| `network.allow` | 追加の宛先。文字列は読み取り専用の host を指し、`{ host: ..., write: true }` はすべての method を許します。先頭の `*.` は subdomain を含みます。 |
| `network.max_request_mb` | 1 task の VM から外へ送れる合計 MB。既定は 10。 |
| `host_jcode` | host にある固定版 jcode v1.11.7 の絶対パス。省略時は `cruise install jcode` が管理する release を使います。 |
| `max_duration_secs` | VM 1 台の hard lifetime (秒)。既定 3600、最大 3600。 |
| `max_concurrent` | 同時に開いてよい launch 数 (`unknown` を含む)。既定 2。 |
| `monthly_budget_usd` | host 側の月次費用見積もりの上限 (USD)。AWS 費用の hard cap ではありません。 |

## MicroVM 内の step

**prompt step** は jcode を host で、その tool をすべて VM 内で実行します。jcode は固定版の v1.11.7 に限ります。digest は VM の起動前と jcode の起動ごとに検査し、`PATH` は探しません。`cruise install jcode` は常に最新の release を入れるため、それが新しい version なら v1.11.7 を GitHub release から入手して `microvm.host_jcode` を設定してください。retry と fallback model を含むすべての model attempt が同じ動きをします。VM を通らなかった tool があれば step は失敗します。

- provider の login は host に残ります。認証情報、環境変数、host のパスは VM に送りません。
- 使える tool は `bash`、`read`、`write`、`edit`、`apply_patch`、`agentgrep`、`batch`、`todo` です。model の `bash` は 1 回あたり最長 10 分で、foreground でだけ動きます。
- host にある jcode の MCP server、hook、skill は使いません。`AGENTS.md` は base commit のものを使います。
- `{plan}` は VM 内に置いた plan の複製のパスです。
- quality gate は VM 内で動きます。
- VM を変更した可能性がある attempt の後に、同じ prompt を送り直すことはありません。

**command step** に個別の時間上限はありません。終了するか VM の残り寿命が尽きるまで動きます。

最後の run が MicroVM だった session は、`runner: local` に戻した場合も、必ず最初の step からやり直します。

## pull request

run が成功すると、Cruise は取り込んだ結果を push し、draft の pull request を作ります。最後の run が MicroVM だった session では、現在の `runner` の設定に関係なく、WebUI と CLI の `Create PR` も同じ動きをします。結果を host に checkout することはなく、そのために Git の hook、filter、diff driver が動くこともありません。

- commit は利用者の Git identity を使い、run の base commit を親に持ちます。`refs/microvm/<session>/<launch>.pr` として残り、再試行では同じ commit を push します。
- title と説明は、workflow の model が plan と変更内容から tool なしで書きます。workflow に jcode の model がない場合、固定版がない場合、model が説明を返さない場合は、session の title を使います。
- CI 設定を変更した run は停止します。対象は `.github/` 以下と、`.gitlab-ci.yml`、`.gitlab/ci/`、`.circleci/`、`.buildkite/`、`Jenkinsfile` など他の CI service のファイル (どの directory にあっても) です。何も push しません。その変更は自分で行ってください。
- 変更がない run は pull request を作りません。

## operator command

`cruise microvm` で operator command を実行します。`doctor` と `status` は読み取りだけを行います。

- `doctor`: 設定、host の jcode、認証情報、image、権限を読み取りだけで確認します。
- `build-image [--append FILE] [--tag TAG]`: 手元の Docker daemon で `linux/arm64` の guest image を build します。既定の tag は `cruise-microvm-guest:latest` です。`--append` は repository の guest image Dockerfile の後ろに指示を追加します。
- `status`: 記録されているすべての launch と費用見積もり、および record に属さない稼働中の VM を表示します。
- `reap`: 開いている launch を照合し、ledger が所有する VM や説明できない VM を終了させます。
- `allow HOST [--write]`: egress の宛先をアプリ設定に追加します。`--write` はすべての method を許します。
- `network`: 有効な egress 規則を表示します。
- `close LAUNCH_ID --confirm LAUNCH_ID`: VM を確認できない launch を解放します。record は終了証明なしで閉じられ、その事実は ledger に残ります。生きた driver が launch を保持している間は拒否します。確認には launch ID を正確に繰り返す必要があります。

## 拒否される run

admission は workspace を作る前に run の形を検査します。対応できない機能はすべて一度に理由付きで挙げます。次を使う run は拒否されます。

- `devin` または `command` backend (step 単位の指定と fallback を含む)。model または command が MicroVM の外で動くため。
- `current-branch` workspace mode。MicroVM の run は base commit の複製で作業するため。
- `exec` mode。local worktree を必要とするため。
- after-pr step、または既存の pull request を対象とする run。local worktree と CI の待ちを必要とするため。
- 添付ファイル。host に残るため。
- Cruise Manager の task。Manager は local worktree を統合し、host 上の model が task の失敗理由を読むため。
- feature evidence。local worktree を操作するため。
- workflow または prompt step の `env`。host の command 環境に届いてしまうため。
- workflow の `mcp_servers`。host 上で動くため。
- `advisor` step と `computer_use`。host 上で動作するため。
- `disallowed_tools` の shell rule。VM では適用されないため。
- `parallel` block 内の prompt step。model の tool 呼び出しは 1 回で最長 10 分動き、VM はそれが終わるまで並行する step に応答しないため。command step だけの `parallel` block は使えます。
- `when.exists`。host のファイルを読むため。
- `option` step。host 上の user の選択を待つため。

## 通信規則

隔離環境の program は、手元の proxy 経由でだけ network に出られます。既定では、決まった source host と package registry からの読み取りだけを許し、他は HTTP 403 と `x-deny-reason` header で拒否します。名前を解決できない場合は HTTP 502 です。

task ごとの送信量上限は 10,000,000 byte です。名前を解決する前に計上するため、解決に失敗した request も数えます。

## Go: `go_checksum_db`

既定の規則は、`proxy.golang.org` から主要な module prefix の download だけを許します。新しい module の検証に使う Go checksum database の route は拒否するため、`go.sum` に無い module の download は次の出力で失敗します。

```text
cruise: the default microVM egress rules do not let Go verify against the Go checksum database, so go.sum must already list every module that is downloaded. Run `go mod tidy` outside the microVM and commit go.sum.
```

隔離環境の外で `go mod tidy` を実行し、`go.sum` を commit してから task を実行し直してください。

## AWS のリソース (Terraform、未適用)

`deploy/aws/terraform` は実験的機能の AWS 側を定義します。DNS と経路を無効にした隔離 VPC、空の security group、network connector とその operator role、image build role、非公開の artifact bucket、run 用と image build 用に分けた IAM policy、任意の月次 budget です。`deploy/aws/image/Dockerfile` は guest image を build します。

利用者の account と region で apply してください。module には既定値がなく、provider は他の account を拒否します。

```sh
cd deploy/aws/terraform
terraform init
terraform apply -var account_id=123456789012 -var region=us-east-1 \
  -var 'caller_role_names={run=["cruise-run"],image_build=["cruise-image-build"]}'
```

module が作る image 名は既定で `cruise-guest` です (`-var image_name=...` で変更)。run と build の policy はこの名前だけを許可します。role または user を run と image-build の両方に入れることはできません。

run policy は task を起動する principal に、image-build policy は image を build する principal にだけ付けてください。run policy は `iam:PassRole` を与えません。image-build policy は image builder role に対する `iam:PassRole` だけを与えます。module は VM 用の execution role を作りません。同じ principal の他の policy が `iam:PassRole` を与えている場合があるため、必要なら専用の principal、permissions boundary、明示的な deny を使ってください。いずれも AWS 上では未検証です。

budget (`-var budget_limit_usd=10 -var 'budget_notification_emails=["you@example.com"]'`) は通知だけです。`Project` の cost allocation tag で絞り込み、そのタグを Billing で有効化する必要があります。この module は実行時に作られる MicroVM や image に tag を付けないため、それらの費用は計上されないことがあります。費用の上限にはなりません。

repository の root で guest image を build します。

```sh
docker build --platform linux/arm64 -f deploy/aws/image/Dockerfile .
```

image には `microvm-experimental` で build した `cruise-runtime` の guest agent と、arm64 用 jcode v1.11.7 が入ります。jcode の archive と binary は `tests/fixtures/microvm_isolation/jcode.sha256` で検査します。builder image は digest で固定しています。

image の entrypoint は in-VM endpoint `cruise-runtime internal microvm-serve`（port 8080）です。endpoint は次を提供します。

- `GET /identity` は launch nonce を返します。nonce は `POST /run` lifecycle hook の body です。
- `GET /tunnel` は WebSocket の session 1 つに upgrade します。binary message が guest agent の stdin と stdout になります。1 つの VM が扱う session は 1 つだけで、2 つ目は HTTP 409 になります。
- endpoint は auth token を検査しません。検査は platform の ingress が行うため、endpoint には他の経路から届かないようにします。

各 session の guest agent は、新しい PID・network・mount namespace の PID 1 として動きます。network は loopback だけで、endpoint の listener と secret には届きません。その後 agent は uid 10001（capability なし）に落とします。
agent と worker は non-dumpable に設定され、namespace 全体の seccomp filter が `ptrace`・`process_vm_readv`・`process_vm_writev`・`pidfd_getfd` を拒否するので、model のコマンドはどちらの process も読めません。worker の binary は mode 0711 で、起動するコマンドの exec を越えても non-dumpable のままです。session が終わるとき、namespace の PID 1 は launcher の process group より先に pid で kill されるので、`setsid` で group を離れた子も生き残れません。


host 側は `cruise internal microvm-connect --config <file>` です。endpoint の `wss://` URL に `X-aws-proxy-auth` header で token を付けて接続し、自分の stdin と stdout を WebSocket で中継します。bridge はこれを guest command として起動します。command file の argv は絶対パスで、`["<cruise の絶対パス>", "internal", "microvm-connect", "--config", "<config の絶対パス>"]` です。config は JSON object `{"url": "...", "token": "..."}` で、mode 0600、bridge を実行するユーザーの所有にします。token は argv に現れません。

制限:

- endpoint は namespace が必要なため root で動きます。そのため image は非 root の `USER` では動きません。実行には `CAP_SYS_ADMIN`、`CAP_NET_ADMIN`、`CAP_SETUID`、`CAP_SETGID`、`CAP_SETPCAP` が必要です。
- agent は非 root で動くため、proxy の CA を system trust store に入れません。CA の環境変数を無視する tool は proxy の証明書を拒否します。
- arm64 のみです。

## AWS で検証済み

上記の image と試験環境で AWS 上を端から端まで実測しました (2027-01-01)。

- task の workflow が VM 内で動きます。入力は pack で届き、結果は host に取り込まれ、host の worktree は最後まで base commit のままです。
- workload のコマンドからの直接の egress は、TCP、UDP 53 (VPC resolver 含む)、DNS、IPv6、instance metadata のすべてで塞がれています。許可 host への relay は通り、未許可の host は HTTP 403 になり、拒否は host 側にも見えます。
- workload の namespace 内の姿勢: uid 10001、capability はすべて空、`no_new_privs`、seccomp filter あり、network は loopback のみ、vsock は開けません。
- 上限を超えた launch は driver の打ち切りで interrupted になり、その後 VM は終了します。AWS 自身も最大寿命を強制します。platform が起動した VM は "MicroVM exceeded maximum lifetime." で終わります。接続されない VM は仕様どおり 900 秒の idle で suspend し、約 60 秒後に終了します。
- SIGKILL で殺した daemon は VM を残し、再起動した daemon の reconciler が孤児を終了します。client を中断すると VM はすぐ終了します。
- 1 分の auth token は効きますが、余裕があります。実測では mint の 61 秒後は HTTP 200、181 秒後は HTTP 403 でした。AWS の公式資料に猶予の記載はありません。漏れた token の寿命は、期限ではなく期限に数分を足したものとして扱ってください。token は 1 つの VM の endpoint と port に限られ、host にだけ存在し、VM とともに消えます。

## AWS で未検証

次は確かめていません。主張しないでください。

- VM の root namespace の中。platform には shell 経路がないため、endpoint の process、そのメモリ保護、PID 1 の kill の順序は観測していません。上の姿勢の検査は workload の namespace の内側だけです。
- session の WebSocket が token の失効を越えて生きるか。構造上観測できません。cruise は session より長い token を発行するためです。
- logging を設定しないとき VM の出力がどこへ行くか。
- IAM の細部。connector を指定しない `RunMicrovm` が `INTERNET_EGRESS` を既定にするかと `lambda:PassNetworkConnector` の検査、`GetMicrovm`・`TerminateMicrovm`・`CreateMicrovmAuthToken` が image ARN と VM ARN のどちらで認可されるか (policy は image ARN)、`NO_INGRESS` の指定の要否、connector operator role の trust policy。試験環境はより広い operator policy で動かしたため、module の policy そのものは未検証です。
- 別の VM や port 用に発行された token が拒否されるか。token なしと不正な形は拒否されますが、正しい他の token は試していません。
- 本番利用の前の、operator による人手の点検。

以前の検査: mock provider に対する `terraform fmt`、`validate`、`test` (AWS 認証情報なし)。endpoint と host relay は実際の binary を特権 Linux コンテナで動かし、worker の代役を使って、guest の隔離検査が namespace の内側で通ることを確かめました。
