# Guest image for one Cruise MicroVM task. Experimental.
#
# Limits, stated here and in docs/*/microvm.md:
# - The entrypoint is the in-VM endpoint (`microvm-serve`) on port 8080. It
#   serves `/identity`, takes the launch nonce from the `/run` hook and runs one
#   tunnel session. The platform's ingress checks the auth token before a
#   request reaches it. The endpoint does not check tokens itself.
# - The endpoint runs as root, because it needs namespaces. It starts each
#   session's guest agent as PID 1 of new PID, network and mount namespaces,
#   then drops to uid 10001 with no capabilities for the agent and the model's
#   processes. Running this image needs CAP_SYS_ADMIN, CAP_NET_ADMIN, CAP_SETUID,
#   CAP_SETGID and CAP_SETPCAP, so it cannot run as a non-root USER.
# - The agent runs as a non-root user, so it does not install the proxy CA into
#   the system trust store. Tools that ignore the CA environment variables will
#   reject the proxy certificates.
# - Arm64 only. The jcode pin below is checked for arm64 alone.
#
# Build from the repository root so the context includes the sources and the
# jcode pin file. Dockerfile.dockerignore next to this file limits the context:
#   docker build --platform linux/arm64 -f deploy/aws/image/Dockerfile .
#
# There is no service manager and no init wrapper. The guest agent is PID 1 of
# its own PID namespace, not of the VM.

# Digests were read from the Docker Hub registry for the tags shown.
ARG RUST_IMAGE=rust:1.101.0-trixie@sha256:5acc77a1b13f4770295cabb9bec92ad15fea1f773af2e468a26af954b2fb31be
# Same base digest as scripts/check_microvm_isolation.sh.
ARG BASE_IMAGE=debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release --features microvm-experimental --bin cruise-runtime \
    && install -m 0755 target/release/cruise-runtime /usr/local/bin/cruise-runtime

FROM ${BASE_IMAGE} AS jcode
ARG JCODE_VERSION=v1.11.7
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY tests/fixtures/microvm_isolation/jcode.sha256 /pins/jcode.sha256
# The archive and the binary are each checked against their pinned SHA-256
# before use. The launcher needs no sibling file on arm64.
# Mode 0711 keeps the binary unreadable to the guest user while leaving it
# executable. The kernel then marks the worker non-dumpable at exec, so the
# model's commands cannot attach to it (see src/microvm/hardening.rs).
RUN set -eu; \
    pin() { awk -v name="$1" '$2 == name { print $1 }' /pins/jcode.sha256; }; \
    asset=jcode-linux-aarch64; \
    cd /tmp; \
    curl -fsSL --retry 2 "https://github.com/1jehuang/jcode/releases/download/${JCODE_VERSION}/${asset}.tar.gz" -o "${asset}.tar.gz"; \
    printf '%s  %s\n' "$(pin "${asset}.tar.gz")" "${asset}.tar.gz" | sha256sum -c -; \
    tar -xzf "${asset}.tar.gz" "${asset}"; \
    printf '%s  %s\n' "$(pin "${asset}")" "${asset}" | sha256sum -c -; \
    install -D -m 0711 "${asset}" /opt/jcode/jcode

FROM ${BASE_IMAGE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends bash ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 cruise \
    && useradd --system --uid 10001 --gid cruise --home-dir /home/cruise --shell /bin/bash cruise \
    && install -d -o cruise -g cruise -m 0750 /home/cruise /home/cruise/.local/state/jcode /workspace \
    && install -m 0644 /dev/null /etc/resolv.conf
COPY --from=build /usr/local/bin/cruise-runtime /usr/local/bin/cruise-runtime
COPY --from=jcode /opt/jcode/jcode /opt/jcode/jcode
# jcode state lives outside the task workspace, so it never lands in the repo.
# Telemetry is off.
ENV HOME=/home/cruise \
    JCODE_HOME=/home/cruise/.local/state/jcode \
    JCODE_NO_TELEMETRY=1
# Root for the endpoint. The session's agent and the model's processes run as
# `cruise` (uid 10001), see the header above.
USER root
WORKDIR /workspace
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/cruise-runtime", "internal", "microvm-serve", "--jcode", "/opt/jcode/jcode", "--workdir", "/workspace"]
