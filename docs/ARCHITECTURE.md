# xa-buddy 架构

控制台中的一台音箱对应一个 `SpeakerConfig`。同一台音箱可以同时关联音箱助手和小米账号，当前只有一种接入方式负责语音和播放。切换接入方式保留音箱身份，清理上一条连接的对话和播放任务。

## 代码与用户界面

| 控制台用语 | 实现 | 职责 |
| --- | --- | --- |
| 音箱管理 | `xa-server/src/devices.rs` 中的 `SpeakerRegistry` | 发现、关联、切换和移除音箱 |
| 接入方式 | `SpeakerConfig.mode` 和 `BackendBinding` | 分别记录当前选择和可用的关联信息 |
| 音箱助手 | `AgentProvider`、`AgentBackend`、`xa-agent` | 音箱主动连接服务端，执行本机操作 |
| 小米云端 | `XiaomiCloudProvider`、`XiaomiCloudBackend` | 通过小米账号获取语音和控制音箱 |
| 语音输入 | `SpeakerCapabilities.inputs` | 描述可用的文字或原始音频来源 |
| 局域网发包 | `SpeakerCapabilities.send_udp` | 音箱发送技能构造的 UDP 数据报。唤醒电脑等业务由技能实现 |
| 勿扰模式 | `SpeakerRuntime` 和 `DndPolicy` | 控制主动播报，语音回复和强制播报可通过 |

助手是否连接、当前接入方式是否在线、音箱是否正在播放是三个独立状态。使用小米云端时，助手可以保持连接并显示「待机中」。云端缺少在线信息时显示未知。账号凭据和助手密钥不进入公开的音箱摘要。

## 请求如何执行

```text
音箱助手 ── WebSocket ── AgentBackend ───────┐
小米账号 ── MiNA ─────── XiaomiCloudBackend ─┤
                                           │
                                  SpeakerRegistry
                                           │
控制台、技能 HTTP 请求 ────────── SpeakerRuntime
                                           │ 按 device_id 查找
                                    SpeakerActor
                              ┌────────────┴──────────┐
                          Conversation       PlaybackCoordinator
```

- `packages/xa-server/src/speaker/actor.rs` 为每台音箱创建独立的 Tokio 任务。语音轮次、音频操作和有序事件分别推进。技能请求处理中仍能接收播放结束、停止和新的语音指令。对话优先于主动播报，同级请求按先后处理。控制台通过快照读取状态。
- `speaker/conversation.rs` 保存当前技能、会话代次和超时期限。追问优先交给该技能，停止、断连或超时使旧会话失效。
- `playback.rs` 管理每台音箱的前台对话、播报、PCM 流和后台媒体。媒体会话标识归属技能，播放编号区分每一次播放。用户手动暂停的音乐不会自动恢复。技能收到恢复通知后可在响应中返回一个 `play_media` 动作，因此服务端在独立任务中发送媒体回调，避免占着播放队列等待技能。
- 云端设备可能漏报结束事件。已知时长的音乐可以用曲目时长加两秒作为兜底。对话音频无需提供时长，超时也不会触发开麦。

## 两轮音频对话

1. 技能在最后一项 `play_audio` 上设置 `"expect_reply":{}`。服务端在发出播放命令前登记播放编号。默认由 `audio_proxy.rs` 创建临时中转地址，音箱可以直接访问来源时技能可指定 `direct: true`。
2. 音箱接受播放命令或下载完音频时，服务端继续等待。收到本次播放的结束事件后，撤销中转地址，重新计算追问期限。音箱支持开麦且未静音时，服务端再请求开麦。小米云端需要用户再次唤醒。
3. 第二轮请求带有 `in_session: true`。技能返回第二段音频并省略 `expect_reply`。播放结束后释放前台，按策略恢复音乐。
4. 中转令牌只对应一个固定来源。容器或多网卡部署时，设置 `XA_AUDIO_BASE_URL` 为音箱实际可访问的服务端地址。令牌可重复读取，按敏感信息处理，避免记录完整 URL。只安装可信技能，服务端可以访问技能提供的内网来源。

## 语音规则与 Webhook 音频中转

`rules` 统一维护关键词与正则。首轮按列表顺序匹配，本地响应返回有序动作。远端响应只有在动作明确请求追问后才记录设备和会话对应的规则，重载会清除关联。

音箱只从 xa-server 的 `/audio/reply/{token}` 取音频。Webhook 直接收到音频时，通过 SDK 的本地 `/audio/{token}` 提供这次响应，用 `play_audio` 的 `stream` 来源交给服务端管理对话。这个本地接口不挂在技能面板的 `/api` 下。

Webhook 将 JSON 单动作和组合动作统一转换为技能响应的 `actions`。服务端逐项提交给对应音箱，每段 `play_audio` 单独登记播放编号和中转地址，收到匹配的播放结束事件后才继续。`play_media` 放在最后，交给服务端管理媒体会话。普通 URL 由服务端拉取，带鉴权头的短音频由技能取流后交给服务端转发。`send_udp` 默认关闭，需按规则开启。音箱可达的地址统一由 `XA_AUDIO_BASE_URL` 配置。

## 日志与对话追踪

`packages/xa-log` 统一处理 tracing 字段与 JSON 输出。事件通过 `category` 显式选择分类，未指定时使用模块默认值。控制台不解析消息文案。服务端通过 `log_hub.rs` 保存同一份有界记录，技能输出和生命周期事件使用 `skill_id` 区分。实时事件仍通过独立的 SSE 通道推送。

新语音指令获得 `session_id`，只有路由到现有会话的追问才复用它。每轮使用音箱的 `dialog_id`。队列任务复制本轮字段，音频中转在登记时保存上下文，以便后续 HTTP 请求、播放结束和地址回收关联到同一个 `playback_id`。媒体所有权使用独立的 `media_session_id`。切换技能、用户停止、音箱离线、超时和正常结束会产生相应的结束事件。

`RUST_LOG` 控制进程输出。服务端内存日志默认记录 xa-server、xa-backend 的 DEBUG 及以上级别，可用 `XA_LOG_FILTER` 调整，例如 `warn,xa_server=trace,xa_backend=debug`。调高控制台筛选范围无法恢复采集时已过滤的事件。日志查询见[协议](PROTOCOL.md#34-运行日志)。

## 扩展接入方式

`packages/xa-speaker-types` 定义输入、输出和播放状态。`packages/xa-backend` 提供 `SpeakerBackend` 与 `BackendEvent`。`packages/xa-agent-protocol` 负责助手通信；音箱端的 `SpeakerPlatform` 只处理本机硬件和系统差异。

以未来某个厂商开放云端语音接口为例，先实现账号授权和设备关联，再增加对应的 `BackendBinding`、`BackendKind` 和 `BackendProvider`，在 `BackendRegistry::builtin` 注册。将厂商事件转换为统一事件，声明实际支持的能力。补充授权界面、接入方式文案、Demo 数据和切换测试。当前注册表随服务端编译，需要修改代码并重新构建。云端接入无需在音箱上实现新平台。

## 技能和部署

SDK 和所有技能由 [xa-buddy-skills](https://github.com/lanx-x/xa-buddy-skills) 独立维护。核心镜像按 `deploy/presets.toml` 打包已发布的技能，默认列表为空。技能在子进程中通过 HTTP 通信。语音和媒体回调返回动作，服务端绑定调用身份、检查权限并执行。事件和定时回调由服务端派发，技能按需返回动作。业务 API 和后台任务通过 `Executor` 提交动作数组，服务端检查 `proactive` 及每项动作权限。Rust 技能通过 `#[xa_skill]` 在结构体的固有 impl 上声明处理方法，由技能仓库的 `sdk/rust/xa-skill-sdk` 托管进程入口、鉴权和回调，协议类型位于 `packages/xa-skill-protocol`，其他语言可直接实现 [技能协议](SKILL_DEV_GUIDE.md)。控制台由 `packages/xa-web` 构建后嵌入服务端。

本次配置不兼容旧版本。备份旧数据，使用新目录重新绑定账号和音箱，重新生成助手配置。助手只使用一个 [server] 配置段，详见 [通信协议](PROTOCOL.md)。

## 本地验证

先构建正式前端，再运行 `cargo build --workspace` 和 `cargo test --workspace`。使用 Python 3.11 及以上版本并安装 websockets 14 或更高版本。

- 测试外部技能前，先在同级 `xa-buddy-skills` 仓库运行 `cargo build --workspace --locked` 和 `cargo build --locked -p xa-skill-sdk --example greeting`。运行 `python tests/integration/skill_sdk.py` 可验证六个 Rust 技能的启动、API 及主动请求授权。
- `python tests/integration/webhook_audio.py` 验证 GET、POST、一次性流、普通与带鉴权的播放动作、中转地址回收、组合动作顺序、过期事件和整组校验。
- `python tests/integration/dialog_audio.py` 在临时目录启动真实服务端、独立测试技能和模拟音箱。
- 编译同级目录 xa-buddy-skills 的工作区后，可运行 `tests/integration/integration-test-phase2.py` 与 `integration-test-phase3.py`，验证 Webhook、局域网唤醒、模拟音乐库和日程播报。
- 模拟音箱只验证通信与状态流转。实际播放结束上报、麦克风和云端在线状态仍需真机验证。
