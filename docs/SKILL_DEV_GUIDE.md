# xa-buddy 自定义技能开发指南

基于微内核 HTTP 回调协议，支持使用 Rust / Go 编译为独立单文件二进制，或直接使用 `xa-buddy-python` 镜像内置的 Python 3 编写脚本技能。

## 使用语音规则

安装并启用「语音规则」(`rules`)，在技能面板中填写名称、关键词或正则表达式。规则从上到下匹配，停用的规则不会同步触发词。每次只执行首条命中规则，修改顺序即可调整优先级。

- **本地响应** 适合固定回复、播报短音频和音量控制等操作。可以安排 1 至 16 个动作，按顺序执行，媒体播放放在最后。执行完就结束对话，本地动作不能设置 `expect_reply`。
- **远端响应** 适合动态查询、接入已有服务或连续对话。只有远端返回的最后一个播报或短音频动作带有 `expect_reply` 时才会等待下一句。

在「规则测试」中输入模拟语音，点击「测试」或按回车。面板按顺序匹配已保存且启用的规则，未命中时会直接提示。

- 命中本地规则时，面板显示规则名称和替换变量后的预期动作。
- 命中远端规则时，面板显示规则名称和 HTTP 请求预览。只有这时才会出现「发送请求」。点击并确认后，面板会发送真实请求并显示响应，外部服务可能执行实际操作。

测试不会在音箱上执行动作。更改模拟语音或保存规则变更后，请重新测试。

配置 API 为 `GET /skills/rules/api/config` 和 `PUT /skills/rules/api/config`。保存时提交完整规则列表，每条规则只保存当前响应方式。

```json
{
  "rules": [
    {
      "id": "morning", "name": "早安", "enabled": true, "keywords": ["早上好"],
      "response": {"mode": "local", "actions": [{"type":"speak","text":"早上好，今天也要开心！"}]}
    },
    {
      "id": "weather", "name": "天气", "enabled": true, "regex": ["^查(.+)天气$"],
      "response": {"mode": "remote", "method": "GET", "url": "https://example.local/weather?city={{match.1}}"}
    }
  ]
}
```

使用本地音量、媒体控制、媒体播放或 UDP 动作时，按需给 `rules` 授予 `set_volume`、`media_control`、`play_media` 或 `send_udp`。远端发送 UDP 还需在该规则中开启 `allow_udp`。规则本身不需要 `proactive`。音乐和电台的面板播放、LLM 面板播报、WoL 面板唤醒均通过 `Executor` 提交，需要 `proactive` 和具体动作权限。

### Webhook 快速使用说明

选择「远端响应」，填写服务地址、请求方法和可选的请求头、请求体。默认 POST 会发送本轮语音、设备、会话、声纹和匹配结果。后续追问会送回该规则，无需重复关键词。

- **模板变量**：URL 与 Body 模板均支持 `{{text}}`（完整语音文本）、`{{device_id}}`、`{{dialog_id}}`、`{{session_id}}`、`{{in_session}}`、`{{voiceprint_name}}` 以及正则捕获组 `{{match.1}}`、`{{match.2}}`…（URL 内自动编码，JSON Body 内自动转义）。
- **调用第三方接口**：若对接 Home Assistant、飞书/钉钉或非自己掌控的 URL，勾选 **「仅触发」** 并填写「兜底回复」（如「好的，已执行」），HTTP 2xx 即播报固定回复，不解析远端返回内容。

### 远端响应格式（按 `Content-Type` 自动分发）

Webhook 的音频回复、`play_audio` 和 `play_media` 都由 xa-server 中转。远端 JSON 仅可使用 HTTP(S) 的 `url` 来源，不可指定 `direct:true`、`file` 或 `stream`。跨网段或容器部署时，只需在服务端设置 `XA_AUDIO_BASE_URL` 为音箱能访问的地址。需要鉴权的短音频可在 `play_audio` 中提供 Webhook 专用的 `source.headers`，由技能向音频源发送，音箱只收到临时地址。带请求头的音频源从 Webhook 响应解析后保留 310 秒，请将整组动作控制在 5 分钟内。

响应长度已知且不超过 32 MiB 时，技能缓存音频并支持 Range。其他响应按一次性流处理，HEAD 不消耗流，GET 仅可读取一次。持续直播可用 `play_media` 返回直播地址。需要自动切歌或处理恢复回调时，请开发媒体技能。

| 响应 `Content-Type` | 行为说明 |
| :--- | :--- |
| `text/plain` | 直接将响应纯文本交给音箱 TTS 播报 |
| `audio/*`、`application/octet-stream` | 以 `play_audio` 和私有流回复，音箱从服务端获取音频。GET 和 POST 均使用原始响应，不重新请求。 |
| `application/json` | 按下方动作协议执行单条或多条组合指令（播报、播放、媒体控制、音量或 UDP） |
| `204 No Content` | 视为触发成功；若配置了兜底播报则播报兜底文本 |

单个动作直接返回对象，例如 `{"type":"speak","text":"当前客厅温度 24 度"}`。组合动作使用 `actions` 数组，例如先调音量，再播报并播放短音频。

```json
{
  "actions": [
    {"type":"set_volume","value":45},
    {"type":"speak","text":"为你播放早间新闻"},
    {"type":"play_audio","source":{"type":"url","url":"https://example.local/news.mp3","headers":{"Authorization":"Bearer xxx"}}}
  ]
}
```

| 动作 | 参数与效果 |
| --- | --- |
| `speak` | `text` 为非空播报文字。 |
| `play_audio` | `source` 指定短音频，播完再继续。 |
| `play_media` | `source` 指定媒体，可带 `title`、`duration_sec`、`seek_ms`、`resumable`（默认 true）。只能放在最后。 |
| `send_udp` | `packet` 指定目标和数据，`via` 默认当前音箱，也可填音箱 ID 或 `server`。 |
| `set_volume` | `value` 为 0 到 100 的整数，设置绝对音量。 |
| `pause` | 暂停媒体，保留播放任务。 |
| `resume` | 恢复播放。音乐或电台由原技能恢复，其他情况向音箱发送播放命令。只能放在最后。 |
| `stop` | 停止播放并结束当前媒体任务，只能放在最后。 |

需要用户继续回答时，在最后一个 `speak` 或 `play_audio` 上设置 `expect_reply`。例如远端首次收到“播放新闻”时返回以下内容。

```json
{"type":"speak","text":"要听本地新闻吗？","expect_reply":{"timeout_secs":30}}
```

用户回答“是”时无需重复关键词。Webhook 把回答发回原规则，默认 POST 请求体中的 `session_id` 保持不变，`in_session` 为 `true`，`dialog_id` 更新。自定义 JSON 模板可以写成 `{"session_id":"{{session_id}}","in_session":{{in_session}},"text":"{{text}}"}`。远端按本轮内容返回动作，省略 `expect_reply` 即可结束。规则重载后不会继续转发旧会话。

播放电台可直接返回一个媒体动作。

```json
{"type":"play_media","title":"电台","source":{"type":"url","url":"https://example.local/live"},"resumable":false}
```

发送 UDP 数据包需要在对应规则勾选「允许远端服务发送 UDP 数据包」（`allow_udp` 默认关闭）。只对可信服务开启。下面的动作让服务器向局域网发送两个字节。小米云端无法代发，请使用 `via: "server"`。目标与数据长度限制见[技能协议](PROTOCOL.md)。

```json
{"type":"send_udp","via":"server","packet":{"address":"192.168.1.10","port":9000,"payload":[1,2]}}
```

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

> **关于构建与优先级**：两版镜像均基于 Alpine，默认基础版不带 Python。使用 Python 技能时，在 Compose 的 `.env` 中设置 `XA_RUNTIME=python`。原生二进制技能需编译为 **Linux musl 静态二进制**（Rust `musl` / Go `CGO_ENABLED=0`），Python 脚本技能可直接跨平台运行。`data/custom-skills` 优先级高于内置 `skills/` 目录，扫描时同 ID 的本地目录优先。集市安装不会覆盖现有技能。

## 2. `skill.toml` 规范

```toml
id = "gua-skill"                      # 唯一 ID（字母/数字/-/_，最长 64 字符）
name = "买瓜技能"                       # 界面展示名称
version = "0.1.0"                     # 语义化版本号
description = "测试自定义语音回复技能"
permissions = []                      # 可选：向 Core 申请的额外权限，见下表
icon = "🍉"                           # Emoji、相对路径（如 icon.svg）或 URL
# runtime = "python"               # Python 技能必填，原生技能省略
# setup = "uv sync --frozen"          # 可选，在技能目录执行的初始化命令（最长 300s）
entrypoint = "bin/gua-skill"          # 相对技能目录的可执行入口路径
# ui_dir = "ui"                       # 可选：独立管理面板静态目录

[triggers]
priority = 50                         # 匹配优先级（越大越先匹配）
keywords = ["这瓜保熟吗"]               # 命中即触发并同步到音箱端边缘预抢占
regex = []                            # 可选：POSIX 扩展正则表达式（多字节汉字后接 ?/+/* 须加括号如 (换)?）
wake_words = []                       # 可选：xa-voice 独立引擎专属唤醒词
```

### 2.1 `permissions` 可选值

`permissions` 是位于 `skill.toml` 顶层（第一个 TOML 表之前）的字符串数组，用于声明技能需要调用的 **Core 额外能力**。省略该字段等价于 `permissions = []`。权限名称区分大小写，当前支持以下六种：

| 权限值 | 含义 | 适用操作 |
| --- | --- | --- |
| `proactive` | 主动操作：不依赖用户语音请求即可向音箱发起操作 | 面板或后台调用 `POST /actions`；Cron / Event 回调返回非空动作；建立实时 PCM 通道。此权限不包含其他动作权限。 |
| `play_media` | 持久媒体播放：创建、替换或续播媒体会话 | `play_media` 动作，例如播放音乐、电台及媒体回调中的自动切歌。 |
| `media_control` | 播放控制：操作已有播放状态 | `pause`、`resume`、`stop` 动作；不包含启动新媒体播放。 |
| `set_volume` | 音量控制：修改音箱的绝对音量 | `set_volume` 动作，范围为 0 到 100。 |
| `send_udp` | 局域网 UDP 发包：通过服务端或支持该能力的音箱发出数据报 | `send_udp` 动作，例如 Wake-on-LAN；仍受 UDP 地址、端口、数据长度与设备能力限制。 |
| `pcm_stream` | 实时 PCM 播放：将技能产生的音频数据实时送往音箱 | `WS /speaker/{device_id}/stream`，必须同时拥有 `proactive`；不代表读取音箱麦克风的权限。 |

这些权限彼此独立，不能相互替代；只声明实际需要的权限，不支持通配符或隐式的权限包含关系。其他字符串不是当前 Core 定义的权限，不会使技能获得额外能力。

**基础能力无需配置额外权限**：在语音回调中返回 `speak`（文字播报）或 `play_audio`（短音频回复，包括合法的 URL、文件及 HTTP 取流来源），以及正常注册触发词、查询设备、读取本技能配置等。因此，普通语音问答技能可以使用空数组。

声明权限并不等于获得授权。外部技能还须在 WebUI 中由用户逐项授权。主动操作与动作权限如何组合，见第 5.2 节「权限与主动操作」。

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
| `dialog_id` | string | 本轮语音指令的编号。服务端自动把返回动作关联到这一轮 |
| `text` | string | 语音识别最终文本 |
| `voiceprint_name` | string | 声纹识别昵称（未识别或不支持时为空字符串） |
| `in_session` | bool | 是否为多轮会话中的追问（`true` 表示由底座活跃会话直接路由，无需重新命中关键词/正则） |

| 响应字段 | 类型 | 必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `handled` | bool | 是 | `true` 表示已接管本次指令；`false` 表示放弃，交由下一优先级技能或官方小爱处理 |
| `actions` | array | 否 | 按序执行的动作，见下表 |

### 动作与音频来源

技能通过 HTTP 返回 `actions`。服务端先检查整组权限、参数和音频来源，再按顺序执行。没有动作时可省略该字段。非空数组最多 16 项。执行失败时停止后续动作，已执行的操作不会回滚。未命中时只返回 `{"handled":false}`。

| 动作 | 参数和行为 | 需要的权限 |
| --- | --- | --- |
| `speak` | `text` 为非空文字，可带 `expect_reply` | 基础回复 |
| `play_audio` | `source` 指向一段前台回复，可带 `expect_reply` | 基础回复 |
| `play_media` | `source` 必填，可带 `title`、`duration_sec`、`seek_ms`、`resumable`（默认 true），只能放最后 | `play_media` |
| `pause`、`resume`、`stop` | 暂停、恢复、停止。恢复和停止只能放最后 | `media_control` |
| `set_volume` | `value` 为 0 到 100 的整数 | `set_volume` |
| `send_udp` | `packet` 包含 `address`、`port`、`payload` 字节数组。可用 `via` 指定音箱 ID 或 `server`，默认当前音箱 | `send_udp` |

**追问**仅用于 `POST /invoke/voice` 中 `handled: true` 的最后一个动作，且动作必须为 `speak` 或 `play_audio`。省略 `expect_reply` 即结束会话。`"expect_reply":{}` 默认等待 10 秒，`"expect_reply":{"timeout_secs":30}` 指定等待 30 秒。秒数为无符号整数，服务端限制在 5 到 300 秒之间。布尔值、空值、顶层追问字段和独立追问动作均无效。媒体、事件、定时任务回调以及主动执行均不可请求追问。

回复成功后才开始计算等待时间。短音频以匹配的播放结束事件为准。支持开麦且未静音的音箱可自动开麦，小米云端需用户再次唤醒。每次追问沿用 `session_id`，生成新的 `dialog_id`。超时、停止指令或其他技能接管会结束会话。

UDP 限 1 至 1400 字节，目标为局域网、链路本地或广播 IPv4，端口非零。服务端直发还支持回环地址。音箱代发需要 `speaker_caps.send_udp`，小米云端不支持代发。

两种播放动作共用以下三种 `source`。

- `{"type":"url","url":"https://example.local/news.mp3"}` 默认由服务端拉取，不跟随重定向。确认音箱可访问远端时可加 `"direct":true` 直连。Webhook 的远端响应仅允许中转的 URL 来源。
- `{"type":"file","path":"clips/intro.mp3"}` 从技能包读取相对路径。支持 mp3、wav、flac、aac、m4a、ogg、opus。禁止绝对路径、父目录和指向包外的链接。
- `{"type":"stream","id":"clip_1"}` 从当前技能的 `/audio/clip_1` 读取。ID 限 1 至 256 个 ASCII 字母、数字、下划线或短横线。技能校验 Bearer 凭据，按需实现 GET、HEAD 和 Range。Rust 用 `#[audio("/{id}")]` 注册取流方法，或注入 `AudioStore` 托管临时音频，SDK 负责鉴权。

中转时音箱访问 `/audio/reply/{token}`，服务端转发 Range 和 HEAD。令牌绑定单一来源。对话音频播完、取消或过期后撤销，媒体令牌随曲目替换和焦点释放回收。容器部署可设置 `XA_AUDIO_BASE_URL` 为音箱可访问的服务器地址。

#### 两轮音频问答

用户说“这瓜保熟吗”，技能返回第一段并请求追问。

```json
{"handled":true,"actions":[{"type":"play_audio","source":{"type":"file","path":"seg1.mp3"},"expect_reply":{}}]}
```

服务端等当前播放编号的结束事件，再请求支持开麦的音箱继续收音。命令确认、下载完成或超时都不会触发开麦。小米云端需要再次唤醒。第二轮收到 `in_session: true` 且内容是“我问你这瓜保熟吗”时才返回第二段，省略 `expect_reply`即可结束。

```json
{"handled":true,"actions":[{"type":"play_audio","source":{"type":"file","path":"seg2.mp3"}}]}
```

### 4.3 `POST /invoke/media` 与连续播放

音乐技能管理队列和选曲，服务端管理音箱及播放焦点。语音开始播放时返回下面的响应。服务端在语音请求头 `X-XA-Media-Session` 中预留媒体会话编号，技能可将它与队列关联。该编号不表示音箱已经接受播放。

```json
{"handled":true,"actions":[{"type":"play_media","source":{"type":"stream","id":"track_1"},"title":"第一首","duration_sec":218}]}
```

媒体回调包含 `device_id`、`session_id` 和 `event`。只更新编号匹配的队列。

- `track_finished` 可返回下一首。音箱漏报时，服务端可用已知曲长扣除偏移后加两秒兜底。
- `resume_requested` 可用 `position_ms` 重新生成签名地址或偏移流，返回当前曲目和 `seek_ms`。部分音箱不支持硬件定位，需在源站处理偏移。
- `focus_lost` 包含 `reason` 和可选的 `by`，清理对应状态，只能返回空数组。

```json
{"actions":[{"type":"play_media","source":{"type":"stream","id":"track_2"},"title":"第二首"}]}
```

没有下一首或放弃恢复时返回 `{"actions":[]}`。服务端只接受当前会话的一次续播，用户停止或切换媒体后迟到的响应失效。

### 4.4 定时任务

用 `skill.toml` 声明任务，让 xa-server 负责派发。只需定时刷新缓存时，省略 `proactive`。若要播报提醒，将 `proactive` 加入清单顶层的 `permissions`，并在 server 上授予同名权限。

```toml
[[crons]]
id = "refresh_ics"
expr = "0 */30 * * * *"

[[crons]]
id = "check_reminders"
expr = "0 * * * * *"
```

上例在每小时的第 0 分和第 30 分刷新订阅，每分钟整点检查提醒。表达式第一位是秒。部署在容器内时请确认 server 的本地时区。修改任务后重启技能或重新扫描清单。修改用户的提醒时间只需更新业务配置。

服务端到点发送带技能凭据的 `POST /invoke/cron`。例如：

```json
{"cron_id":"check_reminders","triggered_at":"2026-12-17T08:30:00+08:00"}
```

下面是 HTTP 处理函数完成鉴权和 JSON 解码后的业务示例。仅在用户配置的时间返回播报动作。

```python
from datetime import datetime

def on_cron(req, config):
    when = datetime.fromisoformat(req["triggered_at"])
    if req["cron_id"] == "refresh_ics":
        refresh_ics()
    elif req["cron_id"] == "check_reminders":
        if when.strftime("%H:%M") == config["summary_time"]:
            return {
                "device_id": config.get("device_id") or "default",
                "actions": [{"type": "speak", "text": summary_for(when.date())}],
            }
    return {"actions": []}
```

同一任务执行期间的下一次触发会跳过。服务端不重试失败的回调，也不补发停机期间的任务。业务逻辑需要去重时可使用 `cron_id` 和 `triggered_at`。完整语义见[定时任务与事件响应](PROTOCOL.md#定时任务与事件响应)。

### 4.5 普通播放事件

在 `[triggers]` 下设置 `events = ["playback_state_changed", "playback_finished"]`。服务端通过 `POST /invoke/event` 发送事件。

```json
{"device_id":"speaker-1","event":"state_changed","status":"playing"}
```

只记录状态时返回 `{"actions":[]}`。需要操作时可返回 `{"actions":[{"type":"set_volume","value":35}]}`，目标固定为事件音箱，不能再传 `device_id`。非空响应需要 `proactive` 和相应动作权限，此例还需要 `set_volume`。不要在每次状态变化时无条件发出会再次触发该事件的动作。歌单切换使用 `/invoke/media`，避免重复续播。

事件和定时任务不接受语音接管或追问字段。Rust 用 `#[on_event]` 返回动作数组，用 `#[on_cron("id")]` 返回目标与动作。只更新缓存时定时方法可以返回 `()`，无需主动执行权限。

### 4.6 其他可选回调端点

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
      "state": "playing",                // playing / paused_by_user / suspended / starting / awaiting_next_track / idle
      "resumable": true                  // 是否能恢复此媒体会话
    }
  }
]
```

### 5.2 权限与主动操作

Rust 回调和能力注入见 [SDK 设计](https://github.com/lanx-x/xa-buddy-skills/blob/main/docs/SKILL_SDK_PLAN.md)。

权限的完整列表见第 2.1 节「`permissions` 可选值」。服务端实际允许的额外权限为技能清单声明与用户授权的交集。可信内置目录中的技能默认获得清单声明的权限，用户显式设置后也取交集。不要把不可信技能放入内置目录。

在 WebUI 的「技能中心 → 已安装 → 权限管理」中选择允许的操作并保存。安装新技能后会提示授权，未选择的权限保持拒绝；授权或撤销无须重启服务，已开始的播放等操作不会因此自动停止。授权保存在服务端数据目录，由 WebUI 统一管理。

#### 不同调用场景的权限要求

| 调用场景 | 所需权限 |
| --- | --- |
| 语音回调 `/invoke/voice` | `speak`、`play_audio` 不需要额外权限；其余动作需要各自对应的权限，不需要 `proactive`。 |
| 媒体回调 `/invoke/media` | 当前媒体会话的续播、恢复只允许返回一个 `play_media` 动作（需要 `play_media`，无需 `proactive`）或空数组。焦点丢失只能返回空数组。 |
| Cron / Event 回调 | 不执行动作（例如刷新缓存、记录事件）无需额外权限；返回非空动作需要 `proactive` 加上各动作对应的权限。 |
| 面板或后台调用 `POST /actions` | 始终需要 `proactive`，即使只执行 `speak` 或 `play_audio`；其他动作还需要各自的权限。 |
| 实时 PCM WebSocket | 需要 `proactive` 和 `pcm_stream`；普通 HTTP 音频回复与媒体取流不需要 `pcm_stream`。 |

例如，语音命令“把音量调到 30”只需要 `set_volume`；同一技能如果要在面板上直接调节音量，则还需要 `proactive`。

#### 常见技能的最小权限配置

| 技能用途 | `skill.toml` 中的权限声明 |
| --- | --- |
| 语音问答、短音频回复 | `permissions = []` |
| 定时文字提醒 | `permissions = ["proactive"]` |
| 语音调整音量 | `permissions = ["set_volume"]` |
| 面板调整音量 | `permissions = ["proactive", "set_volume"]` |
| 语音点播与自动连播 | `permissions = ["play_media"]` |
| 完整音乐面板（播放、暂停、恢复、停止） | `permissions = ["proactive", "play_media", "media_control"]` |
| 面板发送 Wake-on-LAN | `permissions = ["proactive", "send_udp"]` |
| 主动实时 PCM 音频播放 | `permissions = ["proactive", "pcm_stream"]` |

#### 执行约束

- 语音、媒体、Cron 和 Event 回调直接返回动作。可用 `MediaSession` 读取预留的媒体编号。服务端在执行前检查整组动作的权限，任意一项未授权则整组不执行；执行中途失败时，已完成的操作不会回滚。
- 面板和后台主动操作均遵守勿扰。调用 `POST /actions`，例如 `{"device_id":"default","actions":[{"type":"speak","text":"今日没有安排"}]}`。成功响应含可选 `media_session_id`。未授权返回 403，勿扰返回 409。技能无法指定优先级、强制执行或对话编号。
- `PUT /triggers` 更新该技能的动态触发词，例如 `{"keywords":["听新闻"],"regex":[]}`。SDK 在启动时通过健康检查上报，在配置重载后自动更新。自行保存面板配置时调用 `Triggers::update`。
- 权限控制只约束经 Core 执行的操作，不是操作系统沙箱。技能子进程仍能使用所在系统开放的文件与网络资源；仅安装可信技能，并按需授权。

## 6. 最小可运行示例（Rust / Go / Python）

任何支持 HTTP 的语言均可开发自定义技能：既可用 Rust / Go 编译为独立原生二进制，也可直接使用 `xa-buddy-python` 内置的 **Python 3** 编写跨平台脚本技能。

### 6.1 Rust 示例

在技能项目中添加 `xa-skill-sdk` 依赖。在 [xa-buddy-skills](https://github.com/lanx-x/xa-buddy-skills) 工作区中使用 `xa-skill-sdk.workspace = true`。Rust 技能在 `src/main.rs` 中使用 `#[xa_skill]` 声明处理方法，SDK 自动生成程序入口。将编译出的独立可执行文件放到清单的 `entrypoint` 指定位置。以下代码来自 [可编译示例](https://github.com/lanx-x/xa-buddy-skills/blob/main/sdk/rust/xa-skill-sdk/examples/greeting.rs)。

```rust
use xa_skill_sdk::prelude::*;

struct Greeting;

#[xa_skill]
impl Greeting {
    #[on_voice]
    async fn greet(&self, voice: Voice) -> Option<Vec<Action>> {
        match voice.text.as_str() {
            "你好" => Some(vec![Action::speak("要听音乐吗？").expect_reply()]),
            "不用" if voice.in_session => Some(vec![]),
            _ => None,
        }
    }

    #[post("/announce")]
    async fn announce(
        &self,
        executor: Executor,
        Json(device): Json<String>,
    ) -> Result<Json<ExecutionResult>> {
        let actions = vec![Action::set_volume(30), Action::speak("你好")];
        Ok(Json(executor.execute(&device, actions).await?))
    }
}
```

在清单中注册“你好”触发词即可测试语音。第一轮播报后等待 10 秒。返回 `None` 允许继续路由，`Some(vec![])` 表示已静默处理。自定义 API 路径为 `POST /skills/<id>/api/announce`，请求体是 JSON 字符串 `"default"`。执行示例中的组合动作需在清单声明并授权 `proactive` 和 `set_volume`。

有状态技能通过 `#[init]` 构造 `Self`，用 `#[on_config_change]` 接收配置。按需添加 `#[on_media]`、`#[on_event]` 或按任务 ID 注册多个 `#[on_cron("id")]`。详见 [SDK 设计](https://github.com/lanx-x/xa-buddy-skills/blob/main/docs/SKILL_SDK_PLAN.md)。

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
			"actions": []map[string]string{{"type":"speak","text":"我开水果摊的，能卖给你生瓜蛋子"}},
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

### 6.3 Python 3 示例

在部署目录的 `.env` 中设置 `XA_RUNTIME=python`，执行 `docker compose pull && docker compose up -d`。该镜像包含完整的 Python 3.12 运行环境。原生部署请将 `python3` 和 `uv` 加入服务端的 `PATH`。

Python 技能统一在 `skill.toml` 顶层声明 `runtime = "python"`。发布到技能集市时，在索引中保留相同的 `runtime` 字段。平台键 `any` 只表示跨平台。服务端安装时以包内清单为准，检查 PATH 中的可执行文件。具体版本和依赖仍由项目管理。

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
            "actions": [{"type":"speak","text":"我开水果摊的，能卖给你生瓜蛋子"}],
        })


if __name__ == "__main__":
    host, port = ADDR.rsplit(":", 1)
    ThreadingHTTPServer((host, int(port)), Handler).serve_forever()
```

#### 方式 2：使用 `setup` + `uv sync` 管理第三方依赖（推荐）

若技能需要第三方包（如 `starlette`、`uvicorn`、`httpx` 等），在 `skill.toml` 中声明可选的 `setup` 命令。启用中的技能更新时会等待 `setup` 完成（最长 300 秒）并执行 6 秒健康检查。停用中的技能在下次启用时安装依赖。成功后写入 `.setup_stamp`，后续重启可跳过初始化。

```toml
# skill.toml
id = "gua-skill"
name = "买瓜技能"
version = "0.1.0"
runtime = "python"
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
  ghcr.io/lanx-x/xa-buddy-python:latest
```

> **注意（Alpine 运行环境说明）**：两版 Docker 镜像都基于 Alpine Linux，不含 `glibc`。仅 `xa-buddy-python` 内置 Python 运行环境。原生二进制技能需编译为 **Linux musl 静态二进制**（Rust 使用 `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`，Go 使用 `CGO_ENABLED=0 GOOS=linux`）；Python 脚本技能无需编译，赋予可执行权限后可直接跨平台运行。

### 方式 C：打包 `.zip` 上传热安装

```bash
cd gua-skill && zip -r ../gua-skill.zip .
```

然后在 Web 控制台「技能中心 → + 添加本地技能」拖拽或点击上传 `gua-skill.zip`，服务端自动解压至 `data/custom-skills/` 并热启动。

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

「技能中心 → 日志」从同一份记录读取当前技能的输出和生命周期事件。清空该技能日志也会移除系统日志里带有该技能编号的记录。服务端在内存中保留最近 2,000 条，重启清空。开发时使用 `make log`，部署后使用 `docker logs -f xa-server`。控制台清空操作不影响 Docker 日志。

### 技能如何写日志

Rust SDK 在 `on_voice` 中自动附加音箱、连接方式、语音会话和本轮编号。在 `#[on_media]` 中自动附加音箱与媒体会话编号。使用固定的事件名称、简短说明和独立的数值字段。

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

排查“技能已处理但没声音”时，展开“技能已处理”查看 `fields.response`。检查 `actions` 中是否包含 `play_media`，服务端自动关联本轮对话。核对 `media.requested` 的曲目，再检查 `media.ack` 后是否收到 `media.started`。若出现 `media.early_finish`，可按 `playback_id` 查看后续是否恢复。仅凭结束信号无法区分缓冲、网络和解码问题。

对话记录和实时事件默认显示语音识别原文。排查未命中时，先搜索识别结果，再核对触发词和标点。日志导出和 Docker 输出也会包含识别原文。服务端和 SDK 不对日志内容做脱敏。日志可能包含声纹昵称、回复、完整链接和技能自行输出的凭据，请避免在技能中记录密钥，分享前检查导出内容。

## 9. 自定义技能 UI 面板规范（可选）

在 `skill.toml` 中声明 `ui_dir = "ui"` 并放置单文件 `ui/index.html` 后，桌面控制台会在侧边栏「技能面板」列出该技能。停用时可以从这里启用，运行后以 `<iframe>` 渲染该页面，并将技能自身 `/api/*` 路由代理至 `/skills/<skill_id>/api/*`。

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

## 10. 提交技能到技能集市（Skill Registry）

如果你开发的技能希望分享给其他用户，可以将其提交到技能集市 [lanx-x/xa-buddy-registry](https://github.com/lanx-x/xa-buddy-registry)。合并后，GitHub Actions 会自动生成并发布索引至 `https://lanx-x.github.io/xa-buddy-registry/index.json`，所有用户的 `xa-server` 控制台「技能中心 → 技能集市」即可按宿主机架构自动匹配、校验 SHA-256 并一键安装。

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
- 每次发布提高 `version` 的 SemVer 优先级，索引、ZIP 内 `skill.toml` 的 `id` 和 `version` 必须一致。可声明 `min_server_version = "0.1.7"`，同时写入集市索引和包内清单。
- 每个资产必须有 SHA-256。建议在 GitHub Release 中同时上传 `checksums.txt`（`sha256sum *.zip > checksums.txt`），Registry 构建脚本会自动读取校验和。

更新前，服务端会比较新旧包的 `permissions`。未授权的新增权限会阻止更新并保留原程序。在已安装技能的「权限管理」中确认新版申请的权限后重新发起更新。持久化数据请放在 `XA_DATA_DIR` 指向的技能数据目录中，避免写入会被整体替换的程序目录。安装或启动失败只恢复程序，`setup` 和新进程对持久化数据的写入会保留。

### 3) 提交清单到 `xa-buddy-registry`

Fork 并克隆 [lanx-x/xa-buddy-registry](https://github.com/lanx-x/xa-buddy-registry)，在 `skills/` 目录下新建 `<skill-id>.json`（文件名必须与 `id` 一致），推荐用 `release` 模式自动关联 GitHub Releases：

```json
{
  "id": "gua-skill",
  "runtime": "python",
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
