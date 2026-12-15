# AGENTS.md

Guidance for AI coding agents working in the `xa-companion` repository.

## 1. Repository Overview

`xa-companion` is a Rust + React + Python monorepo that turns Xiaomi XiaoAi smart speakers into programmable, low-latency home voice & audio terminals with hot-pluggable skill subprocesses.

### Workspace Layout

```text
.
├── Cargo.toml                           # Rust workspace root
├── Makefile                             # Entrypoint delegating to ./scripts/xa.sh
├── Dockerfile                           # Multi-stage Alpine release image
├── deploy/docker-compose.yml            # End-user Docker Compose deployment
├── docs/
│   ├── ARCHITECTURE.md                  # System architecture & driver modes
│   ├── PROTOCOL.md                      # Agent WS + Skill HTTP protocol specs
│   └── TODO.md                          # Roadmap / backlog
├── packages/
│   ├── xa-agent/                        # Speaker-side Rust daemon (aarch64/armv7 musl)
│   ├── xa-server/                       # Core microkernel server (Axum + rust-embed)
│   │   ├── src/                         # API, arbiter, device manager, skill supervisor
│   │   ├── xa-protocol/                 # Shared WS/HTTP message & skill types
│   │   ├── xa-driver/                   # XiaomiCloudDriver & EnhancedDriver (LAN/reverse WS)
│   │   ├── xa-skill-sdk/                # Rust SDK for building skill subprocesses
│   │   └── xa-skill/                    # 6 built-in skills + multi-call launcher
│   │       ├── xa-skill-music/          # Jellyfin / Plex / Subsonic / 飞牛音乐
│   │       ├── xa-skill-radio/          # Internet radio (radio.cn)
│   │       ├── xa-skill-schedule/       # ICS / webcal calendar & reminders
│   │       ├── xa-skill-llm/            # OpenAI-compatible LLM chat
│   │       ├── xa-skill-webhook/        # Outbound HTTP webhook v2 (text / audio / JSON)
│   │       ├── xa-skill-wol/            # Wake-on-LAN
│   │       └── xa-skills-builtin/       # Single-binary multi-entry dispatcher for Docker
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

- **Dual Speaker Driver Modes (`xa-driver`)**:
  - **Cloud (`XiaomiCloudDriver`)**: No SSH required. Polls Xiaomi MiNA conversation API and sends `ubus` commands (`text_to_speech`, `player_play_url`, `player_play_operation`, `player_get_play_status`, `player_set_volume`) via `api2.mina.mi.com/remote/ubus`.
  - **Enhanced (`EnhancedDriver` + `xa-agent`)**: Connects over LAN or reverse WebSocket (`:9090`). Supports 3 switchable input providers (`xiaomi_aivs_hook`, `xiaomi_log_poll`, `xiaomi_aec_uplink`), PCM streaming, local `ubus` control, and **Standby mode** (`ServerMessage::EnterStandby` unmounts hook overlays and stops pollers while keeping the `:9090` WS listener alive).
- **Microkernel + Subprocess Skills**:
  - `xa-server` spawns each enabled skill as an independent localhost HTTP subprocess (`xa-skill-sdk`), proxies `/skills/<id>/api/*` and `/skills/<id>/ui/*`, dispatches voice triggers & playback events, and enforces global DND + arbitration (`src/arbiter.rs`).
  - Dynamic triggers (e.g., `radio` favorites, `webhook` rules) are pushed via `core.update_dynamic_triggers` and synced to `xa-agent` for zero-leakage hook interception.
- **Embedded Web UI (`xa-web`)**:
  - Built into `packages/xa-web/dist` and embedded directly into `xa-server` via `rust-embed`.
  - Skill panels (`packages/xa-server/xa-skill/*/ui/index.html`) are rendered inside `<SkillFrame>` iframes and receive theme updates via `postMessage({ type: 'xa:context', theme })`.

---

## 3. Common Commands

```bash
# Local development (rebuilds web + Rust workspace + xa-agent, restarts dev server)
make dev
make dev-stop

# Frontend builds
npm --prefix packages/xa-web run build        # Normal production build (embedded in xa-server)
npm --prefix packages/xa-web run build:demo   # Static serverless Demo build (GitHub Pages)
npm --prefix packages/xa-web run preview      # Local preview of packages/xa-web/dist

# Rust tests & builds
cargo test -p xa-protocol -p xa-agent -p xa-server
cargo test -p xa-skill-music
cargo build --workspace

# Cross-compile static xa-agent for Xiaomi speakers (requires zig + cargo-zigbuild)
make build-agent

# Full release / Docker images
make build
make build-docker
```

---

## 4. Important Invariants & Gotchas

1. **Keep Official Cloud Mode & Enhanced Mode in sync**:
   - Whenever adding or modifying speaker capabilities, controls, telemetry, playback/volume/TTS behavior, or status fields, keep both **Cloud mode** (`packages/xa-server/xa-driver/src/cloud.rs`) and **Enhanced mode** (`packages/xa-server/xa-driver/src/enhanced.rs` + `packages/xa-agent/`) in sync (or explicitly document/handle any platform limitation).
2. **Support both Light and Dark themes in all UI changes**:
   - Every visual or layout change in `packages/xa-web` and skill sub-panels (`packages/xa-server/xa-skill/*/ui/index.html`) must be verified for both **Light** and **Dark** themes.
   - Prefer shared CSS tokens (`packages/xa-web/src/index.css`, `packages/xa-web/public/controls.css`), `dark:` / `[data-theme="dark"]` styles, and avoid hardcoded light-only backgrounds/text colors that lose contrast in Dark mode.
   - Ensure skill iframes handle `postMessage({ type: 'xa:context', theme })` cleanly.
3. **Keep Demo Mock (`packages/xa-web/src/demoMock.ts`) in sync**:
   - Whenever changing API routes, response/request JSON schemas, `DeviceSummary` / `SkillSummary` / system config fields, or built-in skill UIs, update `packages/xa-web/src/demoMock.ts` in the same change so the GitHub Pages serverless Demo stays functional and up to date.
   - Use strictly synthetic, privacy-safe placeholder data (`example.local`, `192.168.1.x`, `xxxx****0000`, `10000****`) — never real API keys, tokens, Xiaomi UIDs, LAN IPs, or personal `.ics` / media URLs.
4. **Always restore normal `xa-web/dist` after Demo builds**:
   - `xa-server` embeds `packages/xa-web/dist` at compile time. After running `npm --prefix packages/xa-web run build:demo`, run `npm --prefix packages/xa-web run build` before rebuilding `xa-server` so Demo mode is not baked into the server binary.
5. **Adding or modifying a built-in skill**:
   - Register in workspace `Cargo.toml`, `packages/xa-server/xa-skill/xa-skills-builtin`, `Dockerfile`, and (if it has a UI) `BUILTIN_SKILL_UIS` in `packages/xa-web/vite.config.ts` and `packages/xa-web/src/demoMock.ts`.
   - Keep skill UIs self-contained HTML referencing `/controls.css` and `/panel-dialog.js`; use `--control-h` (`32px`) / `--control-h-sm` (`28px`) so inputs, selects, and buttons align consistently.
6. **Xiaomi MiNA Cloud quirks (`xa-driver/src/cloud.rs`)**:
   - Escape `&` as `\u0026` in MiNA `remote/ubus` JSON payloads so speaker `messagingagent` does not corrupt URL query strings.
   - On LX06, `player_play_url` keeps `player_get_play_status` stuck at `status: 1` for several minutes after EOF. Continuous playlist playback in `xa-skill-music` therefore combines `playback_finished` events with a track `duration_sec + 2s` watchdog and resolves `"default"` device IDs to the real online speaker ID.
   - Do not synchronously pause/resume around Cloud voice replies in `arbiter.rs` (causes TTS cut-off).
7. **Speaker `xa-agent` quirks (`packages/xa-agent`)**:
   - `xa-aivs-hook.so` uses POSIX ERE regex on musl/uClibc: multi-byte UTF-8 characters before `?`/`+`/`*` must be parenthesized (`(换)?`, not `换?`).
   - Switching a speaker from Enhanced to Cloud must send `EnterStandby` so hook bind-mounts (`/etc/init.d/mico_aivs_lab`, `/etc/init.d/pns`) are cleanly unmounted without killing the agent process.

---

## 5. Verification Checklist Before Finishing Changes

- **Cloud & Enhanced parity**: Confirm speaker feature/protocol changes work in both `cloud.rs` and `enhanced.rs` / `xa-agent`.
- **UI Light & Dark themes**: Check contrast, borders, controls, and iframe styles in both Light and Dark themes.
- **Demo Mock parity**: Confirm `packages/xa-web/src/demoMock.ts` reflects any API/UI/skill changes; run `npm --prefix packages/xa-web run build:demo` to verify, then restore `npm --prefix packages/xa-web run build`.
- **Backend / protocol / agent**: Run relevant `cargo test -p ...` suites and `cargo build --workspace`.
- Keep changes minimal and scoped; do not push to git remotes unless explicitly requested.
