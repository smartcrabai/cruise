# Repository verification

Use Node.js 26.14.0, Bun 1.5.0, Rust 1.99.1 for pinned production/specification checks, the Rust version in `rust-toolchain.toml` for the main CI lint/test job, cargo-nextest 0.9.152, actionlint 1.7.7, and cargo-dist 0.31.0. The default runner fails preflight when these versions or the expected Docker workflow inputs are missing. It also requires Python 3, taplo, `bats`, `expect`, `jq`, `curl`, `tar`, `gh`, and Docker with its daemon available. `scripts/setup_formal.sh` downloads checksum-verified Java 25.0.5, Quint, Alloy, and Apalache; browser checks use the locked Playwright/Chromium versions. These setup steps need network access.
Install PyYAML in the `python3` environment so the Action configuration tests parse generated YAML. Structural checks alone are not a full run.

Run `bash scripts/test_local_ci.sh` from the repository root for deterministic local verification. This is an executing run, not a dry-run: it builds the production daemon, runs the production WebUI browser contracts, and runs the real Action local-daemon E2E on Linux; on macOS that CI-gated E2E is explicitly NOT RUN.
Build products stay in this checkout's `target/` so the fixtures run the binary just built. Command logs are under `target/local-ci/`; formal-model and browser reports are under `target/formal-reports/`. The runner supports Linux x86_64 and macOS arm64 only.
The optional `--jcode-bubblewrap` runs a Linux-only synthetic-provider smoke; do not pass `--prompt-eval` without explicit user approval because it invokes paid external providers.
`bash scripts/test_local_ci.sh --self-test-run-check` runs only the wrapper failure-propagation regression and needs no CI toolchain.

## CI workflow equivalence and limits

| CI workflow/source | Local equivalent | Host or safety boundary |
| --- | --- | --- |
| `.github/workflows/ci.yml` — stable formatting/Clippy, cargo-nextest tests and doctests, executable specifications, WebUI tests, Action tests, updater smoke | `scripts/test_local_ci.sh` runs the CI cargo test driver, every listed `check_*_specs.sh`, production regressions, direct browser contracts, Action shell fixtures, Linux Action daemon E2E, and updater smoke | CI tests Linux and Windows. Run locally only on Linux x86_64 or macOS arm64; the runner explicitly reports the Action daemon E2E as NOT RUN on macOS, matching its `ubuntu-latest` workflow condition. Windows tests, Windows updater smoke, and Windows-only behavior require a native Windows runner. The Linux image build and Bubblewrap smoke are Linux-only.
| `ci.yml` `kani` job — Kani 0.69.0 proofs of small pure functions (`#[cfg(kani)]` modules) | `scripts/check_kani.sh`, which installs the pinned Kani when it is missing | Needs about 5 minutes and network access for the first setup. On macOS the Linux-only proxy proofs are skipped.
| `ci.yml` `microvm-isolation` job — experimental microVM egress model and isolation checks | The local runner runs `scripts/check_microvm_specs.sh`. Run `scripts/check_microvm_isolation.sh` explicitly. | The isolation script fails, never skips, without Docker, `bats`, or the checksum-pinned jcode v1.11.7 that it downloads. Set `CRUISE_MICROVM_GUEST_RUNTIME` and `CRUISE_MICROVM_DOCKER_DRIVER` to an `--all-features` `cruise-runtime` and library test executable built on Linux for the Docker architecture. Docker results do not show that an AWS microVM has no direct route.
| `base-ci-specs.yml`, `config-env-specs.yml`, `daemon-specs.yml`, `exec-recovery-specs.yml`, `list-actions-specs.yml`, `manager-specs.yml`, `responsive-webui-specs.yml`, `ui-locale-specs.yml`, and the other specification jobs in `ci.yml` | The corresponding `scripts/check_*_specs.sh` entries in the local runner, `scripts/check_quint_formal_first.sh`, and the explicit production tests/browser scripts | Formal checks download pinned tools; Chromium requires a supported host and its system libraries. `check_quint_formal_first.sh` and `check_instruction_inbox_specs.sh` also replay their model against the Rust code (`scripts/formal/replay_quint.sh`). A local run covers only the current host, not GitHub-hosted runner images or the full OS matrix.
| `.github/workflows/lint-docker.yml` | `scripts/test_docker_config.sh`, the pinned Hadolint container fed from Dockerfile stdin, and actionlint | Requires Docker; validates locally without host bind-mount access and does not publish an image.
| `.github/workflows/sakoku.yml` | The local scan uses the v0.3.0 binary with a host-specific pinned SHA-256 | The pinned action source defaults to the latest binary; the local version pin avoids a mutable executable and may differ from CI if latest advances. Checksum failure fails the run. Requires network access.
| `.github/workflows/docker-publish.yml` | Local Docker image build on Linux x86_64 | macOS skips the Linux image build. Local checks do not build the full amd64+arm64 image matrix or push to GHCR.
| `.github/workflows/release.yml` | `dist plan`, host-target `dist build`, and `scripts/check_update_artifacts.py` on the resulting manifest, archives and checksums | For the full updater contract, assemble the Linux, macOS and Windows outputs and `global-dist-manifest.json` in a directory and set `CRUISE_DIST_ARTIFACT_DIR` to it. Local checks do not publish or announce a release. |
| `.github/workflows/deploy-token-exchange.yml` | `bun install --frozen-lockfile`, `wrangler types`, typecheck, and tests in a temporary copy of `token-exchange`, using only `.dev.vars.example` | Requires npm network access. It does not read production credentials, deploy a Worker, or update secrets.
| `.github/workflows/jcode-bubblewrap-smoke.yml` | Optional `--jcode-bubblewrap` | Linux only; downloads the pinned jcode archive and verifies its checksum. It uses a synthetic provider, not paid model access.
| `.github/workflows/prompt-eval.yml` | Not part of the default runner; only the explicit `--prompt-eval` option invokes it | Paid provider calls require explicit approval, `CRUISE_PROMPT_EVAL_MODEL`, `CRUISE_PROMPT_EVAL_JUDGE_MODEL`, and `ANTHROPIC_API_KEY` and/or `OPENAI_API_KEY`. jcode state stays in a 0700 temporary directory removed on exit.

The runner's release and Docker stages are local-only: it does not run `dist host`, `gh release create`, registry pushes, formula pushes, token-exchange deployment, or any production action. Never add credentials to the deterministic browser/Action fixtures; those use disposable local Git repositories and command workflows.

## Targeted production E2E

For the browser path, install Node 26.14.0 and Bun 1.5.0, run `bun install --cwd tests/webui --frozen-lockfile --ignore-scripts`, install the locked browser with `tests/webui/node_modules/.bin/playwright install chromium`, then build and exercise the production daemon:

```sh
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
WEBUI_BDD_BIN=target/debug/cruise-runtime node tests/webui/exec-browser.mjs
```

`exec-browser.mjs` launches the real daemon and Chromium, sends deterministic command-backend workflows through the production WebUI, checks explicit and forced Exec plus real marker-file effects, and verifies that no worktree was created. It uses disposable HOME/XDG state and local Git only; it does not invoke an external model or forge. CI runs the full Action daemon E2E only on `ubuntu-latest`; on Linux, run `CRUISE_ACTION_TEST_BIN=target/debug/cruise-runtime bash scripts/test_action_run.sh`. It uses a temporary checkout and bare local origin; pushes stay inside that fixture.

## Native Windows CI lane

`scripts/test_local_ci.sh` does not support Windows. On a native Windows runner, with the Rust version in `rust-toolchain.toml` and cargo-nextest 0.9.152 installed, use the exact Windows test-job commands from `.github/workflows/ci.yml`:

```sh
python scripts/ci_cargo_test.py
python scripts/test_update_smoke.py --build
bash scripts/test_action_config_install.sh
```

The Action daemon E2E is not part of the Windows job. These Windows checks cannot be inferred from a macOS/Linux run.
