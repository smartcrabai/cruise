# MicroVM 隔離 (experimental)

MicroVM 隔離は `microvm-experimental` build feature の実験的な未完成機能です。release した build には含まれず、AWS ではまだ動きません。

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

AWS 上で未検証の未決事項。isolation を主張する前に AWS で必ず確認してください:

- connector を指定しない `RunMicrovm` が `INTERNET_EGRESS` を既定にするか、その既定に対して `lambda:PassNetworkConnector` が検査されるか。既定が `INTERNET_EGRESS` で権限が検査されない場合、run policy は隔離 connector を省いた起動を止めません。条件キーは仮定していません。
- `GetMicrovm`、`TerminateMicrovm`、`CreateMicrovmAuthToken` が image ARN と VM ARN のどちらで認可されるか。policy は image ARN を使っています。
- run で `NO_INGRESS` の指定が必要か、build が `/aws/lambda-microvms/<image 名>` に書くか。
- connector operator role の trust policy と IAM action 全体。

まだ使えないもの: `cruise microvm build-image` と `cruise microvm doctor` の command、MicroVM での task 実行です。それまでこの節の手順で task は起動しません。

この変更で行った検査: mock provider に対する `terraform fmt`、`validate`、`test` です (AWS 認証情報なし)。Dockerfile は一度も build していません。AWS へは何も適用していません。
