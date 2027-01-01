# MicroVM isolation (experimental)

MicroVM isolation is an experimental, unfinished feature behind the `microvm-experimental` build feature. Released builds do not include it. It has been run end to end on AWS in a dedicated test harness; the verification and what is still unverified are at the end of this page.

## Status

`runner: microvm` runs a session's prompt and command steps in a MicroVM. Each run starts one launch, which the driver settles and whose results are imported as `refs/microvm/<session>/<launch>` (one reference per launch, so a re-run never collides with a previous attempt). A run that creates a pull request then publishes the imported result. The host's worktree stays at the base commit throughout. Steps that need the host are [refused](#refusals) before the run starts.

This path is tested with a stand-in for AWS and its VM. It has not run on AWS.

## Configuration

Set the runner at the top level of the app configuration. `microvm` is available only in builds with the `microvm-experimental` feature. The `microvm:` section holds the operator settings. A workflow cannot set them. Both camelCase and snake_case spellings are accepted.

| Key | Meaning |
| --- | --- |
| `profile` | AWS CLI profile. Without it, the default credential chain applies. |
| `region` | AWS region, for example `us-east-1`. Required by `runner: microvm`. |
| `image_arn` | ARN of the guest image built by `cruise microvm build-image`. Required. |
| `image_version` | Image version. Without it, the image's default version is used. |
| `egress_connector_arn` | The isolated egress connector: no route out, no DNS. Required. |
| `network.mode` | `limited` (default): the built-in list plus `allow`. `none`: nothing. `full`: every public address and every method. |
| `network.default_domains` | Whether the built-in allow list applies. Default `true`. |
| `network.allow` | Extra destinations. A string names a read-only host, and `{ host: ..., write: true }` allows every method. A leading `*.` covers subdomains. |
| `network.max_request_mb` | Total megabytes one task may send out of its VMs. Default 10. |
| `host_jcode` | Absolute path to the pinned jcode v1.11.7 on the host. Without it, the release that `cruise install jcode` manages is used. |
| `max_duration_secs` | Hard lifetime of one VM, in seconds. Default 3600, maximum 3600. |
| `max_concurrent` | Open launches, including `unknown` ones, allowed at once. Default 2. |
| `monthly_budget_usd` | Host-side monthly cost estimate cap in USD. It is not a hard cap on AWS spend. |

## Steps in the MicroVM

**Prompt steps** run jcode on the host, and all of its tools in the VM. jcode must be the pinned v1.11.7 release. Its digest is checked before a VM starts and again for each launch, and `PATH` is not searched. `cruise install jcode` always installs the latest release, so when that is a newer one, download v1.11.7 from its GitHub release and set `microvm.host_jcode`. Every model attempt, including a retry and a fallback model, works this way. A step fails when a tool did not go through the VM.

- The model keeps your provider login on the host. No credential, environment variable or host path is sent to the VM.
- The available tools are `bash`, `read`, `write`, `edit`, `apply_patch`, `agentgrep`, `batch` and `todo`. One `bash` call of the model runs for at most 10 minutes, in the foreground.
- jcode's MCP servers, hooks and skills on the host are not used. `AGENTS.md` comes from the base commit.
- `{plan}` is the path of a copy of the plan in the VM.
- Quality gates run in the VM.
- After an attempt that may have changed the VM, the prompt is not sent again.

**Command steps** have no time limit of their own. A step runs until it exits or the VM's remaining lifetime ends.

A session whose last run used a MicroVM always starts again from its first step, also with `runner: local`.

## Pull requests

After a successful run Cruise pushes the imported result and creates a draft pull request. `Create PR` in the WebUI and the CLI does the same for a session whose last run used a MicroVM, whatever `runner` is set to now. The result is never checked out on the host, and no Git hook, filter or diff driver runs for it.

- The commit has your Git identity and the run's base commit as its parent. It is kept as `refs/microvm/<session>/<launch>.pr`, and a retry pushes it again.
- The workflow's model writes the title and the description from the plan and the changes, without any tools. The session's title is used when the workflow has no jcode model, the pinned release is missing, or the model gives no description.
- A run that changes CI configuration is stopped. That is anything below `.github/`, and the files of other CI services in any directory, such as `.gitlab-ci.yml`, `.gitlab/ci/`, `.circleci/`, `.buildkite/` and `Jenkinsfile`. Nothing is pushed. Make such changes yourself.
- A run without changes creates no pull request.

## Operator commands

`cruise microvm` runs the operator commands. `doctor` and `status` only read.

- `doctor`: checks the configuration, the host's jcode, credentials, image and permissions with reads only.
- `build-image [--append FILE] [--tag TAG]`: builds the guest image with the local Docker daemon for `linux/arm64`. The default tag is `cruise-microvm-guest:latest`. `--append` adds Dockerfile instructions after the repository's guest image Dockerfile.
- `status`: lists every launch on record with its cost estimate, and any live VM that no record claims.
- `reap`: reconciles open launches, and terminates the VMs the ledger owns or cannot account for.
- `allow HOST [--write]`: adds an egress destination to the app configuration. `--write` allows every method.
- `network`: shows the effective egress rules.
- `close LAUNCH_ID --confirm LAUNCH_ID`: releases a launch whose VM can never be confirmed. The record closes without a termination proof, and that is written in the ledger. The command refuses while a live driver holds the launch, and the confirmation must repeat the launch ID exactly.

## Refusals

Admission checks a run's shape before the workspace exists. Every unsupported feature is listed at once, each with its reason. A run is refused if it uses:

- the `devin` or `command` backend, also as the backend of one step or as a fallback. Their model or command runs outside a MicroVM.
- `current-branch` workspace mode. A MicroVM run works on a copy of the base commit.
- `exec` mode. It needs a local worktree.
- after-pr steps or an existing pull request as the target. They need the local worktree and CI waits.
- attached files. They stay on the host.
- a Cruise Manager task. Manager integrates the local worktree, and its model on the host reads why a task failed.
- feature evidence. It drives the local worktree.
- `env` of the workflow or of a prompt step. It would reach the host's command environment.
- workflow `mcp_servers`. They run on the host.
- `advisor` steps and `computer_use`. They act on the host.
- shell rules in `disallowed_tools`. The VM does not enforce them.
- a prompt step in a `parallel` block. One tool call of the model can run for 10 minutes, and the VM answers no step beside it until that call ends. `parallel` blocks of command steps work.
- `when.exists`. It reads the host's files.
- `option` steps. They wait for a choice from a user on the host.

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

## Verified on AWS

Measured end to end on AWS with the image and the harness above (2027-01-01):

- A task's workflow runs inside the VM: its input is delivered as a pack, its output is imported back on the host, and the host worktree stays at the base commit.
- Direct egress from the workload's commands is blocked for TCP, UDP 53 (both the VPC resolver and otherwise), DNS, IPv6 and instance metadata. Relayed traffic to allowlisted hosts passes; unlisted hosts get HTTP 403, and the refusal is visible on the host.
- The posture inside the workload's namespaces: uid 10001, every capability set empty, `no_new_privs`, the seccomp filter installed, loopback-only networking, and vsock not openable.
- An overrun launch is interrupted at the driver's cutoff, and VMs are terminated afterwards. AWS itself enforces the maximum lifetime: a platform-launched VM ends with the reason "MicroVM exceeded maximum lifetime." A VM that is never connected suspends after the documented 900 seconds of idleness and is terminated about 60 seconds later.
- A daemon killed with SIGKILL leaves its VM running, and the restarted daemon's reconciler terminates the orphan. Interrupting the client terminates the VM promptly.
- The one-minute auth token is enforced, but with slack: measured probes saw HTTP 200 at 61 seconds and HTTP 403 at 181 seconds after minting. The AWS documentation names no grace period. Plan for expiry plus a few minutes, not expiry, as the lifetime of a leaked token. The token is scoped to one VM's endpoint and ports, it exists only on the host, and it dies with the VM.

## Not verified on AWS

These remain unchecked. Do not claim them:

- Anything in the VM's root namespace. The platform offers no shell access, so the endpoint process, its memory protection and the PID-1 kill ordering are unobserved there. The posture checks above ran inside the workload's namespaces only.
- Whether a session's WebSocket survives the token's expiry. It is structurally unobservable: cruise mints tokens that outlive every session.
- Where VM output goes when no logging is configured.
- The IAM details: whether `RunMicrovm` without a connector defaults to `INTERNET_EGRESS` and whether `lambda:PassNetworkConnector` is checked on that default; whether `GetMicrovm`, `TerminateMicrovm` and `CreateMicrovmAuthToken` are authorized on the image ARN or on a VM ARN (the policy uses the image ARN); whether a run must name `NO_INGRESS`; the connector operator role's trust policy. The test harness ran with broader operator policies, so the module's exact policies are untested.
- Whether a token minted for a different VM or port is rejected. No-token and wrong-shape requests are refused; a foreign valid token was never tried.
- Manual operator review of the deployment before any production use.

Earlier checks: `terraform fmt`, `validate` and `test` against a mocked provider, with no AWS credentials. The endpoint and the host relay were run as the real binaries in a privileged Linux container, with a stand-in for the worker, and the guest's isolation checks passed inside the namespaces.
