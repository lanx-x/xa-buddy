# xa-buddy 通信协议与 API 规范（PROTOCOL）

本文档定义系统内三组核心边界协议：
1. **音箱 `xa-agent` ↔ 服务端 `xa-server`**（单服务器 WebSocket 控制与二进制音频流）
2. **微内核 `xa-server` ↔ 本地 Skill 子进程（`xa-skill-sdk`）**（包清单、生命周期与双向 HTTP 接口）
3. **Web 壳子 ↔ `xa-server`**（同源 REST API 与 SSE 实时事件流）

---

## 一、`xa-agent` ↔ `xa-server` 协议

### 1.1 单服务器连接

每台音箱助手只连接一个 `[server]`。音箱主动请求 `wss://example.local/api/v1/agent/ws`，携带 `X-Device-Id` 和已配置的 `Authorization: Bearer <secret>`。配置了管理员令牌的服务器还需要配置 `agent_reverse_secret`。在可信网络显式允许 `allow_insecure_ws = true` 后可用 ws。重连取代同一音箱的旧连接。公开安装脚本不包含密钥。设置了连接密钥时，在音箱终端按提示输入，或在执行脚本前设置环境变量 XA_AGENT_SECRET。

### 1.2 待机和激活

建立连接后上报 `hello`，初始保持待机。服务器选择音箱助手时发送 `activate`，成功后同步语音输入方式与技能触发词。切换小米云端时发送 `enter_standby`，助手停止采集和轮询、卸载 Hook，回复 ACK，保留管理连接。断线后待机并退避重连。协议类型见 `packages/xa-agent-protocol`。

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
- **`preempt_event`** 按 `dialog_id` 上报语音拦截状态。接管时发送一次 `suppressed`，原厂对话结束时发送 `dialog_finish`，其中 `counts` 包含语音指令数 `speech`、展示指令数 `display` 和其他指令数 `other`。逐条 `dropped` 仅在音箱助手本地以 TRACE 记录。服务端以 INFO 记录就绪和接管，以 DEBUG 记录汇总和备用拦截，以 WARN 记录异常。汇总和备用拦截不转发至实时事件页。原厂对话结束与技能音频播完是两个独立事件。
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
每次 URL 播放使用独立的 `playback_id`。助手在 `playback_state` 中原样返回。ACK 仅确认已下发播放，匹配的 `finished` 才确认结束。
- **`interrupt`**：`{ "dialog_id": "...", "mode": "soft" | "hard" }`（`soft`=`mphelper pause`，`hard`=重启 `mico_aivs_lab`）
- **`speak`**：`{ "text": "...", "dialog_id": "...", "interrupt_first": true }`
- **`play_url`**：`{ "url": "http://...", "dialog_id": "...", "interrupt_first": true }`
- **`playback_ctrl`**：`{ "action": "play" | "pause" | "get_status" }`
- **`send_udp`** 使用 `{"address":"192.168.1.255","port":9000,"payload":[1,2,255]}`。音箱助手发送一份 UDP 数据报并返回命令确认。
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
  - Request：`{"device_id":"...","backend":"agent","session_id":"...","dialog_id":"...","text":"...","voiceprint_name":"...","in_session":false}`
  - Response：`{"handled":true,"reply":"...","continue_session":false,"session_timeout_secs":60}`（除 `handled` 外均为可选；`continue_session: true` 声明开启多轮连续对话，由底座自动托管会话路由、边缘全量拦截以及播报完毕后的自动开麦）
- `POST /invoke/media`：**媒体焦点定向回调**（仅发送给当前持有或刚失去该设备媒体焦点的 Skill，返回 `{"ok":true}`）：
  - `{"device_id":"...","session_id":"ms-1","event":"track_finished"}` — 曲目自然播完（或 `duration_sec + 2s` 底座看门狗触发）
  - `{"device_id":"...","session_id":"ms-1","event":"resume_requested","position_ms":42919}` — 对话/主动播报等前景中断彻底结束，技能可刷新签名 URL / 构造偏移流（如 Jellyfin `startTimeTicks`、Subsonic `timeOffset`）并携带同一 `session_id` 与可选 `seek_ms` 续播；若不想处理断点偏移则直接重播原曲目即可
  - `{"device_id":"...","session_id":"ms-1","event":"focus_lost","reason":"replaced_by_skill"|"replaced_by_factory"|"stopped_by_user"|"device_offline","by":"radio"}` — 失去全局唯一媒体焦点，须立即停止自身活跃状态
- `POST /invoke/cron`：传入 `{ cron_id, triggered_at }`
- `POST /config/reload`：配置更新后通知 Skill 热重载
- `GET /audio/{token}` 是技能自己的本地音频来源，SDK 使用 `audio_router` 挂载。Webhook 通过它提供原始响应或带请求头的音频，不对音箱公开。
- `ANY /api/*`：来自主站 `/skills/<skill_id>/api/*` 的透明反向代理，供 Skill 自身 `ui/` 调用

组合回复示例为 `{"handled":true,"actions":[{"type":"set_volume","value":45},{"type":"audio","url":"https://example.local/news.mp3"}]}`。`actions` 与 `reply`、`reply_audio` 互斥，支持 `speak`、`audio`、`set_volume`、`pause`、`resume`、`stop`。服务端校验整组并按顺序执行，所有 `audio` 都经过中转。详见[动作格式](SKILL_DEV_GUIDE.md#远端响应格式按-content-type-自动分发)。

技能可返回 `{"handled":true,"reply_audio":{"url":"http://127.0.0.1:19001/clip.mp3"},"continue_session":true}`，详见 [两轮音频问答](SKILL_DEV_GUIDE.md#两轮音频问答)。`reply_audio.direct` 默认为 false。服务端通过 `GET /audio/reply/{token}` 流式中转，支持 HEAD 和转发 Range，源站需自行支持相应请求。不跟随重定向。每个随机令牌对应一条固定来源，播放完成、取消时撤销，最长有效 310 秒。HTTP 传输结束不代表播放结束。对话音频等待确认最长 300 秒，超时不自动开麦。

### 2.5 Skill → Core 内部能力 API（携带 `XA_SKILL_SECRET`）
所有播报/播放请求均自动经过 Core 静音时段（DND）检查与串行队列仲裁；`device_id` 支持传 `"default"` 自动解析在线音箱：
- `GET /internal/v1/devices`：获取当前可用音箱列表、播放状态与 `active_media: { owner_kind, owner_id?, title, state } | null`
- `POST /internal/v1/speaker/{device_id}/speak`：前景瞬时 TTS 播报
  - Request：`{ text, priority?, force?, dialog_id?, interrupt_first? }`（自动挂起背景媒体，按估算播报时长结束后恢复）
  - Response：`{ accepted: bool, skipped_reason?: "dnd_active" }`
- `POST /internal/v1/speaker/{device_id}/play_url`：前景短音频。请求体 `{"url":"http://127.0.0.1:19001/audio/clip","direct":false}`。默认中转，播放命令确认后仍可读取，播放结束、替换、停止或过期时撤销。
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
- `POST /internal/v1/speaker/{device_id}/udp` 仅对声明 `speaker_caps.send_udp` 的在线音箱可用。请求体同 `send_udp`，成功返回 `{"ok":true}`。详见[技能开发指南](SKILL_DEV_GUIDE.md#udp)。
- `PUT /internal/v1/triggers`：动态上报触发词 `{ keywords: string[], regex: string[] }` → Response：`{ ok: true }`
- `WS /internal/v1/speaker/{device_id}/stream`：建立实时流式音频通道（先发 JSON `stream_start`，再发原始音频/PCM Binary 帧）

---

## 三、Web 壳子 ↔ `xa-server` API 契约

所有管理接口挂载在同源 `/api/v1/*`。默认不启用管理鉴权；若 `xa-server` 的 TOML 配置文件（启动参数 `--config <path>`）顶层设置了非空 `admin_token`，则受保护的管理接口需携带以下任一凭据，否则返回 `401`：

- 请求头：`Authorization: Bearer <admin_token>`
- Cookie：`xa_admin_token=<admin_token>`

`admin_token` 需手动写入配置文件（例如 `admin_token = "..."`），不会自动生成，也没有查询接口。启用 `admin_token` 后，反向连接的 `xa-agent` 还需在服务端配置 `agent_reverse_secret`（否则连接被拒绝 `403`，详见 [1.1 单服务器连接](#11-单服务器连接)）。

### 3.1 REST 接口概览
- **设备管理**
  - `GET /api/v1/devices`：列出所有已绑定音箱（音箱助手和小米云端）及实时状态
  - `PUT /api/v1/devices/{id}/mode` 选择接入方式，提交 `{"mode":"agent"}` 或 `{"mode":"cloud"}`。音箱通过绑定账号或助手连接自动添加。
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
- `device_status` 的 `change` 指明事件来源。连接变化为 `connection`，播放变化为 `playback`，仅刷新设备信息为 `refresh`。首次收到播放状态不能推断设备刚上线。
- `voice_received` 在收到指令并确定会话后发送，包含 `session_id`、`dialog_id`、`device_id` 和识别原文 `text`。
- `mic_opened` 表示音箱已确认重新开麦，携带同一组会话、对话和设备标识。
- `voice_activity` 在本轮处理结束时发送。`elapsed_ms` 为本轮总耗时，包含等待回复播放和重新开麦的时间。技能调用耗时见日志 `skill.responded`。`failed` 表示处理过程中发生错误。事件还包含 `session_id`、`dialog_id`、技能命中结果与耗时。`text` 直接返回识别原文，未命中时也保留。`voiceprint_name` 和 `reply` 保留原值，`audio_dispatch` 返回实际调度详情。
- `skill_status`：Skill 启停、重载或异常状态变更

### 3.3 Skill `iframe` 轻量 `postMessage` 桥接（可选）
- 主壳子 → `iframe`：`{ type: "xa:context", theme: "light" | "dark", devices: [...] }`
- `iframe` → 主壳子：`{ type: "xa:toast", level: "info" | "success" | "error", message: "..." }`

### 3.4 运行日志

接口使用与管理页面相同的鉴权。所有查询先筛选再取最近 `tail` 条，按记录编号从小到大返回。内存总容量 2,000 条，编号在本次服务启动期间递增。

| 接口 | 行为 |
| --- | --- |
| `GET /api/v1/logs` | 返回 `{logs: [...]}`。默认 300 条，`dialog.started` 和 `dialog.stopped` 在 `fields.text` 中记录识别原文。 |
| `GET /api/v1/skills/{id}/logs` | 返回 `{skill_id, logs: [...]}`。接受 `tail`，默认 200 条。 |
| `DELETE /api/v1/logs` | 清空整个内存缓冲区，包含技能日志与对话记录。 |
| `DELETE /api/v1/skills/{id}/logs` | 从共享缓冲区删除该技能的记录。 |

`skill.responded` 的 `elapsed_ms` 是技能调用耗时。`fields.response` 保存服务端解析后的返回值，包括文字、音频、动作和续聊设置。`handled: true` 只表示技能接管了指令。技能还可以在返回前独立请求播放媒体。

| 媒体事件 | 含义 |
| --- | --- |
| `media.requested` | 请求播放，记录标题、时长、地址和起播位置 |
| `media.ack` | 播放命令已获确认，此时可能仍在缓冲 |
| `media.started` | 收到音箱正在播放的状态，重复上报不重复记录 |
| `media.early_finish` | 启动阶段收到结束信号，暂不切歌。若恢复播放会再次记录 `media.started` |
| `media.rejected`、`media.failed` | 请求被拒绝或执行失败 |

系统查询可组合以下参数。

- `category` 可选 `connection`、`conversation`、`playback`、`audio`、`skill`、`system`。连接方式单独使用 `backend=agent` 或 `backend=cloud`。
- `device_id`、`skill_id`、`event`、`session_id`、`dialog_id`、`playback_id`、`media_session_id` 精确匹配。`conversations=true` 只选有语音会话及轮次编号的记录。
- `level` 为最低级别，从低到高依次为 TRACE、DEBUG、INFO、WARN、ERROR。`q` 对整条记录做不区分大小写的子串匹配。`tail` 范围为 1 至 2,000。

例如 `GET /api/v1/logs?backend=agent&session_id=chat-1&level=INFO` 可返回以下单条记录。

```json
{"id":42,"ts_ms":1797470441943,"level":"INFO","category":"conversation","event":"mic.opened","target":"xa_server","device_id":"speaker-01","backend":"agent","skill_id":"quiz","session_id":"chat-1","dialog_id":"turn-1","message":"已重新开麦","fields":{}}
```

`ts_ms` 为 Unix 毫秒，`elapsed_ms` 为操作耗时。上下文字段仅在可用时出现。`stream` 标记 stdout、stderr 或 system。子进程的结构化日志使用 `level` 指定级别，未指定或无效时使用 INFO。额外字段位于 `fields`。技能请求中的 `session_id` 按接口区分，语音接口对应日志的 `session_id`，媒体接口对应 `media_session_id`。
