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
