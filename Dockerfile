# Stage 1: Build Web UI
FROM node:22-alpine AS web-builder
WORKDIR /src/packages/xa-web
COPY packages/xa-web/package.json packages/xa-web/package-lock.json ./
RUN npm ci
COPY packages/xa-web/ ./
RUN npm run build

# Stage 2: Build xa-server and built-in skills (Alpine musl)
FROM rust:1-alpine AS rust-builder
RUN apk add --no-cache build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packages/xa-agent packages/xa-agent
COPY packages/xa-server packages/xa-server
COPY --from=web-builder /src/packages/xa-web/dist packages/xa-web/dist
RUN CARGO_PROFILE_RELEASE_LTO=true CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    cargo build --release --locked \
      -p xa-server \
      -p xa-skills-builtin

# Stage 3: Cross-compile static xa-agent binaries (aarch64 + armv7, with embedded hooks)
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS agent-builder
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
    rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packages/xa-agent packages/xa-agent
COPY packages/xa-server packages/xa-server
RUN cargo zigbuild --release --locked -p xa-agent \
      --target aarch64-unknown-linux-musl \
      --target armv7-unknown-linux-musleabihf

# Stage 4: Minimal Alpine runtime image (no Python/Node runtime bundled)
FROM alpine:3.21 AS runtime
RUN apk add --no-cache ca-certificates tzdata
WORKDIR /app

COPY --from=rust-builder /src/target/release/xa-server /app/xa-server

# Bundle pre-compiled xa-agent binaries hosted by xa-server (/api/v1/agent/binary)
COPY --from=agent-builder /src/target/aarch64-unknown-linux-musl/release/xa-agent /app/xa-agent-aarch64
COPY --from=agent-builder /src/target/armv7-unknown-linux-musleabihf/release/xa-agent /app/xa-agent-armv7
RUN ln -s /app/xa-agent-aarch64 /app/xa-agent

# Single multicall binary shared by all built-in skills (each still runs as an isolated subprocess)
COPY --from=rust-builder /src/target/release/xa-skills-builtin /app/xa-skills-builtin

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
