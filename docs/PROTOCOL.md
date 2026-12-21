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

建立连接后上报 `hello`，其中 `agent_arch` 为程序目标架构（`aarch64`、`arm` 或 `x86_64`），`agent_version` 为含构建标识的完整版本号。初始保持待机。服务器选择音箱助手时发送 `activate`，成功后助手自动选择本地语音输入链（优先小爱语音接管，失败或运行异常时回滚日志监听）并同步技能触发词；启用 `xa-voice` 时服务器发送 `set_input_mode`（`audio_stream`）让音箱自动切换到音频流采集。切换小米云端时发送 `enter_standby`，助手停止采集和轮询、卸载 Hook，回复 ACK，保留管理连接。断线后待机并退避重连。协议类型见 `packages/xa-agent-protocol`。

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
- **`hello`**：建连首包，上报设备型号、主机名、Agent 版本、能力列表及可选的回声参考探测诊断快照（`echo_probe`）。
- **`capabilities_updated`**：运行时能力更新事件 `{ "speaker_caps": ..., "echo_probe": ... }`，例如 `activate` 激活阶段完成或重试回声参考探测后，在 `activate` ACK 之前同步给服务端。
- **`audio_uplink_start` / `audio_uplink_stop`**：上报音箱麦克风上行 PCM 流起止。当携带 `echo_reference: { "mic_gain_db": ..., "render_gain_db": ... }` 时，流格式必须严格遵守规范化双通道线契约：`sample_rate = 16000`、`channels = 2`、`format = "S16_LE"`、`s32_shift = 0`，固定 CH0 为麦克风、CH1 为硬件同步播放参考；`echo_reference` 仅传递服务端 AEC3 所需的增益调参元数据。不符合规范契约的参考流将被服务端拒绝进入 AEC3，并仅提取 CH0 降级为半双工。
- **`voice_command`**：`instruction.log` 出现 `is_final: true` 时上报：
```json
{
  "dialog_id": "dlg-example-001",
  "text": "播放音乐",
  "voiceprint_name": ""
}
```
- **`playback_state`**：播放状态变化（`playing` / `paused` / `idle`），附带 `event: "finished"`（从 `playing` 跳变为 `idle` 时触发自动连播）。
- **`mic_state`**：助手激活期间每 2 秒检查物理麦克风静音开关，变化时上报 `{ "muted": true | false }`。服务端更新 `mic_muted`，并在静音或音频上行状态变化时通过 SSE 通知前端刷新。
  - `/api/v1/devices` 的 `mic_recording` 表示当前连接有活跃 PCM 上行，包含持续采集模式，不代表音频已保存，也不涵盖原厂唤醒检测。界面优先显示物理静音「禁用」，其次为「录音中」，未静音且无上行时显示「待机」。云端无法获取麦克风状态，显示「未上报」。
- **`command_ack`**：对服务端控制指令的执行回执 `{ "reply_to": "msg-001", "ok": true, "error": null, "capture_started": ..., "recovery_required": false }`：
  - 确认 `audio_capture_start` 成功时，Agent **必须**先刷新 `audio_uplink_stop` / `audio_uplink_start` 控制事件，并在 `capture_started` 中返回必填的 `{ "session_id", "stream_id", "effective_duplex", "echo_reference" }`；缺失凭证或 `session_id` 不匹配均视为失败。
  - 当硬件清理或回声探测回滚失败时，Agent 返回 `ok: false, recovery_required: true` 并立即失效当前执行代次，阻断后续采集/模式切换/激活直到待机硬件清理确认成功。服务端收到 `recovery_required: true` 时**禁止**自动回退半双工，并主动断开当前绑定连接触发 Agent 断连清理与重连同步。
- **`ping` / `pong`**：双向应用层心跳保活帧（无 `payload` 字段），用于 NAT / 公网环境下及时感知半开连接。

#### Server → Agent 控制指令
每次 URL 播放使用独立的 `playback_id`。助手在 `playback_state` 中原样返回。ACK 仅确认已下发播放，匹配的 `finished` 才确认结束。
- **`interrupt`**：`{ "dialog_id": "...", "mode": "soft" | "hard" }`（`soft`=`mphelper pause`，`hard`=重启 `mico_aivs_lab`）
- **`speak`**：`{ "text": "...", "dialog_id": "...", "interrupt_first": true, "voice": "XiaoMi_M88" }`。`voice` 可选；仅当设备 `speaker_caps.native_tts.per_request_voice` 为真且该音色在 `voices` 列表中时使用，否则由音箱回退默认音色。
- **`play_url`**：`{ "url": "http://...", "dialog_id": "...", "interrupt_first": true }`
- **`playback_ctrl`**：`{ "action": "play" | "pause" | "get_status" }`
- **`send_udp`** 使用 `{"address":"192.168.1.255","port":9000,"payload":[1,2,255]}`。音箱助手发送一份 UDP 数据报并返回命令确认。
- **`set_input_mode`**：`{ "mode": "local" | "audio_stream" }`，服务端按高层行为模式控制音箱输入；具体采集后端与失败回滚由 agent 内部选择。
- **`audio_capture_start` / `audio_capture_stop`**：`{ "session_id": "...", "duplex": "full" | "half" }`（`duplex` 可省略，缺省使用音箱助手的能力偏好），服务端按双向音频会话控制音箱采集；全双工需回声消除采集，启动失败时服务端自动回退半双工。agent 自主选择采集实现并上报行为级 `speaker_caps.audio_session` 能力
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

技能协议面向自部署环境中的可信子进程。服务端管理设备、权限、播放和会话，技能负责业务判断。实现任意语言的技能只需要遵守本节。Rust 函数名、宏、提取器和业务面板路径不构成跨语言契约。Rust 接口见 [SDK 设计](https://github.com/lanx-x/xa-buddy-skills/blob/main/docs/SKILL_SDK_PLAN.md)。

最小语音技能只需清单、可执行入口、健康检查和语音回调。服务端启动技能时提供监听地址和实例密钥。业务报文使用 UTF-8 JSON，音频端点直接传输字节。没有额外握手、请求签名或常驻技能控制连接。

### 2.1 Skill 包标准目录结构
核心镜像默认不带技能。构建时选定的预置技能位于 `skills/<skill_id>/`，用户自定义/挂载技能与 `.zip` 上传技能位于 `data/custom-skills/<skill_id>/`（可通过 `--custom-skills-dir` / `XA_CUSTOM_SKILLS_DIR` 覆盖，同 ID 优先于内置技能）：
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
permissions = ["play_media", "media_control", "proactive"]
name = "自定义音乐库"
version = "0.1.0"
description = "本地曲库检索、HTTP Range 推流与自动连播"
icon = "🎵"                   # 可选：支持 Emoji、包内相对图片路径（如 "icon.svg" / "icon.png"，自动挂载至 /skills/<id>/icon）或 http(s)/data URL
# runtime = "python"          # Python 技能声明运行环境，原生技能省略
# setup = "uv sync --frozen"  # 可选的依赖安装命令，最长执行 300 秒
entrypoint = "bin/skill"
ui_dir = "ui"                 # 可选，存在时自动挂载至 /skills/music/ui/

[triggers]
priority = 100                # 数值越高优先级越高
keywords = ["播放歌曲", "本地播放", "下一首", "上一首"]
regex = ["^播放(.+)$"]

[config_schema]               # 可选，供无自定义 UI 的 Skill 自动渲染表单
# 标准 JSON Schema 定义
```

清单顶层的 `permissions` 为可选字符串数组，省略即为空。当前 Core 定义八种额外权限：`proactive`（主动操作）、`play_media`（持久媒体播放）、`media_control`（暂停、恢复、停止）、`set_volume`（音量控制）、`send_udp`（局域网 UDP 发包）、`pcm_stream`（实时 PCM 播放）、`realtime_audio`（双向音频会话）、`compose`（组合调用：调用其他技能或发送 HTTP 请求）。声明不等于授权，各调用场景及权限组合见[技能开发指南](SKILL_DEV_GUIDE.md#21-permissions-可选值)。

### 2.3 Core 注入给 Skill 进程的环境变量
- `XA_SKILL_ID`：当前 Skill ID
- `XA_SKILL_LISTEN_ADDR`：Core 分配的本机回环监听地址
- `XA_CORE_API_URL`：Core 内部能力 API 基地址（`/internal/v1`）
- `XA_SKILL_SECRET`：该 Skill 实例专属的内部调用凭据
- `XA_DATA_DIR`：该 Skill 专属持久化目录（`data/skills/<skill_id>/`）
- `XA_CONFIG_PATH`：当前 Skill 配置文件路径

### 2.4 Server 调用技能

除健康检查外，下表接口使用 `Authorization: Bearer $XA_SKILL_SECRET`。只实现技能使用的回调。业务面板的 `/api/*` 由主站 `/skills/<id>/api/*` 单独代理。主站移除浏览器凭据，改用当前技能实例的 Bearer 密钥。SDK 验证并移除该请求头后调用业务方法。方法、参数和返回值由技能自行设计。

| 接口 | 请求 | 成功响应 |
| --- | --- | --- |
| `GET /health` | 无请求体 | `{"status":"ok","skill_id":"rules"}`，可附加 `dynamic_triggers`，与下文 `PUT /triggers` 同形 |
| `POST /invoke/voice` | 当前设备的一轮语音 | 必填 `handled`，按需返回动作和追问意图；唯一动作 `open_audio_session` 时核心另连接 `GET /invoke/audio` WebSocket 建立双向音频会话；`audio.output.done` 排空当前播放，`audio.output.cancel` 立即打断播放 |
| `POST /invoke/media` | 当前或刚失去焦点的媒体会话事件 | `{"actions":[]}` 或一个 `play_media` 动作 |
| `POST /invoke/event` | 订阅的普通播放事件 | `{"actions":[]}` 或针对事件音箱的动作数组 |
| `POST /invoke/cron` | 清单中到期的定时任务 | `{"actions":[]}` 或目标音箱和动作数组 |
| `POST /config/reload` | 无请求体，重新读取 `XA_CONFIG_PATH` | 成功返回 2xx，加载失败返回非 2xx |
| `GET`、`HEAD /audio/{id}` | 读取私有流，可带 Range | 音频或响应头，支持范围读取时按请求返回 206 |

#### 语音处理

```json
{"device_id":"speaker-1","backend":"agent","session_id":"conversation-1","dialog_id":"turn-1","text":"这瓜保熟吗","voiceprint_name":"","in_session":false}
```

`session_id` 在连续对话中复用，`dialog_id` 标识本轮。不要解析编号格式。连接方式 `backend` 可为 `agent`、`cloud` 或 null。未识别声纹时 `voiceprint_name` 为空。追问用 `in_session: true` 标识。

| 意图 | 返回示例 |
| --- | --- |
| 未命中，允许继续路由 | `{"handled":false}` |
| 已处理，无需音箱输出 | `{"handled":true}` |
| 播报后结束 | `{"handled":true,"actions":[{"type":"speak","text":"好的"}]}` |
| 播放文件后等待追问 | `{"handled":true,"actions":[{"type":"play_audio","source":{"type":"file","path":"seg1.mp3"},"expect_reply":{}}]}` |

只有 `handled: true` 的响应会执行动作。只有语音回调中最后一个动作可以请求追问。处理异常返回非 2xx，正常未命中使用 200。

#### 媒体与普通事件

语音请求头 `X-XA-Media-Session` 为本轮可能创建的媒体会话预留编号。主动请求成功时从 `media_session_id` 获取编号。技能用设备和编号关联队列。媒体回调中的 `session_id` 属于媒体会话，与语音会话独立。

```json
{"device_id":"speaker-1","session_id":"ms-1","event":"track_finished"}
```

```json
{"actions":[{"type":"play_media","title":"第二首","source":{"type":"stream","id":"track_2"}}]}
```

- `track_finished` 可返回下一首，`resume_requested` 可根据可选的 `position_ms` 返回恢复来源。空数组表示放弃续播。返回动作无需携带会话编号，服务端丢弃已失效的续播结果。
- `focus_lost` 只允许清理对应队列并返回空数组。`reason` 为 `replaced_by_skill`、`replaced_by_factory`、`stopped_by_user` 或 `device_offline`。被其他技能替换时 `by` 给出技能 ID。
- 普通播放事件按清单 `triggers.events` 订阅。`playback_finished` 对应 `finished`，`playback_state_changed` 对应 `state_changed`。示例为 `{"device_id":"speaker-1","event":"finished","status":"idle"}`，状态可为 `playing`、`paused`、`idle`。歌单只从媒体回调推进，避免重复切歌。

#### 定时任务与事件响应

技能在 `skill.toml` 中为每项任务声明一个 `[[crons]]`。服务端负责计算时间和派发，技能按 `cron_id` 处理业务。

```toml
[[crons]]
id = "refresh_ics"
expr = "0 */30 * * * *"

[[crons]]
id = "check_reminders"
expr = "0 * * * * *"
```

- `id` 在同一技能内唯一，不能为空或带首尾空白。`expr` 固定为六字段，依次为秒、分、时、日、月、星期。星期 1 到 7 表示周日到周六，也可用 SUN 到 SAT。支持 `*`、列表、区间和步长。日与星期同时指定时必须同时匹配。五字段、带年份的七字段、重复 ID 或无效表达式会导致清单校验失败。
- 以 server 进程的本地时区为准。按当前实际秒匹配，`triggered_at` 是带 UTC 偏移的 RFC 3339 计划时间，精确到秒。使用该字段判断业务时间。夏令时跳过的本地时间不补发，重复的本地时间可能对应两个不同的偏移。
- 技能通过健康检查后参与调度。停用、卸载、进程退出或重启时取消旧实例的派发。重启和重新扫描读取有效清单，普通配置重载不改变调度。重启前若新清单校验失败，保留运行中的原实例。
- 不同任务可并发。同一实例的相同 ID 从派发到动作处理结束前不再派发。忙时跳过，错过的时间不补发。HTTP 回调超时为 60 秒，失败记录日志，不自动重试。超时无法撤销技能已执行的业务操作，重要副作用由技能按任务和计划时间去重。

`POST /invoke/cron` 请求体示例

```json
{"cron_id":"check_reminders","triggered_at":"2026-12-17T08:00:00+08:00"}
```

需要操作音箱时，Cron 响应必须指定一个 `device_id`，可填实际音箱 ID 或 `default`。同组动作共用一个目标。

```json
{"device_id":"default","actions":[{"type":"speak","text":"早上好，今天有三个日程"}]}
```

`POST /invoke/event` 由服务端绑定事件来源音箱，响应不得指定 `device_id`。例如收到播放状态变化后返回以下动作。

```json
{"actions":[{"type":"set_volume","value":35}]}
```

两类回调均返回 2xx 和 JSON，必须包含 `actions`。无需操作时返回 `{"actions":[]}`，不需要音箱在线或主动权限。响应不接受 `handled` 等未定义字段，动作不能带 `expect_reply`。非空动作要求 `proactive` 及下表对应权限，并遵守勿扰设置。服务端在执行前检查技能实例是否仍然有效。播放媒体可读取请求头 `X-XA-Media-Session` 关联预留编号。回调返回成功不代表动作执行成功。

### 动作与音频来源

技能通过 HTTP 返回 `actions`。服务端先检查整组权限、参数和音频来源，再按顺序执行。仅语音响应在没有动作时可以省略该字段。非空数组最多 16 项。执行失败时停止后续动作，已执行的操作不会回滚。未命中时只返回 `{"handled":false}`。

| 动作 | 参数和行为 | 需要的权限 |
| --- | --- | --- |
| `speak` | `text` 为非空文字，可带 `expect_reply` 和可选 `voice`（需设备上报 `speaker_caps.native_tts.per_request_voice`） | 基础回复 |
| `play_audio` | `source` 指向一段前台回复，可带 `expect_reply` | 基础回复 |
| `play_media` | `source` 必填，可带 `title`、`duration_sec`、`seek_ms`、`resumable`（默认 true），只能放最后 | `play_media` |
| `pause`、`resume`、`stop` | 暂停、恢复、停止。恢复和停止只能放最后 | `media_control` |
| `set_volume` | `value` 为 0 到 100 的整数 | `set_volume` |
| `send_udp` | `packet` 包含 `address`、`port`、`payload` 字节数组。可用 `via` 指定音箱 ID 或 `server`，默认当前音箱 | `send_udp` |
| `delay` | 等待 `duration_ms` 毫秒（1 到 60000）后继续执行后续动作 | 基础回复 |
| `invoke_skill` | 仅允许出现在 `/invoke/voice` 响应中。`skill_id` 必填并显式指定目标技能，`text` 为非空指令文本。服务端先展开目标技能返回的动作，再按顺序执行 | `compose` |
| `http_request` | 仅允许出现在 `/invoke/voice` 响应中。在前一个动作完成后发送 HTTP 请求；`method` 支持 `GET`/`POST`/`PUT`/`PATCH`/`DELETE`（默认 `POST`），`url` 必填，可带 `headers`、`body`、`timeout_ms`（500 到 60000 毫秒，默认 10000）、`retries`（0 到 5，默认 0）、`response_mode`（`auto`/`ignore`，默认 `auto`）和 `allow_udp`（默认 `false`）。网络失败、超时或非 2xx 会按 `retries` 重试；最终失败或响应动作无效会停止后续动作 | `compose` |

**组合步骤（`invoke_skill` / `http_request`）**：只有已启用且运行中的目标技能可以被 `invoke_skill` 调用。服务端用目标技能的地址、实例密钥和预留媒体编号调用其 `/invoke/voice`，复用当前 `device_id`、`backend`、`session_id`、`dialog_id` 并传入 `in_session: false`。目标技能返回 `handled: false`、HTTP 错误或无效动作时整组在预校验阶段失败，不执行任何动作；执行阶段失败时停止后续步骤。目标动作按目标技能自身的授权校验并绑定其音频来源，媒体会话归目标技能所有。所有静态步骤先展开并校验再执行，展开后的叶动作总数上限为 32。不允许嵌套调用（目标响应中不能再次出现 `invoke_skill`，HTTP 响应动作也不能包含 `invoke_skill` 或 `http_request`）。目标响应只有在整条展开序列的最后一步才可携带 `expect_reply`；此时后续追问会话归目标技能，下一轮语音直接路由给该目标技能并携带 `in_session: true`。`invoke_skill` 和 `http_request` 不允许出现在定时任务、事件回调、媒体回调或 `POST /actions` 中。服务端按步骤顺序依次执行，整条展开序列的总执行预算为 180 秒；`delay` 会暂停后续步骤指定毫秒；`http_request` 在前一步动作完成后才发出，网络失败、超时或非 2xx 会按 `retries` 重试（递增退避），HTTP 响应按 `response_mode` 处理：`ignore` 忽略响应体，`auto` 将文本转为播报、JSON 转为后续动作、音频转为播放并在当前位置执行。HTTP 响应动作不能追问、调用技能或嵌套 HTTP，音频来源仅允许服务器中转的 HTTP(S) URL，`send_udp` 需步骤开启 `allow_udp`；终止动作只能位于整条序列末尾；任何 HTTP/响应动作失败都会停止后续步骤。

**追问**仅用于 `POST /invoke/voice` 中 `handled: true` 的最后一个动作，且动作必须为 `speak` 或 `play_audio`。省略 `expect_reply` 即结束会话。`"expect_reply":{}` 默认等待 10 秒，`"expect_reply":{"timeout_secs":30}` 指定等待 30 秒。秒数为无符号整数，服务端限制在 5 到 300 秒之间。布尔值、空值、顶层追问字段和独立追问动作均无效。媒体、事件、定时任务回调以及主动执行均不可请求追问。

回复成功后才开始计算等待时间。短音频以匹配的播放结束事件为准。支持开麦且未静音的音箱可自动开麦，小米云端需用户再次唤醒。每次追问沿用 `session_id`，生成新的 `dialog_id`。超时、停止指令或其他技能接管会结束会话。

UDP 限 1 至 1400 字节，目标为局域网、链路本地或广播 IPv4，端口非零。服务端直发还支持回环地址。音箱代发需要 `speaker_caps.send_udp`，小米云端不支持代发。

两种播放动作共用以下四种 `source`。

- `{"type":"url","url":"https://example.local/news.mp3"}` 默认由服务端拉取，不跟随重定向。确认音箱可访问远端时可加 `"direct":true` 直连。HTTP 步骤响应动作中的音频仅允许中转的 URL 来源。
- `{"type":"file","path":"clips/intro.mp3"}` 从技能包读取相对路径。支持 mp3、wav、flac、aac、m4a、ogg、opus。禁止绝对路径、父目录和指向包外的链接。
- `{"type":"stream","id":"clip_1"}` 从当前技能的 `/audio/clip_1` 读取。ID 限 1 至 256 个 ASCII 字母、数字、下划线或短横线。技能校验 Bearer 凭据，按需实现 GET、HEAD 和 Range。Rust 用 `#[audio("/{id}")]` 注册取流方法，或注入 `AudioStore` 托管临时音频，SDK 负责鉴权。
- `{"type":"pcm_stream","id":"sdk_pcm","sample_rate":24000,"channels":1,"format":"S16_LE"}` 从技能私有音频接口读取原始 PCM 字节，由服务端通过音箱助手的实时 PCM 通道直推播放，不经过媒体播放器的 URL 预缓冲。采样率限 8000/12000/16000/24000/48000，声道限 1 或 2，格式目前仅 `S16_LE`。只支持音箱助手模式和语音回调中的 `play_audio`；小米云端模式不支持。Rust SDK 使用 `AudioStore::stream_pcm`。

- 普通 `url`、`file`、`stream` 对话音频中转时音箱访问 `/audio/reply/{token}`，服务端转发 Range 和 HEAD。令牌绑定单一来源。对话音频播完、取消或过期后撤销，媒体令牌随曲目替换和焦点释放回收。请在系统设置中填写音箱可访问的服务器地址。
- `pcm_stream` 不由音箱直接访问，服务端带技能 Bearer 凭据拉取后实时转发给 agent 的 `aplay`；播放完成后才结束本轮并进入追问/开麦。

#### 规则的 HTTP 步骤

`rules` 的配置模式为触发条件 + 有序 `steps`。规则步骤中的 `http_request` 由服务端按顺序执行。`response_mode: "auto"` 支持以下响应：

- 文本响应（`text/plain` 或 `text/*`）转为一条 `speak`，在当前位置执行。
- JSON 响应解析为单个动作对象或 `{"actions":[...]}`，动作遵循上表的字段、权限和顺序限制，但不能包含 `expect_reply`、`invoke_skill`、`http_request`；`play_audio`/`play_media` 只允许服务器中转的 HTTP(S) URL；`send_udp` 需该 HTTP 步骤开启 `allow_udp`。
- `audio/*` 或 `application/octet-stream` 作为 `play_audio` 在当前位置播放。
- `204 No Content` 或空响应无输出。
- 网络失败、超时或非 2xx 会按 `retries`（0～5）重试，最终仍失败、响应类型未知或 JSON 无效时终止整条规则；HTTP 步骤响应不支持追问。

### 2.5 技能调用 Server

使用 `XA_CORE_API_URL` 作为基地址，携带 `Authorization: Bearer $XA_SKILL_SECRET`。服务端从凭据识别运行实例。技能重启后使用新凭据。

| 接口 | 示例请求体 | 成功响应 |
| --- | --- | --- |
| `GET /devices` | 无 | 音箱数组，见[设备字段示例](SKILL_DEV_GUIDE.md#51-get-devices获取音箱列表与实时焦点) |
| `GET /skills` | 无 | 已安装技能数组，含 `id`、`name`、`version`、`description`、`enabled`、`running` |
| `PUT /triggers` | `{"keywords":["听新闻"],"regex":[]}` | `{"ok":true}`，替换本技能的动态触发词，静态清单仍生效 |
| `POST /actions` | `{"device_id":"default","actions":[{"type":"speak","text":"提醒"}]}` | `{"media_session_id":null}`，启动持久媒体时返回字符串编号 |

一次主动请求指定一台音箱和 1 到 16 个有序动作 `actions`，`default` 选择首台在线音箱。语音、媒体、Cron 和 Event 响应中的 `actions` 是有序数组。两条路径复用同一套动作字段。不要在返回动作的同时主动提交同一个操作。执行前校验整组动作和权限。失败时跳过后续动作，执行阶段错误注明从 1 开始的动作序号，已完成的操作不会回滚。全部动作均为服务端直发 UDP 时无需在线音箱。HTTP 成功不代表媒体已经播完。

技能不得提交 `force`、`priority`、`dialog_id` 或自选的媒体会话编号。缺失或无效凭据返回 401，未授权返回 403，主动操作遇到勿扰时返回 409。其他非 2xx 按请求失败处理。以 HTTP 状态判断结果，错误正文仅用于诊断。超时后不自动重发有副作用的操作。

### 2.6 稳定范围与实施差异

第一版建议固定上面的 HTTP 路径、请求与响应字段、动作、音频来源和会话语义。示例编号不约束生成算法。技能只发送已定义的字段，读取服务端请求和查询结果时忽略无关的扩展字段。新增可选信息前验证已有技能能接受，改变必填字段或现有语义时单独评审。无需协议协商或多版本并行。

| 项目 | 约定与现状 |
| --- | --- |
| 技能权限 | 服务端按技能实例授权。语音使用基础回复或已授权动作，媒体回调受当前会话限制。`invoke_skill` 和 `http_request` 需要调用方的 `compose` 权限，被调用技能的叶动作仍按该技能自身的权限授权校验。面板与后台统一使用 `proactive` 加动作权限，遵守勿扰。主动授权意味着技能可自行发起操作。管理员通过 WebUI 或 `PUT /api/v1/skills/{id}/permissions`（提交当前 `version`、可选 `pending_version` 和完整 `permissions` 数组）保存授权；服务端只接受当前清单或已下载校验的待更新清单中的权限。 |
| 实时 PCM | 现有 `WS /speaker/{device_id}/stream` 是单独的实时输入扩展，需要 `proactive` 和 `pcm_stream`。普通音频回复不依赖它。 |
| 部署边界 | 只安装可信技能。技能接口权限约束经 server 执行的动作，无法隔离同机进程、文件和网络。管理端与推送接口使用各自的访问设置。 |

## 三、Web 壳子 ↔ `xa-server` API 契约

所有管理接口挂载在同源 `/api/v1/*`。默认不启用管理鉴权；若 `xa-server` 的 TOML 配置文件（启动参数 `--config <path>`）顶层设置了非空 `admin_token`，则受保护的管理接口需携带以下任一凭据，否则返回 `401`：

- 请求头：`Authorization: Bearer <admin_token>`
- Cookie：`xa_admin_token=<admin_token>`

`admin_token` 需手动写入配置文件（例如 `admin_token = "..."`），不会自动生成，也没有查询接口。启用 `admin_token` 后，反向连接的 `xa-agent` 还需在服务端配置 `agent_reverse_secret`（否则连接被拒绝 `403`，详见 [1.1 单服务器连接](#11-单服务器连接)）。

### 3.1 REST 接口概览
- **设备管理**
  - `GET /api/v1/agent/install.sh` 返回在音箱执行的安装脚本。脚本使用 `uname -m` 自动识别处理器，遇到未知架构就停止。
  - `GET /api/v1/agent/binary?arch=aarch64` 返回校验后的 Linux 可执行文件。标准架构为 `aarch64`、`armv7` 和 `x86_64`。仅服务端决定版本与下载地址。缺少或不支持架构返回 `400`，下载、校验或缓存失败返回 `502`。安装脚本和二进制下载均为公开接口，安装密钥由用户在音箱端输入。
  - `GET /api/v1/devices`：列出所有已绑定音箱（音箱助手和小米云端）及实时状态
  - `PUT /api/v1/devices/{id}/mode` 选择接入方式，提交 `{"mode":"agent"}` 或 `{"mode":"cloud"}`。音箱通过绑定账号或助手连接自动添加。
  - `DELETE /api/v1/devices/{id}`：解绑设备
  - `POST /api/v1/devices/{id}/test-tts`：发送测试语音
- **技能管理与技能集市**
  - `GET /api/v1/skills`：获取所有已安装 Skill 清单、运行状态、图标、UI 挂载路径与 `config_schema`
  - `GET /skills/{id}/icon`：读取 Skill 包内声明的本地图标静态资源
  - `POST /api/v1/skills/install`：上传 `.zip` 包或触发扫描 `skills/` 目录热安装
  - `POST /api/v1/skills/{id}/enable` / `disable`：热启停 Skill 子进程并更新路由
  - `PUT /api/v1/skills/{id}/config`：保存配置并触发 Skill 热重载
  - `DELETE /api/v1/skills/{id}?purge_data=false`：卸载 Skill（可选清理 `data/skills/{id}/`）
  - `GET /api/v1/skill-sources` 列出技能源，控制台仅支持技能集市。
  - `GET /api/v1/skill-sources/catalog` 读取集市缓存并重新计算 `installed_version`、`has_update` 和 `blocked_reason`。无缓存时拉取，指定 `?refresh=true` 主动刷新。
  - `POST /api/v1/skill-sources/install` 提交 `{"id":"weather","version":"1.0.0"}`，由服务端从集市索引选择安装包。仅用于首次安装，成功返回 `201`。已安装记录的 `source` 分为 `registry`、`custom` 和 `builtin`。

#### 更新管理

以下接口使用管理端鉴权。查询只读本地状态。检查时并行读取 [服务端发布索引](https://lanx-x.github.io/xa-buddy/version.json) 和技能索引，每个请求限时 10 秒。版本比较使用 SemVer，仅提示优先级更高的正式版，忽略构建标识的差异。

| 请求 | 行为 |
| --- | --- |
| `GET /api/v1/updates` | 返回 `auto_check`、`last_checked`、`error`、`current`、`native_asset`、`latest`、`server_update`、`skills`、`agents`、`jobs` |
| `PUT /api/v1/updates` | 提交 `{"auto_check":false}` 保存自动检查设置，返回更新概览 |
| `POST /api/v1/updates/check` | 立即检查并返回概览，部分失败时保留对应缓存并填写 `error`。`last_checked` 记录最近一次全部成功的时间 |
| `POST /api/v1/skills/{id}/update` | 提交 `{"version":"1.0.1"}`，服务端按记录核对目标版本 |
| `POST /api/v1/skills/update-all` | 顺序更新检查通过的技能，跳过阻塞项，记录每项结果，单项失败时继续 |
| `POST /api/v1/devices/{id}/update-agent` | 可提交 `{"server_url":"http://example.local:37890"}` 指定音箱可访问的服务端地址。架构和目标版本由服务端确定 |

`latest` 为空或包含 `version`、`published_at`、`release_url`、`summary` 字符串数组。`native_asset` 在支持的原生平台上给出服务端附件名，Docker 部署返回 `null`。Docker 服务端和可选的独立语音引擎共用镜像版本，通过 Compose 更新。`skills` 列出有新版的集市技能，`blocked_reason` 说明平台、校验值、最低服务端版本或运行环境限制。`agents` 列出架构受支持、版本低于当前服务端随附目标助手版本且正在使用助手连接的在线音箱，含 `id`、`current`、`version` 和 `arch`。`xa-agent` 使用独立于服务端的版本号，此处 `version` 为目标助手版本，不随服务端发布自动升级。检查不请求助手附件，确认更新后才获取对应程序并读取完整构建版本与 SHA-256。

更新任务受理后返回 `202`，目标不可用或正在执行时返回 `409`。`jobs` 记录本次服务端运行期间各目标的最近一次任务，字段为 `kind`（`skill` 或 `agent`）、`id`、`version`、`status`（`pending`、`completed`、`failed`）、`message`。实时事件 `update_available` 和 `update_checked` 通知客户端重新读取概览。`update_progress`、`update_completed`、`update_failed` 携带任务标识、版本和消息。助手 ACK 只表示已安排重启，服务端继续等待同一音箱的 `hello`，90 秒内收到匹配的完整版本和架构才确认成功。

#### Skill Registry 索引 JSON 规范（v1）

技能条目与包内 `skill.toml` 共用可选的顶层 `runtime` 字段。原生技能省略，Python 技能统一声明 `runtime = "python"`。平台匹配与运行环境独立，`any` 不代表已安装解释器。目录与已安装技能接口返回 `runtime` 和 `runtime_error`，后者为空表示运行环境检查通过。安装或更新 ZIP 时，服务端在覆盖现有技能前检查包内要求，缺少工具或不支持声明的运行环境时拒绝安装。

技能集市索引（默认源：`https://lanx-x.github.io/xa-buddy-registry/index.json`）返回如下结构的 JSON 文档（资产 `url` 与图片 `icon` 均支持相对路径，自动基于索引 URL 解析）：
```json
{
  "schema_version": 1,
  "name": "技能集市",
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
- **完整性校验**：每个资产必须提供 `sha256`（64 位十六进制）。安装和更新均校验下载内容及包内 `id`、`version`，缺失或不匹配即拒绝。
- **全局策略**
  - `GET / PUT /api/v1/system/dnd`：读取/更新全局静音时段与插播恢复策略
  - `GET /api/v1/system/queue`：查看当前播报队列状态

### 3.2 SSE 实时事件流（`GET /api/v1/events`）
推送事件类型（`event:` 字段）：
- `device_status` 的 `change` 指明事件来源。连接变化为 `connection`，播放变化为 `playback`，仅刷新设备信息为 `refresh`。首次收到播放状态不能推断设备刚上线。
- `voice_received` 在收到指令并确定会话后发送，包含 `session_id`、`dialog_id`、`device_id` 和识别原文 `text`。
- `mic_opened` 表示音箱已确认重新开麦，携带同一组会话、对话和设备标识。
- `voice_activity` 在本轮处理结束时发送。`elapsed_ms` 为本轮总耗时，包含等待回复播放和重新开麦的时间。技能调用耗时见日志 `skill.responded`。`failed` 表示处理过程中发生错误。事件还包含 `session_id`、`dialog_id`、技能命中结果与耗时。`text` 直接返回识别原文，未命中时也保留。`voiceprint_name` 和 `reply` 保留原值，动作明细见 `skill.responded` 与 `media.responded` 的 `fields.response`。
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
