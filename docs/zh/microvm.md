# MicroVM 隔离 (experimental)

MicroVM 隔离是 `microvm-experimental` 构建 feature 下的实验性未完成功能。发布版本不包含它。已在专用测试环境中于 AWS 上端到端运行过；已验证与未验证的内容见本页末尾。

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

## 已在 AWS 上验证

使用上述镜像和测试环境在 AWS 上端到端实测（2027-01-01）：

- task 的 workflow 在 VM 内运行：输入以 pack 送达，结果被取回 host，host 的 worktree 始终停留在 base commit。
- workload 命令的直接 egress 在 TCP、UDP 53（含 VPC resolver）、DNS、IPv6、instance metadata 上全部被阻断。指向许可 host 的 relay 流量可通过；未许可的 host 返回 HTTP 403，且拒绝在 host 侧可见。
- workload namespace 内的姿态：uid 10001、所有 capability 为空、`no_new_privs`、已安装 seccomp 过滤器、仅 loopback 网络、vsock 不可打开。
- 超时的 launch 在 driver 截断处被 interrupted，随后 VM 被终止。AWS 自身也强制执行最大寿命：平台启动的 VM 以 “MicroVM exceeded maximum lifetime.” 结束。从未连接的 VM 按文档在 900 秒空闲后 suspend，约 60 秒后终止。
- 被 SIGKILL 杀死的 daemon 会留下 VM，重启后的 daemon 的 reconciler 会终止这些孤儿。中断 client 会使 VM 立即终止。
- 1 分钟的 auth token 生效但存在宽限：实测 mint 后 61 秒为 HTTP 200，181 秒为 HTTP 403。AWS 官方文档未提及宽限期。泄露 token 的寿命应按“过期再加数分钟”而非过期本身估计。token 仅限单个 VM 的 endpoint 与 port，只存在于 host，并随 VM 消失。

## 未在 AWS 上验证

以下内容未经确认，请勿声称：

- VM 的 root namespace 内部。平台不提供 shell 访问，因此 endpoint 进程、其内存保护和 PID 1 的 kill 顺序均未观测。上述姿态检查仅在 workload 的 namespace 内进行。
- session 的 WebSocket 能否跨越 token 过期而存活。这在结构上无法观测：cruise 签发的 token 始终比 session 更长。
- 未配置 logging 时 VM 输出的去向。
- IAM 细节：不指定 connector 的 `RunMicrovm` 是否默认 `INTERNET_EGRESS` 及是否检查 `lambda:PassNetworkConnector`；`GetMicrovm`、`TerminateMicrovm`、`CreateMicrovmAuthToken` 按 image ARN 还是 VM ARN 授权（policy 使用 image ARN）；运行是否必须指定 `NO_INGRESS`；connector operator role 的 trust policy。测试环境使用了更宽松的 operator policy，因此 module 的 policy 本身未经验证。
- 为其他 VM 或 port 签发的 token 是否被拒绝。无 token 和格式错误的请求会被拒绝，但从未尝试过合法的他者 token。
- 生产使用前由 operator 进行的人工检查。

此前的检查：在无 AWS 凭据、使用 mock provider 的情况下运行 `terraform fmt`、`validate`、`test`。endpoint 与 host relay 以真实二进制在特权 Linux 容器中运行，并使用 worker 替身验证了 guest 隔离检查在 namespace 内通过。
