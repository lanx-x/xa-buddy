# Stage 1: Build Web UI once natively on $BUILDPLATFORM (shared by amd64 & arm64)
FROM --platform=$BUILDPLATFORM node:22-alpine AS web-builder
WORKDIR /src/packages/xa-web
COPY packages/xa-web/package.json packages/xa-web/package-lock.json ./
RUN npm ci
COPY packages/xa-web/ ./
RUN npm run build

# Stage 2: Native Rust + Zig cross-compilation toolchain (zero QEMU emulation)
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS zigbuild-base
ARG BUILDARCH
ARG ZIG_VERSION=0.13.0
RUN set -eux; \
    apt-get update && apt-get install -y --no-install-recommends xz-utils && rm -rf /var/lib/apt/lists/*; \
    case "${BUILDARCH}" in \
      amd64) ZIG_ARCH="x86_64" ;; \
      arm64) ZIG_ARCH="aarch64" ;; \
      *) echo "Unsupported BUILDARCH: ${BUILDARCH}" >&2; exit 1 ;; \
    esac; \
    mkdir -p /opt/zig; \
    curl -fsSL "https://ziglang.org/download/${ZIG_VERSION}/zig-linux-${ZIG_ARCH}-${ZIG_VERSION}.tar.xz" \
      | tar -xJ -C /opt/zig --strip-components=1; \
    ln -sf /opt/zig/zig /usr/local/bin/zig; \
    zig version; \
    cargo install --locked cargo-zigbuild; \
    rustup target add \
      x86_64-unknown-linux-musl \
      aarch64-unknown-linux-musl \
      armv7-unknown-linux-musleabihf

# Stage 3: Cross-compile static xa-agent binaries once (aarch64 + armv7, with embedded hooks)
FROM zigbuild-base AS agent-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packages/xa-agent packages/xa-agent
COPY packages/xa-server packages/xa-server
RUN cargo zigbuild --release --locked -p xa-agent \
      --target aarch64-unknown-linux-musl \
      --target armv7-unknown-linux-musleabihf

# Stage 4: Cross-compile xa-server and xa-skills-builtin natively for TARGETARCH (musl static)
FROM zigbuild-base AS rust-builder
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packages/xa-agent packages/xa-agent
COPY packages/xa-server packages/xa-server
COPY --from=web-builder /src/packages/xa-web/dist packages/xa-web/dist
RUN set -eux; \
    case "${TARGETARCH}" in \
      amd64) RUST_TARGET="x86_64-unknown-linux-musl" ;; \
      arm64) RUST_TARGET="aarch64-unknown-linux-musl" ;; \
      *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    cargo zigbuild --release --locked \
      --target "${RUST_TARGET}" \
      -p xa-server \
      -p xa-skills-builtin; \
    mkdir -p /out; \
    cp "/src/target/${RUST_TARGET}/release/xa-server" /out/xa-server; \
    cp "/src/target/${RUST_TARGET}/release/xa-skills-builtin" /out/xa-skills-builtin

# Stage 5: Minimal Alpine runtime image (no Python/Node runtime bundled)
FROM alpine:3.21 AS runtime
RUN apk add --no-cache ca-certificates tzdata
WORKDIR /app

COPY --from=rust-builder /out/xa-server /app/xa-server

# Bundle pre-compiled xa-agent binaries hosted by xa-server (/api/v1/agent/binary)
COPY --from=agent-builder /src/target/aarch64-unknown-linux-musl/release/xa-agent /app/xa-agent-aarch64
COPY --from=agent-builder /src/target/armv7-unknown-linux-musleabihf/release/xa-agent /app/xa-agent-armv7
RUN ln -s /app/xa-agent-aarch64 /app/xa-agent

# Single multicall binary shared by all built-in skills (each still runs as an isolated subprocess)
COPY --from=rust-builder /out/xa-skills-builtin /app/xa-skills-builtin

# Copy built-in skill manifests and UI assets, symlinking entrypoints to /app/xa-skills-builtin
COPY packages/xa-server/xa-skill/xa-skill-llm/skill.toml /app/skills/xa-skill-llm/skill.toml
COPY packages/xa-server/xa-skill/xa-skill-llm/ui /app/skills/xa-skill-llm/ui
COPY packages/xa-server/xa-skill/xa-skill-music/skill.toml /app/skills/xa-skill-music/skill.toml
COPY packages/xa-server/xa-skill/xa-skill-music/ui /app/skills/xa-skill-music/ui
COPY packages/xa-server/xa-skill/xa-skill-radio/skill.toml /app/skills/xa-skill-radio/skill.toml
COPY packages/xa-server/xa-skill/xa-skill-radio/ui /app/skills/xa-skill-radio/ui
COPY packages/xa-server/xa-skill/xa-skill-schedule/skill.toml /app/skills/xa-skill-schedule/skill.toml
COPY packages/xa-server/xa-skill/xa-skill-schedule/ui /app/skills/xa-skill-schedule/ui
COPY packages/xa-server/xa-skill/xa-skill-webhook/skill.toml /app/skills/xa-skill-webhook/skill.toml
COPY packages/xa-server/xa-skill/xa-skill-webhook/ui /app/skills/xa-skill-webhook/ui
COPY packages/xa-server/xa-skill/xa-skill-wol/skill.toml /app/skills/xa-skill-wol/skill.toml
COPY packages/xa-server/xa-skill/xa-skill-wol/ui /app/skills/xa-skill-wol/ui
RUN for sk in llm music radio schedule webhook wol; do \
      mkdir -p "/app/skills/xa-skill-${sk}/bin"; \
      ln -s /app/xa-skills-builtin "/app/skills/xa-skill-${sk}/bin/xa-skill-${sk}"; \
    done

ENV XA_DATA_DIR=/app/data \
    XA_SKILLS_DIR=/app/skills \
    XA_CUSTOM_SKILLS_DIR=/app/data/custom-skills \
    RUST_LOG=info

EXPOSE 37890
VOLUME ["/app/data", "/app/data/custom-skills"]

ENTRYPOINT ["/app/xa-server"]
CMD ["--bind", "0.0.0.0:37890"]
