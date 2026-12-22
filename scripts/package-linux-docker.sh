#!/usr/bin/env bash
# Run scripts/package-linux.sh inside Ubuntu 22.04 so the binary only needs
# glibc 2.35 and runs on most current distros, not just the build machine's.
# Output: target/package/dataforge-<version>-linux-<arch>.tar.gz
#
# Needs Docker. Compiles into target/linux-compat to stay apart from host
# builds; the cargo registry is cached in the dataforge-cargo-registry volume.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

toolchain="$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)"
image="dataforge-linux-build:$toolchain"

# Without the buildx plugin, BuildKit builds fail; use the legacy builder.
docker buildx version >/dev/null 2>&1 || export DOCKER_BUILDKIT=0

docker build -t "$image" --build-arg TOOLCHAIN="$toolchain" - <<'DOCKERFILE'
FROM ubuntu:22.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config libfontconfig-dev libwayland-dev \
      libxkbcommon-dev libvulkan1 curl ca-certificates git python3 imagemagick \
    && rm -rf /var/lib/apt/lists/*
ARG TOOLCHAIN
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal \
      --default-toolchain "$TOOLCHAIN" --component rustfmt,clippy \
    && mkdir -p /opt/cargo/registry /opt/cargo/git \
    && chmod -R a+rwX /opt/rustup /opt/cargo
DOCKERFILE

docker run --rm \
  --user "$(id -u):$(id -g)" \
  -e HOME=/tmp \
  -e CARGO_TARGET_DIR=target/linux-compat \
  -v "$root:/src" -w /src \
  -v dataforge-cargo-registry:/opt/cargo/registry \
  "$image" scripts/package-linux.sh
