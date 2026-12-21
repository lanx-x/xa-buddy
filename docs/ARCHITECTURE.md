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
4. 中转令牌只对应一个固定来源。在系统设置中填写音箱实际可访问的服务端地址。令牌可重复读取，按敏感信息处理，避免记录完整 URL。只安装可信技能，服务端可以访问技能提供的内网来源。

## 规则与编排与 HTTP 步骤

`rules`（规则与编排）统一维护关键词、正则和有序步骤列表。步骤可使用内置动作、用 `invoke_skill` 调用其他已安装技能，或用 `http_request` 发送 HTTP 请求；调用方需要 `compose` 权限。服务端展开 `invoke_skill`：目标技能使用自己的实例密钥和独立媒体预留编号执行 `/invoke/voice`，其动作按目标技能的权限校验，媒体会话仍归目标技能所有；展开后的静态动作先整体校验再依次执行，最后一步目标技能可以请求追问并把后续会话所有权切换到目标技能。`http_request` 在步骤位置、前一个动作完成后才发送，可按 `retries` 重试；`delay` 会暂停后续步骤指定毫秒；整条展开序列共享 180 秒执行预算；`response_mode=auto` 会在当前位置把文本响应转为播报、JSON 响应转为受限制的动作（不能追问、不能调用技能或嵌套 HTTP）、音频响应转为播放，失败则终止整条规则。定时任务、事件/媒体回调、主动操作不允许 `invoke_skill` 或 `http_request`。

音箱只从 xa-server 的 `/audio/reply/{token}` 取音频，音频来源由服务端校验并创建临时中转地址，按播放结束、取消或过期回收。HTTP 步骤返回的音频响应由服务端直接通过中转地址播放，不重新请求远端接口。每段 `play_audio` 单独登记播放编号，收到匹配的播放结束事件后才继续。`play_media` 放在整条步骤最后，交给服务端管理媒体会话。音箱可达的地址在系统设置中配置。

## 日志与对话追踪

`packages/xa-log` 统一处理 tracing 字段与 JSON 输出。事件通过 `category` 显式选择分类，未指定时使用模块默认值。控制台不解析消息文案。服务端通过 `log_hub.rs` 保存同一份有界记录，技能输出和生命周期事件使用 `skill_id` 区分。实时事件仍通过独立的 SSE 通道推送。

新语音指令获得 `session_id`，只有路由到现有会话的追问才复用它。每轮使用音箱的 `dialog_id`。队列任务复制本轮字段，音频中转在登记时保存上下文，以便后续 HTTP 请求、播放结束和地址回收关联到同一个 `playback_id`。媒体所有权使用独立的 `media_session_id`。切换技能、用户停止、音箱离线、超时和正常结束会产生相应的结束事件。

`RUST_LOG` 控制进程输出。服务端内存日志默认记录 xa-server、xa-backend 的 DEBUG 及以上级别，可用 `XA_LOG_FILTER` 调整，例如 `warn,xa_server=trace,xa_backend=debug`。调高控制台筛选范围无法恢复采集时已过滤的事件。日志查询见[协议](PROTOCOL.md#34-运行日志)。

## 扩展接入方式

`packages/xa-speaker-types` 定义输入、输出和播放状态。`packages/xa-backend` 提供 `SpeakerBackend` 与 `BackendEvent`。`packages/xa-agent-protocol` 负责助手通信；音箱端的 `SpeakerPlatform` 只处理本机硬件和系统差异。

以未来某个厂商开放云端语音接口为例，先实现账号授权和设备关联，再增加对应的 `BackendBinding`、`BackendKind` 和 `BackendProvider`，在 `BackendRegistry::builtin` 注册。将厂商事件转换为统一事件，声明实际支持的能力。补充授权界面、接入方式文案、Demo 数据和切换测试。当前注册表随服务端编译，需要修改代码并重新构建。云端接入无需在音箱上实现新平台。

## 技能和部署

SDK 和所有技能由 [xa-buddy-skills](https://github.com/lanx-x/xa-buddy-skills) 独立维护。核心镜像按 `deploy/presets.toml` 打包已发布的技能，默认列表为空。技能在子进程中通过 HTTP 通信。语音和媒体回调返回动作，服务端绑定调用身份、检查权限并执行。事件和定时回调由服务端派发，技能按需返回动作。业务 API 和后台任务通过 `Executor` 提交动作数组，服务端检查 `proactive` 及每项动作权限。Rust 技能通过 `#[xa_skill]` 在结构体的固有 impl 上声明处理方法，由 `xa-buddy-skills` 仓库的 `sdk/rust/xa-skill-sdk` 托管进程入口、鉴权和回调，协议类型位于 `packages/xa-skill-protocol`，其他语言可直接实现 [技能协议](SKILL_DEV_GUIDE.md)。控制台由 `packages/xa-web` 构建后嵌入服务端。

每个音箱助手通过一个 `[server]` 配置段指定连接的服务端，详见 [通信协议](PROTOCOL.md)。

## 音频处理总线

LX06 的全双工采集采用 ALSA 共享采集 + 服务端回声消除。音箱助手在显式初始化阶段按 `micocfg_model` 解析数据化的音频采集 Profile（内置 LX06：`arecord -D noop` 原生 48 kHz 8 通道 `S32_LE` / `dsnoop`，固定麦克风 CH5 与播放参考 CH6，开启 `Loopback Enable`；未知机型回退半双工，可通过 `agent.toml` 的 `[audio.models.<MODEL>]` / `[audio.profile]` 覆盖设备名、采样格式、通道、增益与混音器控制），`device_info()` 保持纯只读快照。为保证冷启动待机零侵入，回声参考探测在 `Activate` 激活时执行（且播放活跃时自动标记为可重试的 `Busy` 而不打断播放）：探测先校验完整的 `EchoRefPacker` 打包与降采样链路，再捕获目标格式并播放一段短暂低音量校准 chirp，经打包为规范 16 kHz 双通道 `S16_LE`（CH0=麦克风，CH1=硬件同步播放参考）后验证参考能量与互相关性；硬件不支持自动降级半双工，混音器恢复失败则进入统一待机恢复状态，并在冷启动/待机清理时恢复残留的 `loopback.before`。探测结果通过 `capabilities_updated` 与 `DeviceInfo.echo_probe` 上报服务端。探测通过后 Agent 与原厂 PNS 并行采集，按规范 16 kHz 双通道 `S16_LE` 契约每 20 ms 携带 `echo_reference` 增益调参元数据上送至 `xa-server`（因此 `speaker_caps.audio_session.echo_reference` 为 `true`）。服务端 `audio_bus.rs` 严格校验规范线格式，在每条带回声参考的上行流上运行独立 WebRTC AEC3 线程（`audio_aec.rs`），会话在发出 `session.start` 前等待 AEC3 初始化就绪以消除启动竞态；若初始化或运行中 AEC3 失败则降级为仅提取 CH0 的半双工门控，并在运行中向技能推送 `session.duplex_changed`。无需 `LD_PRELOAD` Hook 或重启原厂 PNS；小米云端不提供这条采集路径。

服务端 `audio_bus.rs` 统一接收音箱上行 PCM，在每台音箱独立任务中按原始格式一次性规范化为 16 kHz 单声道 S16_LE，再依次执行可插拔 `AudioProcessor` 阶段（可扩展降噪/AEC 等），最后分发给注册的 `AudioConsumer`（技能双向音频会话与可选 `xa-voice`）；技能下行 PCM 携带实际采样格式经过同一处理器链后写入音箱。`xa-voice` 处理器保持可选，不注册时总线为直通。音频流使用 `(connection_generation, stream_generation, stream_id)` 完整身份，连接替换时总线立即失效旧连接的全部音频流和积压任务，异步处理器完成后再次校验流身份；路由创建时绑定不可变连接身份，只允许订阅同一连接上的音频流，流重启时重置序列边界。

实时音频会话的启动、运行、停止与完成通知由每台音箱的 Actor 内部 `RealtimeController` 管理；Backend 通过 `RealtimeAudioEndpoint` 原子获取一个绑定当前已完成 Hello 握手的连接句柄（包含能力快照、硬件采集/PCM/指示灯/播放控制及连接关闭订阅），获取失败直接失败而不会回退到动态连接，且 Actor 会校验 Endpoint 连接代次与当前连接一致后才启动会话。会话任务只持有 Endpoint，因此旧连接上的清理和播放控制不会误发到替换后的新连接，连接关闭也会直接取消运行中的会话。设备连接绑定由统一同步路径协调：连接建立/断开事件、Cloud/Agent 模式切换与广播 `Lagged` 后的状态重建都会从 Backend 原子绑定快照同步 `AudioBus` 连接、带流代次的上行流及 Actor 连接代次；Actor 通过带 revision 的 watch 快照接收连接状态，不依赖可能乱序或阻塞邮箱的事件队列，`AudioBus` 区分连接失效与尚未上行并对无效连接拒绝会话订阅。每台设备的绑定同步、Agent 激活、输入模式和触发词配置由设备级绑定锁串行，模式切换作为独立任务完整执行准备、切换、同步和收尾，HTTP 取消不会留下永久切换状态，关键清理失败会中止切换并保留恢复阻塞。Agent 侧 `InputRouter` 以统一采集租约与普通输入恢复状态管理启动回滚、取消回收、复用、停止、待机、断连和关闭，普通输入在异步停止/启动期间保持所有权登记；待机清理失败会保留恢复状态并禁止激活。会话使用设备独立的播放协调器管理后台媒体暂停、恢复与打断，PCM 输出结束与取消均等待 Agent ACK，关键清理先确认输出和麦克风释放再异步收尾指示灯和技能 WebSocket，指示灯命令按设备串行并按会话所有权校验，硬件资源释放完成后才完成会话交接。

## 版本检查与更新

`xa-server/src/api/updates.rs` 汇总三类版本来源。服务端与独立语音引擎共用发布索引，技能使用技能集市，助手以服务端随附的目标助手版本为目标，检查时不下载附件。`xa-agent` 使用 `packages/xa-agent/Cargo.toml` 中的独立版本号；服务端发布只升级工作区版本，不会触发助手提醒。本地开发设置 `XA_DEV_AGENT_DIR` 时，更新检查以该目录中助手程序内嵌的完整版本（含构建标识）为目标，构建标识在存在未提交改动时附加时间戳，因此重新构建本地助手即可提示音箱更新。`scripts/xa.py release` 默认比较上一个正式发布标签，检查 `packages/xa-agent`、`packages/xa-agent-protocol`、`packages/xa-speaker-types` 以及工作区依赖清单是否有变化，仅在需要时自动为助手版本递增 patch；也可用 `--agent none` 跳过或用 `--agent <spec>` 手动指定版本。自动检查默认开启，启动后 30 秒首次检查，随后间隔 24 小时。`data/update_settings.json` 存储开关，`data/updates_cache.json` 保存最近结果。读取时根据当前安装来源、平台、运行环境和在线音箱重新计算可用更新。

发布 `vX.Y.Z` 标签前将工作区版本同步为 `X.Y.Z`。`release.yml` 分别构建 Docker 镜像与独立程序。基础版、Python 版和语音引擎镜像全部发布成功且七个程序通过校验后，工作流创建带自动发布说明的草稿，上传程序与 `checksums.txt` 后公开 Release，再触发 `pages.yml`。GitHub Pages 从 `gh-pages` 静态分支直接发布：Demo 工作流在 Web 相关变更时构建产物并更新该分支，同时保留已有的 `version.json`。Release 发布完成后，`scripts/release.py` 运行 `scripts/version_index.py`，选取正式 Release 中最高的语义化版本，并只更新 `gh-pages` 分支中的 `version.json`；服务端更新检查地址 `https://lanx-x.github.io/xa-buddy/version.json` 保持不变，以兼容旧版本服务端。首次发布正式版前没有版本索引。Demo 使用浏览器内的模拟更新状态。

`skills/install.rs` 在技能目录所在文件系统内解压并校验安装包。集市安装写入 `.xa-install.json`，本地 ZIP 和二进制部署清除来源记录。服务端保留原目录至新程序通过检查，再删除备份。若进程在切换期间中断，下次启动会先恢复 `.rollback` 中的原目录。配置、触发词覆盖和业务数据独立保存。批量任务逐个执行，各自报告结果。

### 音箱助手分发

服务端和助手使用独立版本号，分别提供独立的可执行文件；助手安装包仍随服务端 Release 发布。Web 控制台嵌入服务端。Docker 镜像与原生服务端都通过 `agent_dist.rs` 提供助手。首次安装时脚本通过 `uname -m` 选择架构。更新时服务端从 `hello` 读取架构，只有用户确认后才准备文件。

1. 按目标助手版本和助手架构定位 `data/agent/<助手版本>/xa-agent-linux-<架构>` 和同名 `.sha256` 文件。每次读取都核对 SHA-256、ELF 架构和内嵌版本。
2. 缓存缺失或无效时，先从 `https://github.com/lanx-x/xa-buddy/releases/download/v<服务端版本>/checksums.txt` 读取对应文件的摘要，再下载同一 Release 的程序。每个架构单独加锁，校验通过后通过临时文件重命名写入缓存。单个程序最大 64 MiB。失败后可重试，不回退到其他架构或版本。
3. 需要离线安装时，先从当前服务端 Release 下载对应程序和 `checksums.txt`，核对摘要。将程序放在上述缓存目录，旁边创建 `<完整文件名>.sha256`，内容仅为该文件的 64 位十六进制 SHA-256 值。目录版本号使用不带 `v` 和构建标识的助手版本，例如 `data/agent/0.1.16/xa-agent-linux-aarch64`。
4. `make dev-agent` 将开发文件写入 `target/docker-dev/agents/`。开发环境通过 `XA_DEV_AGENT_DIR` 显式指定本地目录，优先读取其中同名文件，检查架构和版本，跳过远端摘要并与正式缓存隔离。生产环境请留空。

服务端随 `self_update` 下发本地下载地址、完整构建版本和 SHA-256。助手先在目标目录准备新文件，再替换程序，保留原文件用于启动早期退出时恢复。服务端通过同一音箱的新连接确认结果，超时后提示检查网络或重新部署。小米云端连接不参与助手更新。

### 构建独立发布附件

`scripts/release.py` 使用 Python 3.11+。构建服务端前先运行 `npm --prefix packages/xa-web ci` 和 `npm --prefix packages/xa-web run build`。Linux 目标使用 Zig 和 cargo-zigbuild，macOS 目标在 Mac 上构建。Rust 工具链通过 rustup 安装。产物输出到 `target/release-assets/`。自动发布只构建 Linux 服务端和音箱助手；macOS 服务端仍可手动构建，但不包含在 Release 附件和 checksums.txt 中。

```bash
python3 scripts/release.py agent-linux
python3 scripts/release.py server-linux
# 可选：仅本地构建，不会随 Release 发布
python3 scripts/release.py server-macos
# 汇集自动发布的 Linux 构建产物后执行
python3 scripts/release.py checksums
```

镜像构建、`make push-docker` 和手动触发镜像工作流都不创建 Release。正式分发须推送与工作区版本一致的新标签。

## 本地验证

先构建正式前端，再运行 `cargo build --workspace` 和 `cargo test --workspace`。使用 Python 3.11 及以上版本并安装 websockets 14 或更高版本。

- 测试外部技能前，先在同级 `xa-buddy-skills` 仓库运行 `cargo build --workspace --locked` 和 `cargo build --locked -p xa-skill-sdk --example greeting`。运行 `python tests/integration/skill_sdk.py` 可验证六个 Rust 技能的启动、API 及主动请求授权。
- `python tests/integration/webhook_audio.py` 验证 GET、POST、一次性流、普通与带鉴权的播放动作、中转地址回收、组合动作顺序、过期事件和整组校验。
- `python tests/integration/dialog_audio.py` 在临时目录启动真实服务端、独立测试技能和模拟音箱。
- 编译同级目录 xa-buddy-skills 的工作区后，可运行 `tests/integration/integration-test-phase2.py` 与 `integration-test-phase3.py`，验证规则 HTTP 步骤、局域网唤醒、模拟音乐库和日程播报。
- 模拟音箱只验证通信与状态流转。实际播放结束上报、麦克风和云端在线状态仍需真机验证。
