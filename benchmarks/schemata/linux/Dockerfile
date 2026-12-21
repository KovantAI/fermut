# Linux parity box for --schemata: the repo is mounted at /fermut; fermut is
# built into /work/target, fixtures and venvs live in /work/fixtures (a volume),
# so nothing here touches the macOS build or fixtures.
FROM ubuntu:24.04@sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl git libmagic1 pkg-config libssl-dev python3 \
    && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:/root/.local/bin:$PATH
# rustup-init and uv are pinned by hash (no curl | sh). Bump: new version +
# sha256 from static.rust-lang.org/rustup/archive/<ver>/<target>/rustup-init.sha256
# and `docker buildx imagetools inspect ghcr.io/astral-sh/uv:<ver>`.
ARG RUSTUP_VERSION=1.29.4
RUN set -eu; arch="$(uname -m)"; \
    case "$arch" in \
        x86_64) sha=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;; \
        aarch64) sha=62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;; \
        *) echo "unsupported arch $arch" >&2; exit 1 ;; \
    esac; \
    curl -sSfo /tmp/rustup-init "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/${arch}-unknown-linux-gnu/rustup-init"; \
    echo "$sha  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init && /tmp/rustup-init -y --profile minimal --default-toolchain stable && rm /tmp/rustup-init
COPY --from=ghcr.io/astral-sh/uv:0.14.0@sha256:63f073253f2826c7776cfd6072c08003422c4ada0ed87c7edc734ad2358f2c7f /uv /uvx /usr/local/bin/
RUN uv python install 3.13

ENV CARGO_TARGET_DIR=/work/target FX=/work/fixtures
WORKDIR /fermut
