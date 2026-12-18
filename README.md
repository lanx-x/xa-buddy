# xa-buddy

**小爱搭子，让你的智能音箱拥有更多可能。**

xa-buddy 是一个可自行部署的智能音箱扩展平台。安装技能后，你可以用语音播放私人音乐、查询日程、与 AI 对话或控制家中的设备。目前支持小米小爱音箱。

> 🌐 在线体验（免服务器纯前端 Demo）：<a href="https://lanx-x.github.io/xa-buddy/" target="_blank" rel="noopener noreferrer">https://lanx-x.github.io/xa-buddy/</a>  
> 技能列表来自构建时的官方仓库，设备控制、安装和启停操作均在浏览器本地模拟。

## 核心特性

- 两种接入方式
  - **小米云端**。扫码绑定小米账号，无需 SSH。语音指令通过云端获取，响应会有延迟，连续对话需要再次唤醒。
  - **音箱助手**。在已开启 SSH 的音箱上安装 xa-agent。助手主动连接唯一的服务器，支持免唤醒追问。切回小米云端后助手待机，保留管理连接。

- 多种指令识别方案
  - 官方云端接口轮询
  - 小爱语音接管（`xiaomi_aivs_hook`）：内嵌 `LD_PRELOAD` Hook 在 JSON 解析层同步匹配技能触发词并丢弃官方响应，零漏音抢答。
  - 小米日志监听（`xiaomi_log_poll`）：轮询原厂识别日志 + ALSA 静音抑制，作为通用兜底方案。
  - 原厂拾音 + 独立识别（`xiaomi_aec_uplink`）：捕获音箱原生 AEC 纯净音频流上行至可选 `xa-voice` 引擎，支持自定义唤醒词(但是唤醒成功率低于"小爱同学")
- 微内核 + 独立子进程 Skill 架构
  - 所有业务能力以独立子进程运行，支持热启停、热重载配置、Web 实时日志查看（`stdout` / `stderr`）与一键热重启。
  - 全局仲裁与按星期静音时段策略，统一协调主动播报、语音回复与后台媒体播放。
- 开箱即用的 Web 控制台
  - React + TypeScript + Tailwind CSS 构建并通过 `rust-embed` 内嵌进单个 `xa-server` 二进制，支持音箱音量滑块调节以及浅色 / 暗色 / 跟随系统主题。

## 技能安装与镜像预置

核心镜像默认不预置技能。首次使用时在「技能中心」从仓库安装或上传技能包。技能和配置保存在 `./data`。

维护者可在 [deploy/presets.toml](deploy/presets.toml) 指定需要预置的版本及 amd64、arm64 的 ZIP 下载地址与 SHA-256。仅添加可信来源，预置技能会获得清单声明的权限。运行 `python3 scripts/presets.py --check` 检查清单。Docker 发布和 `make dev` 共用清单，空清单不会请求技能仓库。

以下技能由 [xa-buddy-skills](https://github.com/lanx-x/xa-buddy-skills) 独立发布，可在「技能中心 → 技能仓库」中查看[官方索引](https://lanx-x.github.io/xa-buddy-registry/index.json)并安装。

- **日程管理（`schedule`）**：支持 `webcal://` / `.ics` 日历订阅（完整支持 `UNTIL` / `COUNT` / `EXDATE` / `RECURRENCE-ID` / `CANCELLED`）、按星期自定义早间播报时间与临近日程提前提醒。
- **语音规则（`rules`）** 将关键词或正则匹配到的语音交给本地动作或远端 Webhook。本地响应执行完即结束，远端响应可以追问。见[配置示例](docs/VOICE_RULES_DESIGN.md)。

- **大模型对话（`llm`）**：接入采用 OpenAI 接口格式的服务（OpenAI / DeepSeek / 通义千问 / Ollama 等），默认支持多轮连续对话、自动开麦免唤醒追问与网页独立对话面板。
- **本地音乐库（`music`）**：对接 Jellyfin / Plex / Subsonic / 飞牛音乐，支持远端歌单拉取、语音点歌、连续自动切歌、断点续播与队列控制。
- **网络电台（`radio`）**：直播电台收听，支持频道收藏、语音别名点播以及 HLS 直连 / 零 FFmpeg AAC 代理流。
- **局域网唤醒（`wol`）**：语音或接口发送 Wake-on-LAN 魔术包唤醒局域网主机，支持服务端直发与音箱代发。
- **这瓜保熟吗（`gua-skill`）**：基于 Python 3 的官方示例技能。

---

## 快速部署

可选择单文件运行或 Docker Compose。两种方式都内嵌 Web 控制台，默认使用 `37890` 端口和当前目录下的 `data/`。使用小米云端只需启动服务端。

### 单文件运行

从 [GitHub Releases](https://github.com/lanx-x/xa-buddy/releases) 下载对应的服务端文件及同一版本的 `checksums.txt`。

| 运行服务端的系统 | ARM64 | x86_64 |
| --- | --- | --- |
| Linux | `xa-server-linux-aarch64` | `xa-server-linux-x86_64` |
| macOS | `xa-server-macos-aarch64` | `xa-server-macos-x86_64` |

以 Apple 芯片的 Mac 为例，在下载目录中执行以下命令。其他平台请调整文件名。

```bash
file=xa-server-macos-aarch64
grep "  ${file}$" checksums.txt | shasum -a 256 -c - &&
  chmod +x "$file" && ./"$file"
```

Linux 也可以用 `sha256sum -c -` 校验。程序运行后访问 `http://127.0.0.1:37890`。升级时先校验新版，再停止服务、替换程序并从原目录启动。也可以用 `--data-dir` 固定数据目录。

### Docker Compose

将 [deploy/docker-compose.yml](deploy/docker-compose.yml) 下载到独立的部署目录，在该目录中运行 Docker Compose 命令，拉取 GitHub Container Registry（GHCR）预构建镜像。

```bash
mkdir -p xa-buddy && cd xa-buddy
wget https://raw.githubusercontent.com/lanx-x/xa-buddy/main/deploy/docker-compose.yml

# 启动核心服务
docker compose up -d

# 如需同时启用可选的独立语音引擎 xa-voice
docker compose --profile all up -d
```

### 选择服务端镜像

| 部署目录中 `.env` 的设置 | 镜像 | 运行环境 |
| --- | --- | --- |
| 不设置 `XA_RUNTIME` 或留空（默认） | `xa-buddy` | Alpine 基础版，适合原生二进制技能 |
| `XA_RUNTIME=python` | `xa-buddy-python` | 包含 Python 3.12，支持原生技能和 Python 脚本技能 |

技能仓库和已安装列表会标出「需要 Python」。缺少 Python 运行环境时，技能中心会提示切换镜像，并暂停该技能的安装、更新或启用。已安装且带界面的技能都会列在桌面侧栏「技能面板」，停用的技能可从面板入口启用。

如需使用「华强买瓜」等 Python 技能，请在 `docker-compose.yml` 同目录的 `.env` 中设置以下内容。

```dotenv
XA_RUNTIME=python
XA_VERSION=latest
```

`XA_VERSION` 可改为具体版本标签，同时用于独立语音引擎。删除 `XA_RUNTIME=python` 即可切回基础版，两版沿用相同的 `./data` 和端口。切换或升级后执行以下命令。

```bash
docker compose pull && docker compose up -d
```

- 持久化数据目录：`./data`（挂载至容器 `/app/data`）
- 可选语音模型目录：`./voice-models`（启用 `all` profile 时挂载至 `/models`）

启动后浏览器访问 `http://<服务器IP>:37890`：
1. 点击「音箱管理 → + 添加音箱」：
   - 选择「小米云端」扫码绑定小米账号（支持多账号）；
   - 或选择「安装音箱助手」，复制一行安装命令在已开启 SSH 的小爱音箱上执行即可自动连接服务器。
2. 如需给音箱开启 SSH，可参考 [open-xiaoai 刷机教程](https://github.com/idootop/open-xiaoai/blob/main/docs/flash.md)。

### 音箱助手的下载与缓存

助手只运行在音箱上。选择「音箱管理 → 添加音箱 → 安装音箱助手」，在音箱的 SSH 终端执行页面提供的命令。脚本识别音箱的处理器类型，服务端按需下载与自身版本一致的 `xa-agent-linux-aarch64`、`xa-agent-linux-armv7` 或 `xa-agent-linux-x86_64`。音箱只需要能访问服务端。

每个版本和架构首次使用时，服务端需能访问 GitHub Releases 及其附件。校验通过的程序和校验值保存在 `data/agent/<版本>/`。多台同架构音箱共享缓存，服务器重启后仍可离线复用。镜像中不再打包助手。缓存损坏时会尝试重新下载，未能取得有效程序时不会下发安装或重启指令。详见[离线准备和发布流程](docs/ARCHITECTURE.md#音箱助手分发)。

## 检查和安装更新

打开「设置 → 更新」查看版本，或点击「检查更新」。默认在启动 30 秒后检查一次，此后每天检查。可关闭自动检查。检查只读取版本信息，安装由你确认。网络异常时保留上一次成功获取的结果。

- **Docker 服务端和语音引擎**　在「查看新版」中阅读发布说明并复制命令，在部署目录执行。若使用固定版本，请先调整 `XA_VERSION`，保留 `XA_RUNTIME`。启用了独立语音引擎时勾选「同时更新独立语音引擎」，对应命令为 `docker compose --profile all pull && docker compose --profile all up -d`。服务端不操作宿主机 Docker。
- **技能**　在「技能中心 → 已安装」单独更新，或选择「全部更新」。只更新有官方仓库安装记录的技能。手动上传、挂载目录和镜像预置的技能由部署者维护。停用的技能保持停用，启动失败会恢复原程序。更新不会还原技能写入的数据，重要数据请先备份。
- **音箱助手**　先更新服务端。在线音箱使用助手连接、架构受支持且助手版本低于服务端时，「音箱管理」会显示更新按钮。助手会短暂重启，重新连接并报告目标版本后才显示成功。未上报处理器类型的助手可通过「添加音箱」中的安装命令重新部署。

## 本地开发

`npm --prefix packages/xa-web run build:demo` 在构建时读取[官方技能索引](https://lanx-x.github.io/xa-buddy-registry/index.json)。Demo 在浏览器内模拟版本检查、更新、安装和启停，刷新页面会重置操作。重新构建 Demo 即可更新技能列表。正式前端使用 `npm --prefix packages/xa-web run build`，无需连接技能仓库。

开发命令使用 [docker-compose.dev.yml](docker-compose.dev.yml)。请安装 Docker Compose、Rust（rustup）、Zig、cargo-zigbuild、Python 3.11+、uv（可选，推荐）、Node.js、npm 和 curl，在仓库根目录运行。

```bash
make dev          # 只启动或更新 xa-server，访问 http://127.0.0.1:37890
make dev-all      # 启动 xa-server 和 xa-voice 联调
make dev-voice    # 只启动或更新 xa-voice，保留正在运行的 xa-server
make dev-voice-runtime  # 只重建语音开发镜像，不重启容器
make log     # 跟踪开发服务日志
make dev-shell    # 进入 xa-server 容器
make dev-stop     # 停止两个开发服务，保留数据和模型
```

开发与部署都使用 **37890** 和 **./data**。同一时间只运行一个服务实例。切换前请先停止正在运行的服务，避免多个实例同时写入配置。

`make dev` 使用带 Python 的开发环境。首次运行会准备匹配 Docker 引擎架构的 Linux musl 编译目标和 Alpine 运行镜像。后续在宿主机增量编译服务端，使用 Python 3.11+ 准备预置目录，挂载 `target/docker-dev`，再重建容器。Dockerfile 中的运行环境变更后执行 `make dev-runtime` 和 `make dev`。正式发布仍使用 `make build-docker` 构建完整镜像。

- 只改 React 前端时运行 `make dev-web`，无需重启容器。
- 音箱助手按需构建。运行 `make dev-agent` 生成 aarch64 版本，或运行 `XA_AGENT_TARGET=armv7-unknown-linux-musleabihf make dev-agent` 生成 armv7 版本。开发服务优先读取 `target/docker-dev/agents/` 中的对应文件，缺少时使用正式下载流程。调试未发布的版本时请先运行 `make dev-agent`。
- 音频中转默认尝试从宿主机路由推断地址。多网卡或 VPN 环境可在根目录 `.env` 设置 `XA_AUDIO_BASE_URL=http://192.168.1.100:37890`，换成音箱可访问的地址后重新运行 `make dev`。
- 需要原生调试时，先运行 `make dev-stop`，再运行 `make dev-native`。使用 `make dev-native-stop` 停止原生服务。

### 联调独立语音引擎

1. 运行 `make dev-all`。首次启动会构建 Python 运行环境（镜像内使用 `uv` 安装依赖），并下载缺少的模型到 `packages/xa-voice/models/`。控制台就绪时模型可能仍在下载，用 `make log` 查看进度。
2. 在「设置」启用独立语音引擎，填写 `ws://xa-voice:37900/ws` 和全局唤醒词。两个容器通过同一个 Compose 网络通信。
3. 在音箱管理中，将支持 PCM 上行的音箱切换到「独立语音引擎」，说出唤醒词和语音指令，观察两个服务的日志。

修改 Rust 代码后运行 `make dev`，不会重启语音引擎。修改 `packages/xa-voice/xa_voice/` 或 `download_models.py` 后运行 `make dev-voice`，容器会重新加载挂载的源码。修改语音引擎的依赖或 Dockerfile 后，运行 `make dev-voice-runtime && make dev-voice` 重建镜像并替换语音容器。模型目录会保留，服务端的语音引擎开关保持原值。`make build-voice` 在本机准备 `.venv` 时同样优先使用 `uv`，未安装时回退 `pip`。

宿主机调试可连接 `ws://127.0.0.1:37900/ws`。根目录 `.env` 中的 `XA_VOICE_PORT` 只改变宿主机端口，容器之间仍使用 37900。切换到独立部署或原生运行前，请先停止使用同一端口和模型目录的实例。


---

## 运行日志

在「对话记录」展开一次对话，检查命中的技能、每一轮回复和开麦时机。「系统日志」支持按音箱、连接方式、技能、分类与级别筛选，也可以导出 JSON。「实时事件」显示页面连接后收到的状态变化。

内存保留最近 2,000 条日志。对话记录直接显示语音识别原文，未命中技能时也可搜索。日志和实时事件不做脱敏，分享导出文件或 Docker 日志前请检查对话、声纹昵称和访问凭据。已写入 Docker 的日志不会随控制台清空。详见[调试指南](docs/SKILL_DEV_GUIDE.md#8-调试与日志查看)。

## 自定义技能开发

Rust 技能独立编译，在 `src/main.rs` 中为结构体的 `impl` 添加 `#[xa_skill]`，按需声明语音、媒体、事件、定时任务和业务 API。SDK 自动生成入口并管理 HTTP 通信。见[可编译示例](https://github.com/lanx-x/xa-buddy-skills/blob/main/sdk/rust/xa-skill-sdk/examples/greeting.rs)与[SDK 设计](https://github.com/lanx-x/xa-buddy-skills/blob/main/docs/SKILL_SDK_PLAN.md)。

技能通过 HTTP 返回动作，由服务端操作音箱。音频可以来自 URL、技能包内文件或技能私有流。外部技能的主动操作、媒体播放、音量和 UDP 等权限需要在清单中声明并由部署者授权。例如自定义播放器需要主动播放时，在 Compose 的 `.env` 中设置 `XA_SKILL_GRANTS='{"my-player":["proactive","play_media","media_control"]}'` 并重新创建容器。完整示例见[权限与主动操作](docs/SKILL_DEV_GUIDE.md#52-权限与主动操作)。

安装「语音规则」并选择远端响应后，一般的需求可以通过 HTTP 请求完成；如果需要更多定制化，也可以开发独立自定义技能。

自定义技能支持使用 **Rust / Go** 编译为独立单文件二进制，或直接使用 `xa-buddy-python` 内置的 **Python 3** 编写脚本技能：

- 两版镜像都基于 Alpine。原生二进制技能需编译为 Linux musl 静态二进制。Python 脚本技能需选用 `xa-buddy-python`，在 `skill.toml` 中声明 `runtime = "python"`。
- 在 Web 控制台「技能中心 → + 添加本地技能」中支持直接拖拽或点击上传 `.zip` 技能包热安装，也可放到持久化数据目录 `data/custom-skills/` 内加载。
- 完整目录规范、`skill.toml` 配置、HTTP 回调协议及 Rust / Go / Python 最小可运行示例请参考 [自定义技能开发指南](https://lanx-x.github.io/xa-buddy/skill-dev-guide)（Markdown 源码见 [docs/SKILL_DEV_GUIDE.md](docs/SKILL_DEV_GUIDE.md)）。
- 开发调试期间，在技能卡片点击「日志」可实时查看该技能子进程的 `stdout` / `stderr` 与崩溃信息，点击「重启」即可热重载代码。

---

## 致谢与参考

本项目在音箱底层接入、语音交互拦截与音频采集等实现过程中参考并受益于以下优秀开源项目，在此表示诚挚感谢：

- [open-xiaoai](https://github.com/idootop/open-xiaoai)：提供了小爱音箱开启 SSH 刷机教程以及音箱端通信与音频/指令交互的重要参考。
- [xiaoai-plus](https://github.com/kslr/xiaoai-plus)：为小爱音箱端侧音频采集、远场唤醒与双助手共存等方案提供了宝贵的实践参考。

## 免责声明

- 个人爱好与学习项目：本项目由个人出于兴趣爱好开发，仅用于个人学习、技术研究与非商业用途，按“现状（AS IS）”提供，不作任何明示或暗示的担保。
- 刷机与使用风险自担：涉及开启设备 SSH、刷机、修改系统配置或运行 `xa-agent` 等操作均存在设备变砖、数据丢失、功能异常或丧失官方保修的风险。请务必在充分了解操作后果并做好备份的前提下谨慎操作，因使用本项目造成的任何直接或间接损失，均由使用者自行承担，作者不承担任何责任。
- 与小米官方无关：本项目为独立的第三方开源项目，与小米科技有限责任公司（Xiaomi）及小爱同学官方无任何关联、合作、隶属或背书关系。
- 版权与商标归属：文档及代码中提及的「小米」「Xiaomi」「小爱音箱」「小爱同学」「Apple」「Jellyfin」「Plex」等品牌名称、标识、商标及相关知识产权均归其各自合法所有者所有。本项目不提供任何受版权保护的音频/媒体资源，请确保你接入的曲库、日历及第三方 API 均符合相关法律法规与服务条款。

## License

[MIT](LICENSE)

## 音频中转地址

在 Docker、反向代理或多网卡环境中，将环境变量 `XA_AUDIO_BASE_URL` 设置为音箱可访问的服务器地址，例如 `http://192.168.1.100:37890`。容器端口映射、域名和防火墙需允许音箱访问这个地址。默认自动推断本机地址和实际监听端口。

参阅 [架构](docs/ARCHITECTURE.md)、[通信协议](docs/PROTOCOL.md) 和 [技能开发指南](docs/SKILL_DEV_GUIDE.md)。
