# xa-buddy 通信协议与 API 规范（PROTOCOL）

本文档定义系统内三组核心边界协议：
1. **音箱 `xa-agent` ↔ 服务端 `xa-server`**（局域网发现 + WebSocket 控制与二进制音频流）
2. **微内核 `xa-server` ↔ 本地 Skill 子进程（`xa-skill-sdk`）**（包清单、生命周期与双向 HTTP 接口）
3. **Web 壳子 ↔ `xa-server`**（同源 REST API 与 SSE 实时事件流）

---

## 一、`xa-agent` ↔ `xa-server` 协议

### 1.1 局域网 UDP 发现协议（类群晖查找）
- **默认端口**：UDP `19090`（可配置）
- **服务端广播探测包**（发送到局域网广播地址的 `19090` 端口）：
```json
{
  "type": "xa_discover_req",
  "version": 1,
  "nonce": "discover-req-001"
}
```
- **音箱端单播应答包**：
```json
{
  "type": "xa_discover_resp",
  "version": 1,
  "nonce": "discover-req-001",
  "device": {
    "device_id": "lx06-demo",
    "model": "LX06",
    "hostname": "LX06-Speaker",
    "ws_port": 9090,
    "agent_version": "0.1.0",
    "capabilities": ["tts", "play_url", "pcm_stream", "wol", "mic_control"]
  }
}
```

### 1.2 WebSocket 建连与鉴权
- **局域网直连（Listen 模式）**：`ws://<speaker-ip>:<ws_port>/ws`（局域网可选启用凭据校验）。
- **远程回连（Reverse 模式）**：`wss://<server-domain>/api/v1/agent/ws`，请求头携带设备凭据与 `X-Device-Id`。
- 建连成功后，无论哪方发起连接，双方均进入完全对称的全双工帧协议。

### 1.3 WebSocket Text 帧（JSON 控制与事件）

所有 JSON 帧统一外层信封：
```json
{
  "msg_id": "msg-001",
  "ts_ms": 1700000000000,
  "kind": "...",
  "payload": {}
}
```

#### Agent → Server 事件
- **`hello`**：建连首包，上报设备型号、主机名、Agent 版本及能力列表。
- **`voice_command`**：`instruction.log` 出现 `is_final: true` 时上报：
```json
{
  "dialog_id": "dlg-example-001",
  "text": "播放音乐",
  "voiceprint_name": ""
}
```
- **`playback_state`**：播放状态变化（`playing` / `paused` / `idle`），附带 `event: "finished"`（从 `playing` 跳变为 `idle` 时触发自动连播）。
- **`command_ack`**：对服务端控制指令的执行回执 `{ "reply_to": "msg-001", "ok": true, "error": null }`。
- **`ping` / `pong`**：双向应用层心跳保活帧（无 `payload` 字段），用于 NAT / 公网环境下及时感知半开连接。

#### Server → Agent 控制指令
核心播报/打断/流式指令预留 `dialog_id`、`server_id`、`priority` 字段（支持未来 1 音箱连接多台服务器时的幂等打断与冲突仲裁）：
- **`interrupt`**：`{ "dialog_id": "...", "server_id": "...", "mode": "soft" | "hard" }`（`soft`=`mphelper pause`，`hard`=重启 `mico_aivs_lab`）
- **`speak`**：`{ "text": "...", "dialog_id": "...", "interrupt_first": true }`
- **`play_url`**：`{ "url": "http://...", "dialog_id": "...", "interrupt_first": true }`
- **`playback_ctrl`**：`{ "action": "play" | "pause" | "get_status" }`
- **`send_wol`**：`{ "mac": "<target-mac>", "broadcast": "<broadcast-ip>", "port": 9 }`
- **`stream_start`**：`{ "stream_id": 1001, "sample_rate": 24000, "channels": 1, "format": "S16_LE", "interrupt_first": true }`
- **`stream_end`**：`{ "stream_id": 1001 }`（关闭 `aplay` stdin 优雅播完）
- **`stream_cancel`**：`{ "stream_id": 1001 }`（立即 `kill` `aplay` 进程）
- **`self_update`**：`{ "url": "http://...", "sha256": "...", "version": "..." }`（远程下载校验并热重启 `xa-agent`）

### 1.4 WebSocket Binary 帧（实时 PCM 音频流）
为避免 Base64 与 JSON 编解码开销，流式音频直接走 Binary 帧：
- **Bytes `0..2`**：固定魔数 `0x58 0x41` (`"XA"`)
- **Byte `2`**：协议版本 `0x01`
- **Byte `3`**：帧类型 `0x01`（PCM Audio Chunk）
- **Bytes `4..8`**：`u32` 大端 `stream_id`
- **Bytes `8..`**：原始 PCM 音频字节（按 `stream_start` 声明的采样率与格式直写 `aplay` stdin）

---

## 二、`xa-server` ↔ 本地 Skill 子进程协议

### 2.1 Skill 包标准目录结构
内置技能位于 `skills/<skill_id>/`，用户自定义/挂载技能与 `.zip` 上传技能位于 `data/custom-skills/<skill_id>/`（可通过 `--custom-skills-dir` / `XA_CUSTOM_SKILLS_DIR` 覆盖，同 ID 优先于内置技能）：
```text
data/custom-skills/my-skill/
├── skill.toml          # 技能清单（必需）
├── icon.svg            # 可选：技能图标（SVG/PNG 等，在 skill.toml 中通过 icon 字段声明）
├── bin/my-skill        # 推荐：Go/Rust 等编译的独立单文件可执行程序
└── ui/                 # 可选：自定义前端静态资源（含 index.html）
```

### 2.2 `skill.toml` 清单示例
```toml
id = "music"
name = "自定义音乐库"
version = "0.1.0"
description = "本地曲库检索、HTTP Range 推流与自动连播"
icon = "🎵"                   # 可选：支持 Emoji、包内相对图片路径（如 "icon.svg" / "icon.png"，自动挂载至 /skills/<id>/icon）或 http(s)/data URL
setup = "uv sync --frozen"    # 可选：首次安装或版本变更时在技能目录内异步执行的初始化/装依赖命令（最长 300s，成功后写入标记跳过）
entrypoint = "bin/skill"
ui_dir = "ui"                 # 可选，存在时自动挂载至 /skills/music/ui/

[triggers]
priority = 100                # 数值越高优先级越高
keywords = ["播放歌曲", "本地播放", "下一首", "上一首"]
regex = ["^播放(.+)$"]

[[crons]]                     # 可选，由 Core 统一按 cron 定时触发
id = "daily_refresh"
expr = "0 0 4 * * *"

[config_schema]               # 可选，供无自定义 UI 的 Skill 自动渲染表单
# 标准 JSON Schema 定义
```

### 2.3 Core 注入给 Skill 进程的环境变量
- `XA_SKILL_ID`：当前 Skill ID
- `XA_SKILL_LISTEN_ADDR`：Core 分配的本机回环监听地址
- `XA_CORE_API_URL`：Core 内部能力 API 基地址（`/internal/v1`）
- `XA_SKILL_SECRET`：该 Skill 实例专属的内部调用凭据
- `XA_DATA_DIR`：该 Skill 专属持久化目录（`data/skills/<skill_id>/`）
- `XA_CONFIG_PATH`：当前 Skill 配置文件路径

### 2.4 Core → Skill 标准回调接口（由 `xa-skill-sdk` 自动实现）
除 `/health` 外均携带 `Authorization: Bearer $XA_SKILL_SECRET`：
- `GET /health`：存活探测，返回 `{"status":"ok","skill_id":"...","dynamic_triggers":{"keywords":[...],"regex":[...]}?}`
- `POST /invoke/voice`：
  - Request：`{"device_id":"...","dialog_id":"...","text":"...","voiceprint_name":"...","in_session":false}`
  - Response：`{"handled":true,"reply":"...","continue_session":false,"session_timeout_secs":60}`（除 `handled` 外均为可选；`continue_session: true` 声明开启多轮连续对话，由底座自动托管会话路由、边缘全量拦截以及播报完毕后的自动开麦）
- `POST /invoke/media`：**媒体焦点定向回调**（仅发送给当前持有或刚失去该设备媒体焦点的 Skill，返回 `{"ok":true}`）：
  - `{"device_id":"...","session_id":"ms-1","event":"track_finished"}` — 曲目自然播完（或 `duration_sec + 2s` 底座看门狗触发）
  - `{"device_id":"...","session_id":"ms-1","event":"resume_requested","position_ms":42919}` — 对话/主动播报等前景中断彻底结束，技能可刷新签名 URL / 构造偏移流（如 Jellyfin `startTimeTicks`、Subsonic `timeOffset`）并携带同一 `session_id` 与可选 `seek_ms` 续播；若不想处理断点偏移则直接重播原曲目即可
  - `{"device_id":"...","session_id":"ms-1","event":"focus_lost","reason":"replaced_by_skill"|"replaced_by_factory"|"stopped_by_user"|"device_offline","by":"radio"}` — 失去全局唯一媒体焦点，须立即停止自身活跃状态
- `POST /invoke/cron`：传入 `{ cron_id, triggered_at }`
- `POST /config/reload`：配置更新后通知 Skill 热重载
- `ANY /api/*`：来自主站 `/skills/<skill_id>/api/*` 的透明反向代理，供 Skill 自身 `ui/` 调用

### 2.5 Skill → Core 内部能力 API（携带 `XA_SKILL_SECRET`）
所有播报/播放请求均自动经过 Core 静音时段（DND）检查与串行队列仲裁；`device_id` 支持传 `"default"` 自动解析在线音箱：
- `GET /internal/v1/devices`：获取当前可用音箱列表、播放状态与 `active_media: { owner_kind, owner_id?, title, state } | null`
- `POST /internal/v1/speaker/{device_id}/speak`：前景瞬时 TTS 播报
  - Request：`{ text, priority?, force?, dialog_id?, interrupt_first? }`（自动挂起背景媒体，按估算播报时长结束后恢复）
  - Response：`{ accepted: bool, skipped_reason?: "dnd_active" }`
- `POST /internal/v1/speaker/{device_id}/play_url`：前景瞬时音频 URL（短音效/Webhook 短音频，不抢占背景持久媒体焦点）
  - Request：`{ url, priority?, force?, dialog_id?, interrupt_first? }`
  - Response：`{ accepted: bool, skipped_reason?: string }`
- `POST /internal/v1/media/play`：背景持久媒体（申请焦点 / 连播切歌 / 断点续播）
  - Request：`{ device_id, session_id?, url, title?, duration_sec?, seek_ms?, resumable?, force?, dialog_id? }`
    - 新发起播放不传 `session_id`；切歌或响应 `resume_requested` 必须回传原 `session_id`。
    - 传 `duration_sec > 0` 自动托管 `duration_sec + 2s` EOF 看门狗（配合 `seek_ms` 自动扣除已播时长）。
  - Response：`{ accepted: bool, session_id?: string, skipped_reason?: "stale_session" }`
- `POST /internal/v1/media/stop`：主动停止并释放背景媒体焦点
  - Request：`{ device_id, session_id? }` → Response：`{ ok: true }`
- `POST /internal/v1/speaker/{device_id}/control`：播放与音量控制
  - Request：`{ action: "play" | "pause" | "get_status" | "volume", value?: 0..100 }` → Response：`{ ok: true, volume?: u8 }`
- `POST /internal/v1/speaker/{device_id}/wol`：`{ mac, broadcast?, port?, via_device_id? }` → Response：`{ ok: true, via: string }`
- `PUT /internal/v1/triggers`：动态上报触发词 `{ keywords: string[], regex: string[] }` → Response：`{ ok: true }`
- `WS /internal/v1/speaker/{device_id}/stream`：建立实时流式音频通道（先发 JSON `stream_start`，再发原始音频/PCM Binary 帧）

---

## 三、Web 壳子 ↔ `xa-server` API 契约

所有管理接口挂载在同源 `/api/v1/*`，默认支持可选管理员 Cookie 鉴权：

### 3.1 REST 接口概览
- **设备管理**
  - `GET /api/v1/devices`：列出所有已绑定音箱（增强模式 + 官方 API 模式）及实时状态
  - `POST /api/v1/devices`：绑定音箱（支持增强模式手动 `ip:port`、反向回连或小米账号云端导入）
  - `DELETE /api/v1/devices/{id}`：解绑设备
  - `POST /api/v1/devices/{id}/test-tts`：发送测试语音
- **技能管理与第三方技能源**
  - `GET /api/v1/skills`：获取所有已安装 Skill 清单、运行状态、图标、UI 挂载路径与 `config_schema`
  - `GET /skills/{id}/icon`：读取 Skill 包内声明的本地图标静态资源
  - `POST /api/v1/skills/install`：上传 `.zip` 包或触发扫描 `skills/` 目录热安装
  - `POST /api/v1/skills/{id}/enable` / `disable`：热启停 Skill 子进程并更新路由
  - `PUT /api/v1/skills/{id}/config`：保存配置并触发 Skill 热重载
  - `DELETE /api/v1/skills/{id}?purge_data=false`：卸载 Skill（可选清理 `data/skills/{id}/`）
  - `GET / POST /api/v1/skill-sources`：列出或新增第三方技能源地址
  - `DELETE /api/v1/skill-sources/{id}`：移除指定第三方技能源
  - `GET /api/v1/skill-sources/catalog`：拉取并聚合所有已配置源的远程技能清单（含已安装状态与版本更新标记）
  - `POST /api/v1/skill-sources/install`：`{ "download_url": "https://...", "sha256": "<optional-64-hex>" }` 下载远程 `.zip` 技能包、校验 SHA-256 并热安装

#### Skill Registry 索引 JSON 规范（v1）
技能仓库索引（默认官方源：`https://lanx-x.github.io/xa-buddy-registry/index.json`）返回如下结构的 JSON 文档（资产 `url` 与图片 `icon` 均支持相对路径，自动基于索引 URL 解析）：
```json
{
  "schema_version": 1,
  "name": "xa-buddy 官方技能仓库",
  "description": "面向 xa-buddy 的社区与扩展技能集合",
  "updated_at": "2026-12-15T14:00:00Z",
  "skills": [
    {
      "id": "weather",
      "name": "天气播报",
      "version": "1.0.0",
      "description": "查询实时天气与未来预报",
      "author": "community",
      "icon": "🌤️",
      "homepage": "https://github.com/example/xa-skill-weather",
      "keywords": ["天气", "下雨吗"],
      "min_server_version": "0.1.4",
      "assets": {
        "linux-x86_64-musl": {
          "url": "https://github.com/example/xa-skill-weather/releases/download/v1.0.0/weather-linux-x86_64-musl.zip",
          "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
          "size": 4194304
        },
        "linux-aarch64-musl": {
          "url": "https://github.com/example/xa-skill-weather/releases/download/v1.0.0/weather-linux-aarch64-musl.zip",
          "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
          "size": 4012032
        }
      }
    }
  ]
}
```
- **标准平台键（`assets` key）**：`linux-x86_64-musl`、`linux-aarch64-musl`（推荐静态构建，Alpine/Debian 通用）、`linux-x86_64-gnu`、`linux-aarch64-gnu`、`darwin-aarch64`、`darwin-x86_64`、`windows-x86_64`、`any`（跨平台脚本技能）。
- **宿主机自动匹配优先级**：
  1. 精确匹配 `{os}-{arch}-{libc}`（Linux）或 `{os}-{arch}`（macOS / Windows）；
  2. Linux `glibc` 宿主回退匹配 `{os}-{arch}-musl`；
  3. 通用回退匹配 `any`。
- **完整性校验**：当匹配资产提供 `sha256`（64 位十六进制）时，`xa-server` 下载后强制校验哈希，不匹配将拒绝安装。
- **全局策略**
  - `GET / PUT /api/v1/system/dnd`：读取/更新全局静音时段与插播恢复策略
  - `GET /api/v1/system/queue`：查看当前播报队列状态

### 3.2 SSE 实时事件流（`GET /api/v1/events`）
推送事件类型（`event:` 字段）：
- `device_discovered`：局域网扫描实时发现新音箱
- `device_status`：音箱在线状态或播放状态变更
- `voice_activity`：收到语音识别结果、路由命中的 Skill、执行耗时与结果
- `skill_status`：Skill 启停、重载或异常状态变更

### 3.3 Skill `iframe` 轻量 `postMessage` 桥接（可选）
- 主壳子 → `iframe`：`{ type: "xa:context", theme: "light" | "dark", devices: [...] }`
- `iframe` → 主壳子：`{ type: "xa:toast", level: "info" | "success" | "error", message: "..." }`
