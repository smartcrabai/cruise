# MicroVM isolation (experimental)

MicroVM isolation is an experimental, unfinished feature behind the `microvm-experimental` build feature. Released builds do not include it, and it cannot run on AWS yet.

## Network rules

Programs in the isolated environment reach the network only through a proxy on the host. By default it allows reading from a fixed list of source hosts and package registries, and refuses everything else with HTTP 403 and an `x-deny-reason` header. A name that cannot be resolved gets HTTP 502.

Each task has a request budget of 10,000,000 bytes. A request is charged before its name is looked up, so a lookup that fails still counts.

## Go: `go_checksum_db`

The default rules allow only module downloads from `proxy.golang.org` for well-known module prefixes. They refuse the Go checksum database routes that Go needs to verify a new module, so a module that is missing from `go.sum` fails to download with:

```text
cruise: the default microVM egress rules do not let Go verify against the Go checksum database, so go.sum must already list every module that is downloaded. Run `go mod tidy` outside the microVM and commit go.sum.
```

Run `go mod tidy` outside the isolated environment, commit `go.sum`, and run the task again.

## AWS resources (Terraform, not applied)

`deploy/aws/terraform` defines the AWS side of the experimental feature: an isolated VPC with DNS and routes disabled, an empty security group, a network connector and its operator role, an image-build role, a private artifact bucket, separate run and image-build IAM policies, and an optional monthly budget. `deploy/aws/image/Dockerfile` builds the guest image.

Apply it with your own account and region. The module has no defaults for either, and the provider refuses any other account:

```sh
cd deploy/aws/terraform
terraform init
terraform apply -var account_id=123456789012 -var region=us-east-1 \
  -var 'caller_role_names={run=["cruise-run"],image_build=["cruise-image-build"]}'
```

The module creates one image name, `cruise-guest` by default (`-var image_name=...`). Run and build policies allow only that exact name. A role or user may not be in both the run and the image-build list.

Attach the run policy only to principals that start tasks, and the image-build policy only to principals that build the image. The run policy grants no `iam:PassRole`. The image-build policy grants `iam:PassRole` for the image builder role only. The module creates no execution role for the VM. Other policies on the same principal can still grant `iam:PassRole`, so use dedicated principals, a permissions boundary or an explicit deny if that matters to you. None of this has been verified on AWS.

The budget (`-var budget_limit_usd=10 -var 'budget_notification_emails=["you@example.com"]'`) is alert-only. It filters on the `Project` cost allocation tag, which must be activated in Billing. This module does not tag MicroVMs or images created at run time, so their cost may not be counted. Nothing caps spend.

Build the guest image from the repository root:

```sh
docker build --platform linux/arm64 -f deploy/aws/image/Dockerfile .
```

The image has the `cruise-runtime` guest agent, built with `microvm-experimental`, and jcode v1.11.7 for arm64. The jcode archive and its binary are checked against `tests/fixtures/microvm_isolation/jcode.sha256`. The builder image is pinned by digest.

The entrypoint is the in-VM endpoint, `cruise-runtime internal microvm-serve`, on port 8080. It serves three things:

- `GET /identity` answers with the launch nonce. The nonce is the body of the `POST /run` lifecycle hook.
- `GET /tunnel` upgrades to one WebSocket session. Its binary messages are the guest agent's stdin and stdout. A VM serves one session, and a second one gets HTTP 409.
- The endpoint does not check auth tokens. The platform checks them at the ingress, so the endpoint must not be reachable any other way.

Each session's guest agent runs as PID 1 of new PID, network and mount namespaces. Its network has only loopback, with a loopback resolver, and it reaches neither the endpoint's listener nor the endpoint's secrets. The agent then drops to uid 10001 with no capabilities.

The agent and the worker are marked non-dumpable, and a seccomp filter denies `ptrace`, `process_vm_readv`, `process_vm_writev` and `pidfd_getfd` in the whole namespace, so the model's commands cannot read either process. The worker binary is mode 0711, which keeps it non-dumpable across the execs of the commands it starts. When a session ends, the namespace's PID 1 is killed by pid before the launcher's process group, so a child that left the group with `setsid` cannot survive.

The host side is `cruise internal microvm-connect --config <file>`. It dials the endpoint's `wss://` URL with the token in the `X-aws-proxy-auth` header, then relays its own stdin and stdout over the WebSocket. The bridge runs it as its guest command. Its command file names it by absolute path: `argv` is `["<absolute path to cruise>", "internal", "microvm-connect", "--config", "<absolute path to the config>"]`. The config is a JSON object `{"url": "...", "token": "..."}`, mode 0600, owned by the user that runs the bridge. The token never appears in `argv`.

Limits:

- The endpoint runs as root, because it needs namespaces. The image therefore cannot run as a non-root `USER`. Running it needs `CAP_SYS_ADMIN`, `CAP_NET_ADMIN`, `CAP_SETUID`, `CAP_SETGID` and `CAP_SETPCAP`.
- The agent runs as a non-root user and does not install the proxy CA into the system trust store. Tools that ignore the CA environment variables will reject the proxy's certificates.
- Arm64 only.

Open items, unverified on AWS. They MUST be checked on AWS before any isolation claim:

- Whether `RunMicrovm` without a connector defaults to `INTERNET_EGRESS`, and whether `lambda:PassNetworkConnector` is checked on that default. If it defaults to `INTERNET_EGRESS` and the permission is not checked, the run policy does not stop a run that omits the isolated connector. No condition key is assumed.
- Whether `GetMicrovm`, `TerminateMicrovm` and `CreateMicrovmAuthToken` are authorized on the image ARN or on a VM ARN. The policy uses the image ARN.
- Whether a run must name `NO_INGRESS`, and whether the build writes to `/aws/lambda-microvms/<image name>`. The run policy grants `HTTP_INGRESS` for the tunnel and keeps `NO_INGRESS` until this is known.
- Whether the platform delivers the `/run` hook to port 8080 at `/run` with the nonce as its body, as the AWS SDK documents for `run_hook_payload`. The endpoint refuses a different nonce for a VM that already has one.
- The WebSocket's lifetime, the token's expiry, and whether a session survives them.
- The connector operator role's trust policy, and the IAM actions as a whole.

Not available yet: the `cruise microvm build-image` and `cruise microvm doctor` commands, and running a task in a MicroVM. Until they exist, nothing in this section starts a task.

Checks run for this change: `terraform fmt`, `validate` and `test` against a mocked provider, with no AWS credentials. The endpoint and the host relay were run as the real binaries in a privileged Linux container, with a stand-in for the worker, and the guest's isolation checks passed inside the namespaces. The Dockerfile was never built. Nothing was started on AWS.
