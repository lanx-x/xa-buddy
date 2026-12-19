# AGENTS.md

Guidance for AI coding agents working in the `xa-buddy` repository.

## 1. Repository Overview

`xa-buddy` is a Rust + React + Python monorepo that turns Xiaomi XiaoAi smart speakers into programmable, low-latency home voice & audio terminals with hot-pluggable skill subprocesses.

### Workspace Layout

```text
.
├── Cargo.toml                           # Rust workspace root
├── Makefile                             # Entrypoint delegating to ./scripts/xa.py
├── Dockerfile                           # Multi-stage Alpine release image
├── docker-compose.dev.yml               # Local development with optional xa-voice
├── deploy/docker-compose.yml            # End-user Docker Compose deployment
├── docs/
│   ├── ARCHITECTURE.md                  # Speaker actors and connection methods
│   ├── PROTOCOL.md                      # Agent WS + Skill HTTP protocol specs
│   └── TODO.md                          # Roadmap / backlog
├── deploy/presets.toml                  # Optional pinned release ZIPs (empty by default)
├── packages/
│   ├── xa-log/                          # Structured logging
│   ├── xa-skill-protocol/               # Skill HTTP contract
│   ├── xa-speaker-types/                # Shared capabilities, backend kind and playback types
│   ├── xa-agent-protocol/               # Agent WebSocket control and PCM frames
│   ├── xa-backend/                      # AgentBackend and XiaomiCloudBackend
│   ├── xa-agent/                        # Speaker-side Rust daemon (aarch64/armv7 musl)
│   ├── xa-server/                       # Core microkernel server (Axum + rust-embed)
│   │   └── src/                         # API, speaker actors, registry, skill supervisor
│   ├── xa-web/                          # React 19 + TypeScript + Tailwind v4 Web UI
│   │   ├── public/controls.css          # Shared control sizing/styling tokens (used by iframes)
│   │   ├── public/panel-dialog.js       # Shared modal/toast bridge for skill UIs
│   │   └── src/demoMock.ts              # Client-only mock layer for GitHub Pages Demo
│   └── xa-voice/                        # Optional independent wake-word + ASR voice engine
└── .github/workflows/
    ├── ci.yml                           # CI checks
    ├── release.yml                      # Multi-arch Docker image release to GHCR
    └── pages.yml                        # Static Demo deployment to GitHub Pages
```

Runtime data (`data/`) is local state and must never be committed.

---

## 2. Core Architecture

- **Speaker runtime** — Each speaker has one actor in `xa-server/src/speaker/`. The registry selects one active backend from the speaker's bindings.
  - **小米云端** (`XiaomiCloudBackend`) polls Xiaomi MiNA and controls playback via cloud ubus without SSH.
  - **音箱助手** (`AgentBackend` + `xa-agent`) connects outbound to one server. It supports three switchable input providers, PCM streaming and local ubus control. Standby unmounts hooks and stops polling while retaining the management connection.
- **Microkernel + Subprocess Skills**:
  - `xa-server` spawns each enabled skill as an independent localhost HTTP subprocess (`xa-skill-sdk`), proxies `/skills/<id>/api/*` and `/skills/<id>/ui/*`, dispatches voice triggers & playback events, and enforces global DND + arbitration (`src/speaker/mod.rs`).
  - Voice and media HTTP responses carry actions. The server validates the whole sequence and binds file, private stream or URL sources. Declare extra permissions in skill.toml and grant custom skills explicitly in WebUI.
  - Dynamic triggers (e.g., `radio` favorites, `rules` entries) are published via `Triggers::update` and synced to `xa-agent` for zero-leakage hook interception.
- **Embedded Web UI (`xa-web`)**:
  - Built into `packages/xa-web/dist` and embedded directly into `xa-server` via `rust-embed`.
  - Skill panels (`../xa-buddy-skills/skills/*/ui/index.html`) are rendered inside `<SkillFrame>` iframes and receive theme updates via `postMessage({ type: 'xa:context', theme })`.

---

## 3. Common Commands

```bash
# Local Docker development (Linux musl binaries, port 37890, shared ./data)
make dev
make dev-all       # Start xa-server and xa-voice on the same Compose network
make dev-voice-runtime  # Rebuild the voice image after dependency or Dockerfile changes
make dev-voice     # Start or refresh only xa-voice with mounted Python sources
make dev-web       # Refresh mounted Web UI
make dev-agent     # Refresh speaker binary separately
make log      # Follow logs for both services
make dev-stop      # Stop all development services
# Alternative native development, after stopping Docker
make dev-native
make dev-native-stop

# Frontend builds
npm --prefix packages/xa-web run build        # Normal production build (embedded in xa-server)
npm --prefix packages/xa-web run build:demo   # Static serverless Demo build (GitHub Pages)
npm --prefix packages/xa-web run preview      # Local preview of packages/xa-web/dist
npm --prefix packages/xa-web run test:demo    # Run headless-browser smoke tests against built Demo (needs Playwright Chromium)

# Rust tests & builds
cargo test --workspace --locked
# External SDK (sibling checkout)
cargo test --manifest-path ../xa-buddy-skills/Cargo.toml -p xa-skill-sdk
cargo build --workspace

# Cross-compile static xa-agent for Xiaomi speakers (requires zig + cargo-zigbuild)
make build-agent

# Full release / Docker images
make build
make build-docker
```

---

## 4. Important Invariants & Gotchas

1. **Keep Official Cloud Mode & Agent Mode in sync**:
   - Whenever adding or modifying speaker capabilities, controls, telemetry, playback/volume/TTS behavior, or status fields, keep both **Cloud mode** (`packages/xa-backend/src/cloud.rs`) and **Agent mode** (`packages/xa-backend/src/agent.rs` + `packages/xa-agent/`) in sync (or explicitly document/handle any platform limitation).
2. **Support both Light and Dark themes in all UI changes**:
   - Every visual or layout change in `packages/xa-web` and skill sub-panels (`../xa-buddy-skills/skills/*/ui/index.html`) must be verified for both **Light** and **Dark** themes.
   - Prefer shared CSS tokens (`packages/xa-web/src/index.css`, `packages/xa-web/public/controls.css`), `dark:` / `[data-theme="dark"]` styles, and avoid hardcoded light-only backgrounds/text colors that lose contrast in Dark mode.
   - Ensure skill iframes handle `postMessage({ type: 'xa:context', theme })` cleanly.
3. **Keep Demo Mock (`packages/xa-web/src/demoMock.ts`) in sync**:
   - Whenever changing API routes, response/request JSON schemas, `DeviceSummary` / `SkillSummary` / system config fields, or built-in skill UIs, update `packages/xa-web/src/demoMock.ts` in the same change so the GitHub Pages serverless Demo stays functional and up to date.
   - Use strictly synthetic, privacy-safe placeholder data (`example.local`, `192.168.1.x`, `xxxx****0000`, `10000****`) — never real API keys, tokens, Xiaomi UIDs, LAN IPs, or personal `.ics` / media URLs.
4. **Always restore normal `xa-web/dist` after Demo builds**:
   - `xa-server` embeds `packages/xa-web/dist` at compile time. After running `npm --prefix packages/xa-web run build:demo`, run `npm --prefix packages/xa-web run build` before rebuilding `xa-server` so Demo mode is not baked into the server binary.
5. **SDK and skill releases**:
   - SDK, macros and skills live in ../xa-buddy-skills. The skills workspace consumes xa-log, xa-skill-protocol and xa-speaker-types via Git. Refresh its Cargo.lock after publishing core changes.
   - For trusted presets edit deploy/presets.toml, pin both release assets and run python3 scripts/presets.py --check.
6. **Xiaomi MiNA Cloud quirks (`xa-backend/src/cloud.rs`)**:
   - Escape `&` as `\u0026` in MiNA `remote/ubus` JSON payloads so speaker `messagingagent` does not corrupt URL query strings.
   - On LX06, `player_play_url` keeps `player_get_play_status` stuck at `status: 1` for several minutes after EOF. The server combines completion events with a track duration watchdog and sends one `track_finished` callback. The music skill selects the next track in its response.
   - Do not synchronously pause/resume around Cloud voice replies in `speaker/mod.rs` (causes TTS cut-off).
7. **Speaker `xa-agent` quirks (`packages/xa-agent`)**:
   - `xa-aivs-hook.so` uses POSIX ERE regex on musl/uClibc: multi-byte UTF-8 characters before `?`/`+`/`*` must be parenthesized (`(换)?`, not `换?`).
   - Switching a speaker from Agent to Cloud must send `EnterStandby` so hook bind-mounts (`/etc/init.d/mico_aivs_lab`, `/etc/init.d/pns`) are cleanly unmounted without killing the agent process.

---

## 5. Verification Checklist Before Finishing Changes

- **Cloud & Agent parity**: Confirm speaker feature/protocol changes work in both `cloud.rs` and `agent.rs` / `xa-agent`.
- **UI Light & Dark themes**: Check contrast, borders, controls, and iframe styles in both Light and Dark themes.
- **Demo Mock parity**: Confirm `packages/xa-web/src/demoMock.ts` reflects any API/UI/skill changes; run `npm --prefix packages/xa-web run build:demo` to verify, then restore `npm --prefix packages/xa-web run build`.
- **Backend / protocol / agent**: Run relevant `cargo test -p ...` suites and `cargo build --workspace`.
- Keep changes minimal and scoped; do not push to git remotes unless explicitly requested.
