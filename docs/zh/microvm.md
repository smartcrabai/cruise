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

## AWS 资源（Terraform，未应用）

`deploy/aws/terraform` 定义实验性功能的 AWS 一侧：DNS 和路由已禁用的隔离 VPC、空的 security group、network connector 及其 operator role、image build role、私有 artifact bucket、分开的运行与镜像构建 IAM policy，以及可选的月度 budget。`deploy/aws/image/Dockerfile` 构建 guest 镜像。

请用你自己的 account 和 region 应用。该 module 没有默认值，provider 会拒绝其他 account。

```sh
cd deploy/aws/terraform
terraform init
terraform apply -var account_id=123456789012 -var region=us-east-1 \
  -var 'caller_role_names={run=["cruise-run"],image_build=["cruise-image-build"]}'
```

module 创建的镜像名默认为 `cruise-guest`（可用 `-var image_name=...` 修改）。run 与 build policy 只允许这个精确的名称。同一 role 或 user 不能同时出现在 run 与 image-build 列表中。

请只把 run policy 附加到启动 task 的 principal，只把 image-build policy 附加到构建镜像的 principal。run policy 不授予 `iam:PassRole`。image-build policy 只对镜像构建 role 授予 `iam:PassRole`。module 不为 VM 创建 execution role。同一 principal 上的其他 policy 仍可能授予 `iam:PassRole`，如需排除，请使用专用 principal、permissions boundary 或显式 deny。以上均未在 AWS 上验证。

budget（`-var budget_limit_usd=10 -var 'budget_notification_emails=["you@example.com"]'`）只发送通知。它按 `Project` cost allocation tag 过滤，该 tag 必须在 Billing 中启用。本 module 不为运行时创建的 MicroVM 或镜像打 tag，因此它们的费用可能不被计入。它不会限制花费。

在仓库根目录构建 guest 镜像：

```sh
docker build --platform linux/arm64 -f deploy/aws/image/Dockerfile .
```

镜像包含以 `microvm-experimental` 构建的 `cruise-runtime` guest agent，以及 arm64 版 jcode v1.11.7。jcode 的归档和二进制按 `tests/fixtures/microvm_isolation/jcode.sha256` 校验。builder 镜像按 digest 固定。

镜像的 entrypoint 是 in-VM endpoint `cruise-runtime internal microvm-serve`（端口 8080）。endpoint 提供以下功能：

- `GET /identity` 返回 launch nonce。nonce 是 `POST /run` 生命周期 hook 的 body。
- `GET /tunnel` 升级为一个 WebSocket session。其 binary message 即 guest agent 的 stdin 与 stdout。一个 VM 只接受一个 session，第二个返回 HTTP 409。
- endpoint 不检查 auth token。检查由平台的 ingress 完成，因此 endpoint 不得能从其他途径访问。

每个 session 的 guest agent 都作为新的 PID、network 和 mount namespace 中的 PID 1 运行。network 只有 loopback，无法访问 endpoint 的 listener 和 secret。之后 agent 降权为 uid 10001（无 capability）。
agent 和 worker 被标记为 non-dumpable，整个 namespace 的 seccomp 过滤器拒绝 `ptrace`、`process_vm_readv`、`process_vm_writev` 和 `pidfd_getfd`，因此 model 的命令无法读取这两个进程。worker 二进制文件为 mode 0711，使其启动的命令在 exec 之后仍保持 non-dumpable。session 结束时，namespace 的 PID 1 会先按 pid 被 kill，然后再处理 launcher 的进程组，因此通过 `setsid` 离开进程组的子进程也无法存活。


host 端是 `cruise internal microvm-connect --config <file>`。它以 `X-aws-proxy-auth` header 携带 token 连接 endpoint 的 `wss://` URL，并通过 WebSocket 转发自身的 stdin 与 stdout。bridge 将其作为 guest command 启动。command file 的 argv 使用绝对路径：`["<cruise 的绝对路径>", "internal", "microvm-connect", "--config", "<config 的绝对路径>"]`。config 为 JSON 对象 `{"url": "...", "token": "..."}`，权限为 0600，属于运行 bridge 的用户。token 不会出现在 argv 中。

限制：

- endpoint 因需要 namespace 而以 root 运行。因此镜像无法以非 root 的 `USER` 运行。运行需要 `CAP_SYS_ADMIN`、`CAP_NET_ADMIN`、`CAP_SETUID`、`CAP_SETGID` 和 `CAP_SETPCAP`。
- agent 以非 root 运行，因此不会把 proxy 的 CA 安装到系统 trust store。忽略 CA 环境变量的 tool 会拒绝 proxy 的证书。
- 仅支持 arm64。

在 AWS 上未验证的未决事项。在声称隔离之前，必须先在 AWS 上确认：

- 不指定 connector 的 `RunMicrovm` 是否默认使用 `INTERNET_EGRESS`，以及该默认值是否会检查 `lambda:PassNetworkConnector`。如果默认使用 `INTERNET_EGRESS` 且不检查该权限，run policy 无法阻止省略隔离 connector 的运行。本文未假设任何条件键。
- `GetMicrovm`、`TerminateMicrovm`、`CreateMicrovmAuthToken` 是按 image ARN 还是按 VM ARN 授权。policy 使用的是 image ARN。
- 运行时是否必须指定 `NO_INGRESS`，以及构建是否写入 `/aws/lambda-microvms/<镜像名>`。
- connector operator role 的 trust policy，以及整体 IAM action。

尚不可用：`cruise microvm build-image` 与 `cruise microvm doctor` 命令，以及在 MicroVM 中运行 task。在它们存在之前，本节的步骤不会启动任何 task。

本次变更已完成的检查：在无 AWS 凭据、使用 mock provider 的情况下运行 `terraform fmt`、`validate`、`test`。Dockerfile 从未构建。未向 AWS 应用任何内容。
