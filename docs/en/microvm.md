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

The image has the `cruise-runtime` guest agent, built with `microvm-experimental`, and jcode v1.11.7 for arm64. The jcode archive and its binary are checked against `tests/fixtures/microvm_isolation/jcode.sha256`. The builder image is pinned by digest. The guest agent is PID 1.

Limits:

- **No MicroVM transport yet.** The guest agent speaks only framed messages on stdin and stdout, so the image works only over stdio, for example with `docker run -i`. Nothing connects the MicroVM ingress to it.
- The agent runs as a non-root user and does not install the proxy CA into the system trust store. Tools that ignore the CA environment variables will reject the proxy's certificates.
- Arm64 only.

Open items, unverified on AWS. They MUST be checked on AWS before any isolation claim:

- Whether `RunMicrovm` without a connector defaults to `INTERNET_EGRESS`, and whether `lambda:PassNetworkConnector` is checked on that default. If it defaults to `INTERNET_EGRESS` and the permission is not checked, the run policy does not stop a run that omits the isolated connector. No condition key is assumed.
- Whether `GetMicrovm`, `TerminateMicrovm` and `CreateMicrovmAuthToken` are authorized on the image ARN or on a VM ARN. The policy uses the image ARN.
- Whether a run must name `NO_INGRESS`, and whether the build writes to `/aws/lambda-microvms/<image name>`.
- The connector operator role's trust policy, and the IAM actions as a whole.

Not available yet: the `cruise microvm build-image` and `cruise microvm doctor` commands, and running a task in a MicroVM. Until they exist, nothing in this section starts a task.

Checks run for this change: `terraform fmt`, `validate` and `test` against a mocked provider, with no AWS credentials. The Dockerfile was never built. Nothing was applied to real AWS.
