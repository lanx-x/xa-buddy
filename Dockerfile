ARG XA_RUNTIME=basic

# Stage 1: Build Web UI once natively on $BUILDPLATFORM (shared by amd64 & arm64)
FROM --platform=$BUILDPLATFORM node:22-alpine AS web-builder
WORKDIR /src/packages/xa-web
COPY packages/xa-web/package.json packages/xa-web/package-lock.json ./
RUN npm ci
COPY docs/SKILL_DEV_GUIDE.md /src/docs/SKILL_DEV_GUIDE.md
COPY packages/xa-web/ ./
RUN npm run build

# Stage 2: Native Rust + Zig cross-compilation toolchain (zero QEMU emulation, prebuilt Zig & cargo-zigbuild)
FROM --platform=$BUILDPLATFORM ghcr.io/rust-cross/cargo-zigbuild:latest AS zigbuild-base
RUN rustup target add \
      x86_64-unknown-linux-musl \
      aarch64-unknown-linux-musl \
      armv7-unknown-linux-musleabihf

# Stage 3: Cross-compile static xa-agent binaries once (aarch64 + armv7, with embedded hooks)
FROM zigbuild-base AS agent-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packages/xa-log packages/xa-log
COPY packages/xa-skill-protocol packages/xa-skill-protocol
COPY packages/xa-speaker-types packages/xa-speaker-types
COPY packages/xa-agent-protocol packages/xa-agent-protocol
COPY packages/xa-backend packages/xa-backend
COPY packages/xa-agent packages/xa-agent
COPY packages/xa-server packages/xa-server
RUN cargo zigbuild --release --locked -p xa-agent \
      --target aarch64-unknown-linux-musl \
      --target armv7-unknown-linux-musleabihf

# Stage 4: Cross-compile xa-server natively for TARGETARCH (musl static)
FROM zigbuild-base AS rust-builder
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packages/xa-log packages/xa-log
COPY packages/xa-skill-protocol packages/xa-skill-protocol
COPY packages/xa-speaker-types packages/xa-speaker-types
COPY packages/xa-agent-protocol packages/xa-agent-protocol
COPY packages/xa-backend packages/xa-backend
COPY packages/xa-agent packages/xa-agent
COPY packages/xa-server packages/xa-server
COPY --from=web-builder /src/packages/xa-web/dist packages/xa-web/dist
RUN set -eux; \
    case "${TARGETARCH}" in \
      amd64) RUST_TARGET="x86_64-unknown-linux-musl" ;; \
      arm64) RUST_TARGET="aarch64-unknown-linux-musl" ;; \
      *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    cargo zigbuild --release --locked --target "${RUST_TARGET}" -p xa-server; \
    mkdir -p /out; \
    cp "/src/target/${RUST_TARGET}/release/xa-server" /out/xa-server

FROM --platform=$BUILDPLATFORM ghcr.io/astral-sh/uv:python3.12-alpine AS presets
ARG TARGETARCH
WORKDIR /src
COPY deploy/presets.toml deploy/
COPY scripts/presets.py scripts/
RUN python3 scripts/presets.py --arch "$TARGETARCH" --output /out/skills

# Stage 5: Select the runtime independently of the shared build stages.
FROM alpine:3.22 AS runtime-basic

FROM ghcr.io/astral-sh/uv:python3.12-alpine AS runtime-python
ENV UV_CACHE_DIR=/app/data/.cache/uv

FROM runtime-${XA_RUNTIME} AS runtime-base
RUN apk add --no-cache ca-certificates tzdata
WORKDIR /app

ENV XA_DATA_DIR=/app/data \
    XA_SKILLS_DIR=/app/skills \
    XA_CUSTOM_SKILLS_DIR=/app/data/custom-skills \
    RUST_LOG=info

EXPOSE 37890
VOLUME ["/app/data"]

ENTRYPOINT ["/app/xa-server"]
CMD ["--bind", "0.0.0.0:37890"]

# Production bundles the same files mounted by the development container.
FROM runtime-base AS runtime

COPY --from=rust-builder /out/ /app/
COPY --from=presets /out/skills/ /app/skills/

# Bundle pre-compiled xa-agent binaries hosted by xa-server (/api/v1/agent/binary)
COPY --from=agent-builder /src/target/aarch64-unknown-linux-musl/release/xa-agent /app/xa-agent-aarch64
COPY --from=agent-builder /src/target/armv7-unknown-linux-musleabihf/release/xa-agent /app/xa-agent-armv7
RUN ln -s /app/xa-agent-aarch64 /app/xa-agent
