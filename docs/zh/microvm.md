# MicroVM 隔离 (experimental)

MicroVM 隔离是 `microvm-experimental` 构建 feature 下的实验性未完成功能。发布版本不包含它，也还不能在 AWS 上运行。

## 网络规则

隔离环境中的程序只能经由本机上的代理访问网络。默认只允许从固定的源码主机和软件包仓库读取，其余请求以 HTTP 403 和 `x-deny-reason` 响应头拒绝。无法解析的域名返回 HTTP 502。

每个任务的请求字节上限为 10,000,000。请求在域名解析之前计费，因此解析失败的请求也计入。

## Go：`go_checksum_db`

默认规则只允许从 `proxy.golang.org` 下载常见前缀的模块，但会拒绝 Go 验证新模块所需的 checksum database 路径。因此下载 `go.sum` 中没有的模块会失败，并输出：

```text
cruise: the default microVM egress rules do not let Go verify against the Go checksum database, so go.sum must already list every module that is downloaded. Run `go mod tidy` outside the microVM and commit go.sum.
```

请在隔离环境之外运行 `go mod tidy`，提交 `go.sum`，然后重新运行任务。
