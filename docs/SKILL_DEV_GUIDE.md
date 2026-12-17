# xa-buddy 自定义技能开发指南

基于微内核 HTTP 回调协议，支持使用 Rust / Go 编译为独立单文件二进制，或直接使用镜像内置的 Python 3 + `uv` 编写脚本技能。

## 开发前提示：大部分场景可直接使用内置 Webhook 完成

> **无需写代码也能接入**：绝大多数语音控制、查询播报、智能家居联动（Home Assistant / n8n / 自动化脚本）或外部音频流播放需求，直接启用控制台内置的 **「出站 Webhook」** 技能即可满足，无需编写和编译独立技能。仅当你需要**常驻后台定时任务、复杂状态机或独立 Web 管理面板**时，再按本文开发自定义技能。

### Webhook 快速使用说明

- **配置规则**：在控制台左侧打开「技能面板 → 出站 Webhook」，填写规则名称、触发**关键词**或**正则表达式**（动态规则会自动同步到音箱劫持层，实现零漏音抢答）、目标 URL 与请求方法（`GET` / `POST`）。
- **模板变量**：URL 与 Body 模板均支持 `{{text}}`（完整语音文本）、`{{device_id}}`、`{{dialog_id}}`、`{{voiceprint_name}}` 以及正则捕获组 `{{match.1}}`、`{{match.2}}`…（URL 内自动编码，JSON Body 内自动转义）。
- **兼容第三方接口**：若对接 Home Assistant、飞书/钉钉或非自己掌控的 URL，勾选 **「忽略响应 / 仅触发」** 并填写「兜底播报」（如「好的，已执行」），HTTP 2xx 即播报固定回复，不解析远端返回内容。

### 远端响应格式（按 `Content-Type` 自动分发）

Webhook 的音频回复和 JSON `audio` 动作都由 xa-server 中转。跨网段或容器部署时，只需在服务端设置 `XA_AUDIO_BASE_URL` 为音箱能访问的地址。需要鉴权的 `audio` 动作可提供 `headers`，由技能向音频源发送，音箱只收到临时地址。带请求头的音频源从 Webhook 响应解析后保留 310 秒，请将整组动作控制在 5 分钟内。

响应长度已知且不超过 32 MiB 时，技能缓存音频并支持 Range。其他响应按一次性流处理，HEAD 不消耗流，GET 仅可读取一次。持续直播请使用媒体技能。

| 响应 `Content-Type` | 行为说明 |
| :--- | :--- |
| `text/plain` | 直接将响应纯文本交给音箱 TTS 播报 |
| `audio/*`、`application/octet-stream` | 以 `reply_audio` 回复，音箱从服务端获取音频。GET 和 POST 均使用原始响应，不重新请求。 |
| `application/json` | 按下方动作协议执行单条或多条组合指令（播报 / 播放 URL / 播放与音量控制） |
| `204 No Content` | 视为触发成功；若配置了兜底播报则播报兜底文本 |

单个动作直接返回对象，例如 `{"type":"speak","text":"当前客厅温度 24 度"}`。组合动作使用 `actions` 数组，例如先调音量，再播报并播放短音频。

```json
{
  "actions": [
    {"type":"set_volume","value":45},
    {"type":"speak","text":"为你播放早间新闻"},
    {"type":"audio","url":"https://example.local/news.mp3","headers":{"Authorization":"Bearer xxx"}}
  ]
}
```

| 动作 | 参数与效果 |
| --- | --- |
| `speak` | `text` 为非空播报文字。 |
| `audio` | `url` 为 HTTP(S) 短音频地址。仅 Webhook 支持附加 `headers`。 |
| `set_volume` | `value` 为 0 到 100 的整数，设置绝对音量。 |
| `pause` | 暂停媒体，保留播放任务。 |
| `resume` | 恢复播放。音乐或电台由原技能恢复，其他情况向音箱发送播放命令。只能放在最后。 |
| `stop` | 停止播放并结束当前媒体任务，只能放在最后。 |

每组 1 到 16 个动作。整组先校验，格式不合法时整组都不执行。执行中断或失败时跳过后续动作，已完成的操作不会回滚。每段短音频等待对应的播放结束事件，最多等待 300 秒。音箱助手等待文字播报确认，小米云端在下一步前按文字估算等待时间。

## 快速开始：AI Prompt 模板

可以直接将下方提示词发给 AI 编程助手（Cursor / Claude Code / Codex），按规范生成代码、根据服务端平台自动构建并一键部署：

```text
请使用 Rust（或 Go / Python）开发一个 xa-buddy 自定义技能，目录名为 gua-skill：
1. 开发规范请严格参考：https://raw.githubusercontent.com/lanx-x/xa-buddy/main/docs/SKILL_DEV_GUIDE.md
2. 触发关键词：["这瓜保熟吗"]，优先级 50，语音命中后回复："我开水果摊的，能卖给你生瓜蛋子"
3. 编写脚本和 Makefile，调用服务器接口（未指定则使用 localhost）完成构建、打包和部署
```

## 1. 目录结构

每个自定义技能是一个独立目录，存放在相对目录 `data/custom-skills/<skill_id>/` 中，打包为 `.zip` 上传时同样遵循此结构：

```text
gua-skill/
├── skill.toml          # 必填：技能元信息、入口路径与语音触发规则
├── bin/
│   └── gua-skill       # 必填：独立可执行文件或脚本入口（chmod +x）
├── icon.svg            # 可选：自定义图标（也可在 skill.toml 直接填 Emoji）
└── ui/                 # 可选：独立 Web 面板静态目录（嵌入到侧边栏面板展示）
    └── index.html
```

> **关于构建与优先级**：官方 Docker 镜像基于 `ghcr.io/astral-sh/uv:python3.12-alpine`（不含 `glibc`，已内置 `python3` 与 `uv`）。原生二进制技能需编译为 **Linux musl 静态二进制**（Rust `musl` / Go `CGO_ENABLED=0`），Python 脚本技能可直接跨平台运行。`data/custom-skills` 优先级高于内置 `skills/` 目录，同 ID 技能会覆盖内置版本。

## 2. `skill.toml` 规范

```toml
id = "gua-skill"                      # 唯一 ID（字母/数字/-/_，最长 64 字符）
name = "买瓜技能"                       # 界面展示名称
version = "0.1.0"                     # 语义化版本号
description = "测试自定义语音回复技能"
icon = "🍉"                           # Emoji、相对路径（如 icon.svg）或 URL
# setup = "uv sync --frozen"          # 可选：首次安装或版本升级时在技能目录异步执行的初始化命令（最长 300s）
entrypoint = "bin/gua-skill"          # 相对技能目录的可执行入口路径
# ui_dir = "ui"                       # 可选：独立管理面板静态目录

[triggers]
priority = 50                         # 匹配优先级（越大越先匹配）
keywords = ["这瓜保熟吗"]               # 命中即触发并同步到音箱端边缘预抢占
regex = []                            # 可选：POSIX-ERE 兼容正则（多字节汉字后接 ?/+/* 须加括号如 (换)?）
wake_words = []                       # 可选：xa-voice 独立引擎专属唤醒词
```

## 3. 运行时环境变量

`xa-server` 拉起技能子进程（工作目录为该技能目录）时会自动注入以下环境变量：

| 变量名 | 说明 |
| :--- | :--- |
| `XA_SKILL_ID` | 当前技能 ID（与 `skill.toml` 一致） |
| `XA_SKILL_LISTEN_ADDR` | 技能 HTTP 服务必须监听的回环地址（如 `127.0.0.1:54321`） |
| `XA_CORE_API_URL` | Core 内部能力 API 基地址（如 `http://127.0.0.1:37890/internal/v1`） |
| `XA_SKILL_SECRET` | 双向鉴权密钥，请求头 `Authorization: Bearer <secret>` |
| `XA_DATA_DIR` | 该技能专属持久化数据目录 |
| `XA_CONFIG_PATH` | 该技能 JSON 配置文件路径 |

## 4. Core → Skill HTTP 回调协议

技能进程需在 `XA_SKILL_LISTEN_ADDR` 上提供以下 HTTP 端点。除 `GET /health` 外，所有回调均携带请求头 `Authorization: Bearer $XA_SKILL_SECRET`，建议强制校验。

### 4.1 `GET /health`（必填 · 健康检查与动态触发词）

启动后 **6 秒内**必须返回 HTTP 200，否则视为启动失败。Core 每 10 秒探测一次，连续失败 3 次将标记为异常。

```json
// Response (200 OK)
{
  "status": "ok",
  "skill_id": "gua-skill",
  // 可选：当技能的触发规则来自用户运行时配置（而非静态 skill.toml）时返回
  "dynamic_triggers": {
    "keywords": ["播放中国之声", "打开新闻广播"],
    "regex": ["^帮我查一下(.+)$"]
  }
}
```

### 4.2 `POST /invoke/voice`（核心 · 语音指令回调）

当用户语音命中该技能的 `keywords` / `regex` / `wake_words` 或处于该技能的活跃多轮会话时调用。

| 请求字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `device_id` | string | 触发语音的音箱 ID（如 `lx06-a9zh56770`） |
| `session_id` | string | 语音会话编号，同一次连续对话中的多轮请求共享此值。 |
| `backend` | string 或 null | 当前连接方式，取值 `agent` 或 `cloud`。 |
| `dialog_id` | string | 本轮语音指令的编号，可用于后续回传给 Core 的播报/播放接口关联同一轮对话 |
| `text` | string | 语音识别最终文本 |
| `voiceprint_name` | string | 声纹识别昵称（未识别或不支持时为空字符串） |
| `in_session` | bool | 是否为多轮会话中的追问（`true` 表示由底座活跃会话直接路由，无需重新命中关键词/正则） |

| 响应字段 | 类型 | 必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `handled` | bool | 是 | `true` 表示已接管本次指令；`false` 表示放弃，交由下一优先级技能或官方小爱处理 |
| `reply` | string \| null | 否 | 非空时由 Core 自动通过音箱 TTS 播报；若技能自行调用了播放接口可设为 `null` |
| `actions` | array | 否 | 使用上方动作格式，不能与 `reply` 或 `reply_audio` 同时返回。Rust SDK 提供 `VoiceInvokeResponse::sequence(vec![VoiceAction::SetVolume { value: 45 }, VoiceAction::Speak { text: "早上好".into() }])`，返回校验结果。 |
| `reply_audio` | object | 否 | 音频回复，含 `url` 与可选 `direct`。提供有效音频时优先播放，`reply` 可作为文字记录。 |
| `continue_session` | bool | 否 | 设为 `true` 开启/续期该设备的多轮语音会话（默认 `false`）：底座自动托管免前缀追问，并在支持的设备上播放完回复 后自动开麦进入免唤醒追问；用户说全局停止词、切换至其他技能触发词、技能返回 `false` 或超时后自动退出 |
| `session_timeout_secs` | u64 \| null | 否 | 多轮会话空闲超时秒数（`5..=300`，默认 `60`） |

```json
// Request
{"device_id": "lx06-a9zh56770", "backend": "agent", "session_id": "chat-1", "dialog_id": "dlg-1", "text": "这瓜保熟吗", "voiceprint_name": "", "in_session": false}

// Response (200 OK，单轮回复)
{"handled": true, "reply": "我开水果摊的，能卖给你生瓜蛋子"}

// Response (200 OK，开启多轮连续对话，底座自动托管会话与开麦)
{"handled": true, "reply": "日本首都是东京。", "continue_session": true, "session_timeout_secs": 60}
```

#### 两轮音频问答

首次命中触发词，技能返回以下 JSON。音频可由技能自己的本地 HTTP 服务提供。

```json
{"handled":true,"reply_audio":{"url":"http://127.0.0.1:19001/question.mp3"},"continue_session":true}
```

服务端生成短期中转地址，音箱从服务端拉取音频。音箱可以直接访问原始 HTTP(S) 地址时，可在 `reply_audio` 内设置 `"direct":true`。技能不要再调用 `play_url` 播放同一个回复，也无需提供音频时长。保持音频地址可读，支持播放器重复请求。

收到本次播放结束事件后，支持开麦且未静音的音箱助手会打开麦克风。小米云端需要用户再次唤醒。下一次回调的 `in_session` 为 `true`，无需再次命中关键词。技能自行保存答题进度，例如按 `device_id` 区分音箱。全局停止、其他技能明确命中或会话超时会中断问答。

第二次回调返回以下 JSON。省略 `continue_session` 即结束会话，播放完毕后不会再开麦。

```json
{"handled":true,"reply_audio":{"url":"http://127.0.0.1:19001/answer.mp3"}}
```

Rust 技能可以直接返回 `VoiceInvokeResponse::audio(url).continue_session()` 或 `VoiceInvokeResponse::audio(url)`。SDK 位于 `sdk/rust/xa-skill-sdk`，已重新导出 `xa-skill-protocol` 的公开类型。其他语言只需实现 HTTP 协议。

### 4.3 `POST /invoke/media`（持久媒体技能必填 · 媒体焦点定向回调）

**仅定向发送给当前持有（或刚刚失去）该设备媒体焦点的技能**，不向无关技能广播。技能收到后返回 `200 OK`（如 `{"ok": true}`）即可。

| 公共字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `device_id` | string | 发生事件的音箱 ID |
| `session_id` | string | 由 `POST /media/play` 颁发的不透明会话 ID（格式为 `ms-<UUID>`）。处理前**务必校验**是否与本地记录的当前 `session_id` 一致，防止乱序或旧会话误操作 |
| `event` | string | 事件类型：`"track_finished"` \| `"resume_requested"` \| `"focus_lost"` |

```json
// 事件 1：当前音频自然播完（或由底座 duration_sec + 2s 看门狗触发）
// 仅在「前景无对话/播报 且 媒体处于播放态」时发送；技能可切下一首并携带同一 session_id 调用 /media/play
{
  "device_id": "lx06-a9zh56770",
  "session_id": "ms-1",
  "event": "track_finished"
}

// 事件 2：前景打断（官方问答 / 多轮对话 / 主动播报 / 短音频）彻底结束后请求恢复播放
// 仅当 /media/play 时 resumable=true 且未被用户手动暂停/停止时触发
// position_ms 为被打断前底座记录的已播毫秒数（可选，未追踪到时为 null）
{
  "device_id": "lx06-a9zh56770",
  "session_id": "ms-1",
  "event": "resume_requested",
  "position_ms": 42919
}

// 事件 3：失去该设备的全局唯一媒体焦点，必须立刻清空本地活跃 session_id 并停止后续自动切歌
// reason 取值：
//   - "replaced_by_skill"   : 被其他媒体技能接管（附带 "by": "<新技能ID>"）
//   - "replaced_by_factory" : 被官方小爱持久媒体（如官方点歌 AudioPlayer.Play）接管
//   - "stopped_by_user"     : 用户喊了「安静 / 停止 / 别放了」等全局停止指令
//   - "device_offline"      : 音箱离线断开
{
  "device_id": "lx06-a9zh56770",
  "session_id": "ms-1",
  "event": "focus_lost",
  "reason": "replaced_by_skill",
  "by": "radio"
}
```

### 4.4 其他可选回调端点

- `POST /invoke/cron`：定时任务回调 `{"cron_id":"...","triggered_at":"..."}`。
- `POST /config/reload`：用户在控制台保存技能配置后触发热重载（无请求体，返回 `{"ok": true}`）。
- `ANY /api/*`：自动由 `xa-server` 反向代理为 `/skills/<id>/api/*`，供 `ui/index.html` 面板调用。

## 5. Skill → Core 内部能力 API

所有内部能力接口基地址均为环境变量 `$XA_CORE_API_URL`（如 `http://127.0.0.1:37890/internal/v1`），请求头必须携带 `Authorization: Bearer $XA_SKILL_SECRET`。错误统一返回非 2xx 与 `{"error": "..."}`。`device_id` 传 `"default"` 时，Core 自动解析为第一台在线音箱。

### 5.1 `GET /devices`（获取音箱列表与实时焦点）

```json
// Response (200 OK)
[
  {
    "device_id": "lx06-a9zh56770",
    "name": "客厅小爱音箱 Pro",
    "model": "LX06",
    "online": true,
    "mode": "agent",                     // "agent" | "cloud"
    "agent_connected": true,
    "connection": "online",             // online、offline、unknown
    "activity": null,
    "playback_status": "playing",        // "playing" | "paused" | "idle"
    "volume": 35,
    "speaker_caps": {"outputs":["native_tts","media_url","pcm_stream"],"reopen_mic":true,"capture_all":true,"send_udp":true},
    "active_media": {                    // 当前持久媒体焦点，空闲时为 null
      "owner_kind": "skill",             // "skill" | "factory"
      "owner_id": "music",               // owner_kind="factory" 时为 null
      "title": "孙燕姿 - 我不难过",
      "state": "playing"                 // "playing" | "paused_by_user" | "suspended"
    }
  }
]
```

### 5.2 `POST /speaker/{device_id}/speak`（前景瞬时 TTS 播报）

用于主动提醒、通知或长文本播报。经过全局静音时段（DND）与串行队列仲裁；播报前自动挂起背景媒体，播完后自动通知原媒体技能恢复（不抢占背景焦点）。

| 请求字段 | 类型 | 必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `text` | string | 是 | — | 待播报文本 |
| `priority` | i32 | 否 | `50` / `80` | 优先级：应急 `100` > 语音回复 `80` > 日程提醒 `50` > 音乐 `20` |
| `force` | bool | 否 | `false` | `true` 时无视全局 DND 静音时段强制播报 |
| `dialog_id` | string | 否 | `null` | 关联某次语音对话时传入，自动视为语音回复（不受 DND 拦截） |
| `interrupt_first` | bool | 否 | `false` | 播报前是否先强制停止当前音频 |

```json
// Request
{"text": "下午三点有产品评审会", "priority": 50, "force": false}

// Response (200 OK)
{"accepted": true, "skipped_reason": null}
// 若被静音时段拦截：
{"accepted": false, "skipped_reason": "dnd_active"}
```

### 5.3 `POST /speaker/{device_id}/play_url`（前景瞬时音频 URL）

Rust 技能可在 `SkillHandler::audio_router` 下注册 `/{token}` 路由，使用 `ctx.audio_url(&token)` 获取本机地址。该路由挂在技能进程的 `/audio` 下，不经公开的技能面板接口。为每个来源生成随机令牌并限制有效期。直接回答用户时返回 `VoiceInvokeResponse::audio(ctx.audio_url(&token))`，需要在动作中播放时使用下方接口。两者选其一。

用于播放**短音效、外部 TTS 语音**等瞬时前景音频。**不抢占全局持久媒体焦点**：播放期间自动挂起背景音乐/电台，短音频播完后自动恢复原背景媒体。

| 请求字段 | 类型 | 必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `url` | string | 是 | — | 服务端可访问的 HTTP(S) 音频 URL |
| `direct` | bool | 否 | `false` | 默认由服务端中转。仅音箱可直接访问时才设为 true |
| `priority` | i32 | 否 | `25` | 仲裁优先级 |
| `force` | bool | 否 | `false` | 是否绕过全局 DND 静音时段 |
| `dialog_id` | string | 否 | `null` | 关联语音对话 ID |
| `interrupt_first` | bool | 否 | `false` | 是否先软中断当前播放 |

```json
// Request
{"url": "http://192.168.1.10:8080/doorbell.mp3", "priority": 60, "force": true}

// Response (200 OK)
{"accepted": true, "skipped_reason": null}
```

### 5.4 `POST /media/play`（背景持久媒体 · 申请焦点 / 切歌 / 续播）

用于**音乐库、播客、有声书、网络电台**等长时背景媒体技能。每台音箱同一时刻至多只有 1 个持久媒体 Owner；新技能调用时，Core 会自动向旧 Owner 发送 `focus_lost`。

| 请求字段 | 类型 | 必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `device_id` | string | 是 | — | 目标音箱 ID（支持 `"default"`） |
| `url` | string | 是 | — | 音频流 HTTP(S) 地址（续播时可由技能生成带新签名或时间偏移的新 URL） |
| `session_id` | string | 否 | `null` | **新发起播放（点歌/换台）传 `null`**，Core 分配全新 `session_id` 并接管焦点；**连播切下一首或响应 `resume_requested` 时必须传回当前 `session_id`**，若焦点已失将返回 `stale_session` 拒绝 |
| `title` | string | 否 | `""` | 展示在 Web 控制台设备卡片的媒体标题 |
| `duration_sec` | u64 | 否 | `null` | 曲目总时长（秒）。传入 `> 0` 时 Core 自动托管 `duration_sec + 2s` EOF 看门狗；直播流（如电台）请传 `null` |
| `seek_ms` | u64 | 否 | `null` | 续播起点毫秒数，Core 据此自动扣除看门狗剩余时长，并在支持硬件 seek 的驱动上透传给设备 |
| `resumable` | bool | 否 | `true` | 被打断（问答 / 主动播报）彻底结束后，是否允许 Core 向本技能发送 `resume_requested` |
| `force` | bool | 否 | `false` | 预留字段（默认 `false`） |
| `dialog_id` | string | 否 | `null` | 关联触发本次播放的语音对话 ID |

| 响应字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `accepted` | bool | 是否成功启动播放 |
| `session_id` | string \| null | 本次会话唯一 ID（如 `"ms-1"`），技能需按 `device_id` 保存在内存中用于后续事件比对与续播 |
| `skipped_reason` | string \| null | 被拒绝原因：常见为 `"stale_session"`（携带的 `session_id` 已失焦，应静默丢弃不再切歌） |

```json
// 1) 首次点歌（不传 session_id，获取新焦点）
{
  "device_id": "lx06-a9zh56770",
  "url": "https://media.example.local/Audio/123/stream?static=true",
  "title": "孙燕姿 - 我不难过",
  "duration_sec": 322,
  "resumable": true,
  "dialog_id": "dlg-10"
}
// Response: {"accepted": true, "session_id": "ms-1", "skipped_reason": null}

// 2) 收到 resume_requested { position_ms: 42919 } 后带偏移流续播（必须传回 session_id）
{
  "device_id": "lx06-a9zh56770",
  "session_id": "ms-1",
  "url": "https://media.example.local/Audio/123/stream.mp3?startTimeTicks=429190000",
  "title": "孙燕姿 - 我不难过",
  "duration_sec": 322,
  "seek_ms": 42919,
  "resumable": true
}
// 若期间用户已切台或喊停止：{"accepted": false, "session_id": "ms-1", "skipped_reason": "stale_session"}
```

### 5.5 `POST /media/stop`（释放背景媒体焦点）

技能主动停止播放并释放该设备的媒体焦点（若携带 `session_id` 且已不是当前焦点，则安全无操作）。

```json
// Request
{"device_id": "lx06-a9zh56770", "session_id": "ms-1"}

// Response (200 OK)
{"ok": true}
```

### 5.6 `POST /speaker/{device_id}/control`、`POST /speaker/{device_id}/udp` 与 `PUT /triggers`

- **`POST /speaker/{device_id}/control`**：播放暂停/恢复/音量控制（调用 `pause` 会将媒体标记为 `PausedByUser`，后续播报或对话不会误触发自动恢复）：

```json
// Request: action = "play" | "pause" | "get_status" | "volume" (value: 0..=100)
{"action": "volume", "value": 45}
// Response (200 OK)
{"ok": true, "volume": 45}
```

<a id="udp"></a>

**通过音箱发送局域网 UDP 数据报**

先检查目标音箱的 `online` 和 `speaker_caps.send_udp`。用实际音箱 ID 调用 `POST /speaker/{device_id}/udp`。Rust SDK 对应 `CoreClient::send_udp(device_id, &UdpDatagram)`。

```json
{"address":"192.168.1.255","port":9000,"payload":[1,2,255]}
```

- `address` 支持私有 IPv4、链路本地地址及全局广播地址 `255.255.255.255`。端口为 1–65535。每次发送一份 1–1400 字节的数据报，`payload` 为字节数组。
- 成功返回 `{"ok":true}`，仅表示音箱已将数据交给系统发送，不保证目标收到。音箱离线或不支持时返回错误，不会自动改由服务器发送。
- 技能负责组装业务数据。以局域网唤醒为例，技能解析 MAC、构造唤醒包，再选择本地 UDP 套接字直发或音箱代发。小米云端不支持代发。

- **`PUT /triggers`**：动态上报技能的关键词与正则，实时同步至所有在线音箱的边缘劫持层：

```json
// Request
{"keywords": ["播放中国之声", "听交通广播"], "regex": ["^帮我查一下(.+)$"]}
// Response (200 OK)
{"ok": true}
```

## 5.5 持久媒体与断点续播技能开发指南

`xa-server` 严格遵循**微内核（Audio Focus）与业务分离**原则：底座不感知播放列表、媒体源鉴权或音频格式，只负责全局焦点仲裁、中断保护、EOF 看门狗与进度记录。开发持久媒体技能（音乐 / 播客 / 有声书 / 电台）只需遵循以下 4 条约定：

1. **选对原语**：长音频 / 歌单 / 直播电台必须调用 `POST /media/play`（不要用 `/speaker/{id}/play_url`，后者仅用于短音效且不拥有背景焦点）。
2. **按设备保存 `session_id`**：用户新点播时 `session_id` 传 `null` 并记下返回的 `session_id`；收到 `track_finished` 切下一首或收到 `resume_requested` 续播时，**必须回传该 `session_id`**。若返回 `skipped_reason: "stale_session"`，直接静默忽略即可。
3. **精准断点续播 vs 从头续播**：
   - 收到 `POST /invoke/media` 的 `{"event": "resume_requested", "position_ms": 42919}` 时，若音频链接带时效签名（如云听 HLS `key`、飞牛临时链接），请先**实时刷新有效 URL**。
   - 部分小米音箱（如 LX06）原厂固件 `player_play_url` 不支持硬件中途 `seek`。需要精准断点续播的技能，推荐在业务侧生成带时间偏移的音频流 URL（例如 Jellyfin 使用 `stream.mp3?audioCodec=mp3&startTimeTicks={position_ms * 10000}`、Subsonic 使用 `format=mp3&timeOffset={sec}`），并同时把 `seek_ms: position_ms` 传给 `/media/play`，让底座准确扣除剩余 EOF 看门狗时长。
   - 若业务方不需要处理断点偏移（如直播电台或允许从头重播），直接刷新有效 URL 调用 `/media/play` 且不传 `seek_ms` 即可。
4. **正确响应 `focus_lost`**：收到 `focus_lost` 且 `session_id` 匹配时，立刻清空本地活跃 `session_id`（无需再反调 `/media/stop`）。

### 续播完整代码示例（Rust）

```rust
// 处理 Core 发来的 POST /invoke/media 定向回调
async fn on_media_event(ctx: &SkillContext, req: MediaEventRequest) -> Result<()> {
    match req.kind {
        MediaEventKind::ResumeRequested { position_ms } => {
            let Some(item) = state.get_active_item(&req.device_id, &req.session_id) else {
                return Ok(()); // 本地已停止或 session_id 不匹配，直接忽略
            };
            let (resume_url, effective_seek_ms) = if let Some(ms) = position_ms.filter(|&m| m >= 2000) {
                (item.build_offset_stream_url(ms).await?, Some(ms))
            } else {
                (item.build_fresh_stream_url().await?, None)
            };
            let _out = ctx.core.media_play(&CoreMediaPlayRequest {
                device_id: req.device_id,
                session_id: Some(req.session_id),
                url: resume_url,
                title: item.title,
                duration_sec: item.duration_sec,
                seek_ms: effective_seek_ms,
                resumable: true,
                force: false,
                dialog_id: None,
            }).await?;
        }
        MediaEventKind::TrackFinished => {
            if let Some(next) = state.advance_next(&req.device_id, &req.session_id) {
                let url = next.build_fresh_stream_url().await?;
                ctx.core.media_play(&CoreMediaPlayRequest {
                    device_id: req.device_id,
                    session_id: Some(req.session_id),
                    url,
                    title: next.title,
                    duration_sec: next.duration_sec,
                    seek_ms: None,
                    resumable: true,
                    force: false,
                    dialog_id: None,
                }).await?;
            }
        }
        MediaEventKind::FocusLost { reason: _ } => {
            state.clear_session_if_matches(&req.device_id, &req.session_id);
        }
    }
    Ok(())
}
```

> **底座托管能力**：多轮连续对话保护、启动缓冲抖动过滤、唤醒提前停播防误切歌与曲目 EOF 看门狗均由 `xa-server` 底座统一处理，技能侧只需专注自身业务与上述 3 个媒体事件回调。

## 6. 最小可运行示例（Rust / Go / Python）

任何支持 HTTP 的语言均可开发自定义技能：既可用 Rust / Go 编译为独立原生二进制，也可直接使用官方镜像内置的 **Python 3 + `uv`** 编写跨平台脚本技能。

### 6.1 Rust 示例

依赖 `axum`、`tokio`、`serde`、`serde_json`（也可直接复用 `xa-skill-sdk`）：

```rust
use axum::{extract::State, http::{header, HeaderMap, StatusCode}, routing::{get, post}, Json, Router};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
struct VoiceResp { handled: bool, reply: &'static str }

async fn health() -> Json<Value> { Json(json!({ "status": "ok" })) }

async fn invoke(
    State(auth): State<String>,
    headers: HeaderMap,
    Json(_req): Json<Value>,
) -> Result<Json<VoiceResp>, StatusCode> {
    if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(&auth) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(VoiceResp { handled: true, reply: "我开水果摊的，能卖给你生瓜蛋子" }))
}

#[tokio::main]
async fn main() {
    let addr = std::env::var("XA_SKILL_LISTEN_ADDR").expect("missing listen addr");
    let auth = format!("Bearer {}", std::env::var("XA_SKILL_SECRET").unwrap_or_default());
    let app = Router::new()
        .route("/health", get(health))
        .route("/invoke/voice", post(invoke))
        .with_state(auth);
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
```

```bash
# 本机编译
cargo build --release && cp target/release/gua-skill gua-skill/bin/gua-skill

# 面向 Alpine Docker 容器静态编译（x86_64 / aarch64）
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

### 6.2 Go 示例

仅依赖 Go 标准库，零第三方依赖，单文件即可静态编译：

```go
package main

import (
	"encoding/json"
	"log"
	"net/http"
	"os"
)

type voiceReq struct {
	DeviceID string `json:"device_id"`
	DialogID string `json:"dialog_id"`
	Text     string `json:"text"`
}

func main() {
	addr := os.Getenv("XA_SKILL_LISTEN_ADDR")
	auth := "Bearer " + os.Getenv("XA_SKILL_SECRET")

	mux := http.NewServeMux()
	mux.HandleFunc("/health", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"status":"ok"}`))
	})
	mux.HandleFunc("/invoke/voice", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != auth {
			http.Error(w, `{"error":"unauthorized"}`, http.StatusUnauthorized)
			return
		}
		var req voiceReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, `{"error":"bad request"}`, http.StatusBadRequest)
			return
		}
		log.Printf("[gua-skill] device=%s text=%s", req.DeviceID, req.Text)
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"handled": true,
			"reply":   "我开水果摊的，能卖给你生瓜蛋子",
		})
	})

	log.Fatal(http.ListenAndServe(addr, mux))
}
```

```bash
# 本机编译
CGO_ENABLED=0 go build -o gua-skill/bin/gua-skill main.go

# 面向 Alpine Docker 容器交叉编译（amd64 / arm64）
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -o gua-skill/bin/gua-skill main.go
```

### 6.3 Python 3 + `uv` 示例

官方 Docker 镜像基于 `ghcr.io/astral-sh/uv:python3.12-alpine`，已内置 `python3` 与 `uv`（缓存持久化于 `/app/data/.cache/uv`）。

#### 方式 1：纯标准库脚本（零依赖，需 `chmod +x bin/gua-skill`）

```python
#!/usr/bin/env python3
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ADDR = os.environ["XA_SKILL_LISTEN_ADDR"]
AUTH = f"Bearer {os.environ.get('XA_SKILL_SECRET', '')}"


class Handler(BaseHTTPRequestHandler):
    def _send_json(self, code: int, payload: dict) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path == "/health":
            self._send_json(200, {"status": "ok"})
        else:
            self._send_json(404, {"error": "not found"})

    def do_POST(self) -> None:
        if self.path != "/invoke/voice":
            self._send_json(404, {"error": "not found"})
            return
        if self.headers.get("Authorization") != AUTH:
            self._send_json(401, {"error": "unauthorized"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        req = json.loads(self.rfile.read(length) or b"{}")
        print(f"[gua-skill] device={req.get('device_id')} text={req.get('text')}", flush=True)
        self._send_json(200, {
            "handled": True,
            "reply": "我开水果摊的，能卖给你生瓜蛋子",
        })


if __name__ == "__main__":
    host, port = ADDR.rsplit(":", 1)
    ThreadingHTTPServer((host, int(port)), Handler).serve_forever()
```

#### 方式 2：使用 `setup` + `uv sync` 管理第三方依赖（推荐）

若技能需要第三方包（如 `starlette`、`uvicorn`、`httpx` 等），在 `skill.toml` 中声明可选的 `setup` 命令。底座会在首次启用或版本升级时异步执行 `setup`（最长 300 秒，期间控制台显示「安装依赖中...」且可实时查看日志），安装成功后写入 `.setup_stamp` 并立即以正常 6 秒健康探测启动 `entrypoint`；后续重启自动跳过 `setup` 实现秒启：

```toml
# skill.toml
id = "gua-skill"
name = "买瓜技能"
version = "0.1.0"
setup = "uv sync --frozen"
entrypoint = "bin/start.sh"
```

```bash
#!/bin/sh
# bin/start.sh（需 chmod +x）
exec .venv/bin/python main.py
```

```bash
chmod +x gua-skill/bin/start.sh
cd gua-skill && zip -r ../gua-skill.zip .
```

## 7. 挂载与部署方式

### 方式 A：直接运行（开发推荐）

```bash
# 默认自动扫描相对目录 data/custom-skills/
xa-server

# 或指定其他相对路径
xa-server --custom-skills-dir ./my-skills
# 或使用环境变量
XA_CUSTOM_SKILLS_DIR=./my-skills xa-server
```

### 方式 B：Docker 部署挂载

```bash
docker run -d --name xa-server \
  -p 37890:37890 \
  -v ./data:/app/data \
  -v ./my-skills:/app/data/custom-skills \
  ghcr.io/lanx-x/xa-buddy:latest
```

> **注意（Alpine 运行环境说明）**：官方 Docker 镜像基于 `Alpine Linux`（不含 `glibc`，已内置 `python3` 与 `uv`）。原生二进制技能需编译为 **Linux musl 静态二进制**（Rust 使用 `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`，Go 使用 `CGO_ENABLED=0 GOOS=linux`）；Python 脚本技能无需编译，赋予可执行权限后可直接跨平台运行。

### 方式 C：打包 `.zip` 上传热安装

```bash
cd gua-skill && zip -r ../gua-skill.zip .
```

然后在 Web 控制台「技能中心 → + 添加技能」拖拽或点击上传 `gua-skill.zip`，服务端自动解压至 `data/custom-skills/` 并热启动。

### 方式 D：通过 HTTP 接口查询平台并直接部署（适合脚本 / CI / AI Agent）

服务端提供部署接口（单次上传上限 **64 MiB**，自动校验 ELF / Mach-O / PE 格式与 CPU 架构）。

**鉴权说明**：默认未启用管理鉴权，可直接调用。若在 `xa-server` 的 TOML 配置文件（启动参数 `--config <path>`）顶层设置了非空 `admin_token`，则本文涉及的部署接口（`GET /api/v1/skills/deploy/info`、`POST /api/v1/skills/deploy`、`POST /api/v1/skills/install`、`PUT /api/v1/skills/{id}/binary`、`POST /api/v1/skills/rescan` 等）均需附加请求头 `Authorization: Bearer <token>`（或 Cookie `xa_admin_token=<token>`），否则返回 `401`。`admin_token` 需手动写入配置文件，不会自动生成，也无法通过接口查看：

```toml
# server.toml（顶层字段，不是 [server] 段）
admin_token = "replace-with-a-strong-token"
agent_reverse_secret = "replace-with-agent-secret"
```

> 同时启用 `admin_token` 时，反向连接的 `xa-agent` 必须配置 `agent_reverse_secret` 并在连接时携带该 Bearer Token，否则 `/api/v1/agent/ws` 会返回 `403`。

启用鉴权后，下面各请求示例追加 `-H "Authorization: Bearer <token>"` 即可。例如：

```bash
ADMIN_TOKEN=your-token
curl -s -H "Authorization: Bearer ${ADMIN_TOKEN}" \
  http://<server>:37890/api/v1/skills/deploy/info
```

#### 1) 查询服务端平台信息：`GET /api/v1/skills/deploy/info`

```bash
curl -s http://<server>:37890/api/v1/skills/deploy/info
```

```json
{
  "server_version": "0.1.3",
  "os": "linux",
  "arch": "x86_64",
  "libc": "musl",
  "in_docker": true,
  "rust_target": "x86_64-unknown-linux-musl",
  "go_os": "linux",
  "go_arch": "amd64",
  "static_binary_required": true,
  "custom_skills_dir": "data/custom-skills",
  "deploy_endpoint": "/api/v1/skills/deploy",
  "binary_deploy_endpoint": "/api/v1/skills/{id}/binary"
}
```

#### 2) 首次部署或全量更新：`POST /api/v1/skills/deploy`

```bash
curl -X POST http://<server>:37890/api/v1/skills/deploy \
  -H "Content-Type: application/zip" \
  --data-binary @gua-skill.zip
```

#### 3) 单二进制热更新：`PUT /api/v1/skills/{id}/binary`

```bash
curl -X PUT http://<server>:37890/api/v1/skills/gua-skill/binary \
  -H "Content-Type: application/octet-stream" \
  --data-binary @gua-skill/bin/gua-skill
```

## 8. 调试与日志查看

在「运行日志 → 对话记录」展开一次对话，按轮查看技能调用、音频读取、播放完成和重新开麦。系统日志可以按音箱、连接方式、技能、分类、级别和关键词过滤。点击记录可查看字段，导出会保存符合当前条件的 JSON。对话记录导出包含匹配会话的完整可用上下文。

「技能中心 → 日志」从同一份记录读取当前技能的输出和生命周期事件。清空该技能日志也会移除系统日志里带有该技能编号的记录。服务端在内存中保留最近 2,000 条，重启清空。开发时使用 `make dev-logs`，部署后使用 `docker logs -f xa-server`。控制台清空操作不影响 Docker 日志。

### 技能如何写日志

Rust SDK 在 `on_voice` 中自动附加音箱、连接方式、语音会话和本轮编号。在 `on_media_event` 中自动附加音箱与媒体会话编号。使用固定的事件名称、简短说明和独立的数值字段。

```rust
xa_skill_sdk::tracing::info!(event_name = "catalog.matched", count = 3, "已找到候选项");
```

使用 `tokio::spawn` 时，可用 `xa_skill_sdk::with_log_context(async move { ... })` 包住要提交的任务，继承当前调用的日志字段。跨请求常驻任务请自行决定是否需要继承。

其他语言可向 stdout 或 stderr 每行输出一个 JSON 对象，及时刷新缓冲区。普通文本按 INFO 记录，来源保留在 `stream`。例如 Python 在处理语音请求时可写入以下记录。

```python
print(json.dumps({
    "level": "INFO", "event": "clip.selected", "message": "已选择回复片段",
    "device_id": req["device_id"], "backend": req.get("backend"),
    "session_id": req["session_id"], "dialog_id": req["dialog_id"],
    "fields": {"segment": 2}
}, ensure_ascii=False), flush=True)
```

服务端按启动的子进程确定 `skill_id`。普通附加字段使用字符串、布尔值或数值。媒体协议里的 `session_id` 写日志时使用 `media_session_id`，避免与连续对话混淆。字段详见[日志查询协议](PROTOCOL.md#34-运行日志)。

排查“技能已处理但没声音”时，展开“技能已处理”查看 `fields.response`。如果技能调用了 `media_play`，请传入当前请求的 `dialog_id`，确保请求与音箱状态归入同一轮。核对 `media.requested` 的曲目，再检查 `media.ack` 后是否收到 `media.started`。若出现 `media.early_finish`，可按 `playback_id` 查看后续是否恢复。仅凭结束信号无法区分缓冲、网络和解码问题。

对话记录和实时事件默认显示语音识别原文。排查未命中时，先搜索识别结果，再核对触发词和标点。日志导出和 Docker 输出也会包含识别原文。服务端和 SDK 不对日志内容做脱敏。日志可能包含声纹昵称、回复、完整链接和技能自行输出的凭据，请避免在技能中记录密钥，分享前检查导出内容。

## 9. 自定义技能 UI 面板规范（可选）

在 `skill.toml` 中声明 `ui_dir = "ui"` 并放置单文件 `ui/index.html` 后，控制台会自动在侧边栏「技能面板」以 `<iframe>` 渲染该页面，并将技能自身 `/api/*` 路由代理至 `/skills/<skill_id>/api/*`。

### 布局、宽度与留白

| 区域 | 推荐样式 | 说明 |
| :--- | :--- | :--- |
| 页面 `body` | `margin: 0; padding: 16px clamp(8px, 3%, 20px);` | 不设固定 `max-width`，铺满 iframe 宽度 |
| 根容器 `.panel` | `display: flex; flex-direction: column; gap: 16px;` | **必须使用 `.panel` 类名**，`/controls.css` 与 `/panel-dialog.js` 依赖此选择器 |
| 头部 `.panel-header` | `display: flex; flex-wrap: wrap; justify-content: space-between; gap: 12px;` | 左侧 `h2`（18px/600）+ 12px 副标题，右侧状态徽章与操作按钮 |
| 卡片 `.card` | `padding: 16px; border-radius: 4px; border: 1px solid var(--border);` | 纯色卡片，卡片标题 `h3` 使用 `14px / 600` |
| 列表项 `.item` | `padding: 12px 14px; border-radius: 3px; background: var(--bg);` | 浅灰底色区分层次，左右 flex 布局支持 `flex-wrap: wrap` |
| 表单网格 `.grid2` | `grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px;` | `@media (max-width: 640px)` 自动折叠为单列 |

### 共享控件与浅色 / 暗色双主题 Token

- 在 `<head>` 引入 `<link rel="stylesheet" href="/controls.css" />` 与 `<script src="/panel-dialog.js"></script>`，标准控件高度 `--control-h: 32px`，紧凑按钮 `.sm` 为 `28px`。
- 删除确认与弹窗调用 `await confirmRemoval('规则', name)` / `await panelDialog(...)`；全局 Toast 通过 `window.parent.postMessage({ type: 'xa:toast', level, message }, '*')` 通知主控制台。
- 所有面板必须同时支持浅色与暗色主题并监听父窗口 `xa:context` 消息：

| CSS 变量 | 浅色主题（默认） | 暗色主题（`html[data-theme="dark"]`） |
| :--- | :--- | :--- |
| `--bg`（页面底色） | `#f5f6f7` | `#111519` |
| `--card`（卡片背景） | `#ffffff` | `#1b2127` |
| `--border`（边框） | `#dce0e5` | `#2b343d` |
| `--text` / `--muted` | `#414b55` / `#657381` | `#f0f3f5` / `#94a3b8` |
| `--accent`（主题蓝） | `#057feb` | `#8dbfff` |

### 最小 `ui/index.html` 骨架模板

```html
<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>买瓜技能 - xa-buddy</title>
  <script>
    (() => {
      let theme;
      try { theme = window.parent.document.documentElement.dataset.theme; } catch {}
      if (theme !== 'light' && theme !== 'dark') {
        theme = window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
      }
      document.documentElement.dataset.theme = theme;
      document.documentElement.style.colorScheme = theme;
    })();
  </script>
  <style>
    :root { --bg: #f5f6f7; --card: #ffffff; --border: #dce0e5; --text: #414b55; --muted: #657381; --accent: #057feb; }
    html[data-theme="dark"] { color-scheme: dark; --bg: #111519; --card: #1b2127; --border: #2b343d; --text: #f0f3f5; --muted: #94a3b8; --accent: #8dbfff; }
    * { box-sizing: border-box; }
    body { margin: 0; padding: 16px clamp(8px, 3%, 20px); font: 13px/1.5 Verdana, Arial, "Microsoft YaHei", "PingFang SC", sans-serif; background: var(--bg); color: var(--text); }
    .panel { display: flex; flex-direction: column; gap: 16px; }
    .panel-header { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 12px; }
    .panel-header h2 { margin: 0; font-size: 18px; line-height: 24px; font-weight: 600; }
    .panel-header p { margin: 4px 0 0; font-size: 12px; color: var(--muted); }
    .card { background: var(--card); border: 1px solid var(--border); border-radius: 4px; padding: 16px; }
    .card h3 { margin: 0 0 12px; font-size: 14px; font-weight: 600; }
  </style>
  <link rel="stylesheet" href="/controls.css" />
  <script src="/panel-dialog.js"></script>
</head>
<body>
  <div class="panel">
    <header class="panel-header">
      <div>
        <h2>买瓜技能</h2>
        <p>一句话说明当前技能面板的用途与语音触发词。</p>
      </div>
      <button class="secondary" onclick="loadData()">刷新</button>
    </header>
    <div class="card">
      <h3>配置项</h3>
      <div class="xa-actions">
        <button onclick="saveData()">保存</button>
      </div>
    </div>
  </div>
  <script>
    const API = '/skills/gua-skill/api';
    window.addEventListener('message', (e) => {
      if (e.data?.type === 'xa:context' && (e.data.theme === 'light' || e.data.theme === 'dark')) {
        document.documentElement.dataset.theme = e.data.theme;
        document.documentElement.style.colorScheme = e.data.theme;
      }
    });
    function notify(level, message) {
      if (window.parent !== window) window.parent.postMessage({ type: 'xa:toast', level, message }, '*');
    }
  </script>
</body>
</html>
```

## 10. 提交技能到官方仓库（Skill Registry）

如果你开发的技能希望分享给其他用户，可以将其提交到官方技能仓库 [lanx-x/xa-buddy-registry](https://github.com/lanx-x/xa-buddy-registry)。合并后，GitHub Actions 会自动生成并发布索引至 `https://lanx-x.github.io/xa-buddy-registry/index.json`，所有用户的 `xa-server` 控制台「技能中心 → 技能仓库」即可按宿主机架构自动匹配、校验 SHA-256 并一键安装。

### 1) 需要构建哪些平台的产物

| 平台键（`platform key`） | 推荐度 | 适用环境 | 典型编译目标 |
| :--- | :--- | :--- | :--- |
| `linux-x86_64-musl` | **强烈推荐** | Linux x86_64 Docker（Alpine / Debian / Ubuntu） | Rust `x86_64-unknown-linux-musl` / Go `CGO_ENABLED=0 GOOS=linux GOARCH=amd64` |
| `linux-aarch64-musl` | **强烈推荐** | Linux ARM64 Docker（NAS / 树莓派 / Apple Silicon VM） | Rust `aarch64-unknown-linux-musl` / Go `CGO_ENABLED=0 GOOS=linux GOARCH=arm64` |
| `linux-x86_64-gnu` / `linux-aarch64-gnu` | 可选 | 依赖 `glibc` 动态库的 Linux 技能 | 仅在无法构建 `musl` 静态产物时提供 |
| `darwin-aarch64` / `darwin-x86_64` | 可选 | macOS 宿主机直接运行 `xa-server` | Apple Silicon / Intel Mac |
| `windows-x86_64` | 可选 | Windows 宿主机直接运行 `xa-server` | `x86_64-pc-windows-msvc` |
| `any` | 脚本专用 | 平台无关的 Python 脚本技能（无需编译） | 任意平台通用 |

> **宿主机自动匹配顺序**：`xa-server` 按 `精确匹配 {os}-{arch}-{libc}` → `Linux glibc 回退 {os}-{arch}-musl` → `any` 的顺序选择产物。

### 2) 产物 `.zip` 打包与 Release 规范

- 每个平台的 `.zip` 解压后根目录（或一级子目录）需包含 `skill.toml`、可执行文件（与 `entrypoint` 一致且保留 `+x`）及可选的 `ui/`。
- 单个 `.zip` 不超过 `64 MiB`（解压后不超过 `128 MiB`）。
- 推荐在 GitHub Release 中同时上传 `checksums.txt`（`sha256sum *.zip > checksums.txt`），Registry 构建脚本会自动读取校验和。

### 3) 提交清单到 `xa-buddy-registry`

Fork 并克隆 [lanx-x/xa-buddy-registry](https://github.com/lanx-x/xa-buddy-registry)，在 `skills/` 目录下新建 `<skill-id>.json`（文件名必须与 `id` 一致），推荐用 `release` 模式自动关联 GitHub Releases：

```json
{
  "id": "gua-skill",
  "name": "买瓜技能",
  "version": "0.1.0",
  "description": "测试自定义语音回复技能",
  "author": "your-github-name",
  "icon": "🍉",
  "homepage": "https://github.com/your-name/xa-skill-gua",
  "keywords": ["这瓜保熟吗"],
  "min_server_version": "0.1.3",
  "release": {
    "repo": "your-name/xa-skill-gua",
    "tag": "v0.1.0",
    "asset_map": {
      "any": "gua-skill-any.zip"
    }
  }
}
```

### 4) 本地校验与发起 PR

```bash
# 在 xa-buddy-registry 仓库根目录运行离线 Schema 校验
python3 scripts/build_index.py --check --out dist/index.json
```

校验通过后提交 Pull Request，CI 自动检查清单格式；合并到 `main` 后约 1 分钟内自动发布到 GitHub Pages。
