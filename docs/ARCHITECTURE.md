# xa-companion 系统架构设计（ARCHITECTURE）

## 1. 总体架构原则

- **微内核 + 进程级插件隔离**：`xa-server` 仅负责硬件驱动抽象、设备接入与状态管理、音频播报仲裁（DND/优先级队列）、Skill 生命周期与日志托管、以及 Web 控制台内嵌托管；所有业务能力以独立子进程 Skill 形态热插拔运行，消除 ABI 风险并实现故障隔离。
- **双接入通道并存**：
  - **增强模式（`xa-agent`）**：静态编译的 Rust 常驻程序运行在开启 SSH 的小爱音箱（如 LX06）上，支持**反向 WebSocket 回连**（兼容 Docker / 跨网段 / 域名与远程平滑迁移）及局域网直连，内置 `LD_PRELOAD` 进程劫持（`xa-aivs-hook.so`）、原厂 AEC 音频上行（`xa-pns-hook.so`）与 `aplay` 低延迟 PCM 流播放。
  - **云端模式（`XiaomiCloudDriver`）**：免 SSH 扫码绑定一个或多个小米账号，通过小米云端 MiNA / MIoT 接口控制原厂音箱，并与增强模式同 SN 自动合并。
- **前后端单二进制交付**：`packages/xa-web/`（React + TypeScript + Tailwind CSS + Vite）构建后通过 `rust-embed` 静态内嵌进 `xa-server`，零外部 Nginx 依赖。

---

## 2. 仓库目录结构

```text
xa-companion/
├── Cargo.toml                  # Rust Workspace 根配置
├── Makefile                    # 常用开发 / 构建 / 测试 / Docker 快捷命令
├── Dockerfile                  # 多阶段构建（最小运行镜像，不打包脚本运行时）
├── docker-compose.yml          # 本地源码构建编排（xa-server + 可选 xa-voice）
├── deploy/
│   └── docker-compose.yml      # GHCR 预构建镜像编排（免 clone 直接 wget 部署）
├── packages/
│   ├── xa-agent/               # 音箱端常驻程序（静态 musl，内嵌 aivs/pns hook）
│   ├── xa-server/              # 微内核服务端（tokio + axum + rust-embed）
│   │   ├── xa-protocol/        # 共享协议（WS 控制帧、Binary PCM 帧、UDP 发现、Skill 契约）
│   │   ├── xa-driver/          # SpeakerDriver 统一抽象（EnhancedDriver + XiaomiCloudDriver）
│   │   ├── xa-skill-sdk/       # Rust Skill 开发 SDK
│   │   └── xa-skill/           # 官方内置 5 个独立 Skill + xa-skills-builtin 多入口分发
│   │       ├── xa-skill-llm/
│   │       ├── xa-skill-music/
│   │       ├── xa-skill-schedule/
│   │       ├── xa-skill-webhook/
│   │       ├── xa-skill-wol/
│   │       └── xa-skills-builtin/
│   ├── xa-web/                 # Web 控制台（React + TS + Tailwind CSS，支持浅色/暗色/跟随系统）
│   └── xa-voice/               # 可选独立语音引擎（openWakeWord / Sherpa-ONNX KWS + VAD + ASR）
├── scripts/
│   └── xa.sh                   # 统一脚本（dev 开发服务 / build 全量构建 / push-docker 推送镜像）
├── tests/integration/          # 集成测试脚本
└── docs/                       # 架构、协议与 TODO 文档
```

---

## 3. 核心子系统

### 3.1 音箱端（`xa-agent`）
- **三种输入方案（可热切换）**：
  1. `xiaomi_aivs_hook`：内嵌 `xa-aivs-hook.so`（`LD_PRELOAD` 注入 `mico_aivs_lab`），在 JSON 解析层同步匹配触发词并丢弃官方响应，零漏音。
  2. `xiaomi_log_poll`：轮询 `/tmp/mico_aivs_lab/instruction.log` 配合 ALSA 静音与软打断。
  3. `xiaomi_aec_uplink`：内嵌 `xa-pns-hook.so` 捕获 `mipns-xiaomi` 的 16kHz 纯净 AEC 音频流上行至 `xa-voice` 独立识别。
- **双通道连接与地址迁移**：
  - 安装脚本默认配置 `[[remote_servers]]` 反向 WebSocket 回连至 `xa-server`（`/api/v1/agent/ws`），兼容 Docker bridge 与跨公网部署。
  - 支持服务端下发 `UpdateRemoteServer` 指令热更新 `agent.toml` 并立即重连新地址（如 IP 切换为域名）。
- **播放状态与断点保护**：通过 `ubus call mediaplayer player_get_play_status` 监测曲目进度，抑制唤醒/TTS 导致的误报 `PlaybackFinished`，并在播放器从 `0:00` 重启时自动 `seek_position` 恢复断点。

### 3.2 微内核服务端（`xa-server`）
- **音频仲裁器（`AudioArbiter`）**：统一调度 `speak`、`play_url` 与实时 PCM 流；支持全局静音时段（DND）、优先级队列及音乐插播暂停/恢复。
- **双目录 Skill 管理器（`SkillManager`）**：
  - 同时扫描内置 `skills_dir` 与自定义/挂载目录 `custom_skills_dir`（默认 `data/custom-skills`，支持 `--custom-skills-dir` / `XA_CUSTOM_SKILLS_DIR`），同 ID 自定义优先；`.zip` 热安装解压至 `custom_skills_dir`。
  - 支持动态触发词上报（`PUT /internal/v1/triggers` 与 `/health` 携带），实时同步至音箱端劫持规则与语音引擎热词。
  - 管道捕获每个技能子进程的 `stdout` / `stderr` 与生命周期事件至 500 行环形缓冲（同时透传到 `tracing`），提供 Web 实时日志终端与一键热重启。
- **多小米账号云端管理（`XiaomiCloudManager`）**：支持扫码绑定、独立同步与独立解绑多个小米账号。
