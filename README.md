# xa-companion

小米音箱伴侣, 扩展小米音箱的使用场景，将小爱音箱打造成**低延迟、可编程、支持独立技能热插拔**的家庭语音交互与音频终端。

> 🌐 **在线体验（免服务器纯前端 Demo）**：[https://lanx-x.github.io/xa-companion/](https://lanx-x.github.io/xa-companion/)  
> 所有数据均在浏览器本地模拟，可直接体验设备控制、音量滑块、6 个内置技能面板、全局静音策略与明暗主题切换。

## 核心特性

- **双通道接入，兼容原厂与折腾玩家**
  - **云端添加（免 SSH）**：扫码绑定一个或多个小米账号，自动同步账号下的原厂小爱音箱，零刷机门槛。
  - **本地添加（需 SSH）**：一行命令在音箱上部署轻量 Rust 程序 `xa-agent`，通过**反向 WebSocket** 自动回连服务端（天然兼容 Docker 与跨网段/域名部署），并支持一键远程推送新服务端地址平滑迁移。
- **三种指令识别方案（音箱端热切换）**
  - **小米进程劫持（`xiaomi_aivs_hook`）**：内嵌 `LD_PRELOAD` Hook 在 JSON 解析层同步匹配技能触发词并丢弃官方响应，零漏音抢答。
  - **小米日志监听（`xiaomi_log_poll`）**：轮询原厂识别日志 + ALSA 静音抑制，作为通用兜底方案。
  - **原厂拾音 + 独立识别（`xiaomi_aec_uplink`）**：捕获音箱原生 AEC 纯净音频流上行至可选 `xa-voice` 引擎，支持自定义唤醒词（含 `alexa` / `hey_jarvis` 预训练模型）与本地 ASR。
- **微内核 + 独立子进程 Skill 架构**
  - 所有业务能力以独立子进程运行，支持热启停、热重载配置、Web 实时日志查看（`stdout` / `stderr`）与一键热重启。
  - 独立 `custom_skills_dir`（默认 `data/custom-skills`）支持直接运行或 Docker `-v` 挂载，不覆盖内置技能；支持 `.zip` 热安装。
- **内置 5 个实用技能**
  - **大模型对话（`llm`）**：接入任意 OpenAI 兼容 API（OpenAI / DeepSeek / 通义千问 / Ollama 等），支持多 Provider 语音切换与网页独立对话面板。
  - **本地音乐库（`music`）**：对接 Jellyfin / Plex / Subsonic / 飞牛音乐，语音点歌、自动连播、断点保护与队列控制。
  - **日程管理（`schedule`）**：支持 `webcal://` / `.ics` 日历订阅（完整支持 `UNTIL` / `COUNT` / `EXDATE` / `RECURRENCE-ID` / `CANCELLED`）、每日定时播报与日程前提醒。
  - **出站 Webhook（`webhook`）**：可视化配置语音关键词/正则转发外部 HTTP 服务并播报结果，动态规则自动同步至音箱劫持层。
  - **局域网唤醒（`wol`）**：语音或面板一键发送 Wake-on-LAN 魔术包唤醒电脑（支持服务端直发与音箱代发）。
- **开箱即用的 Web 控制台**
  - React + TypeScript + Tailwind CSS 构建并通过 `rust-embed` 内嵌进单个 `xa-server` 二进制，支持**浅色 / 暗色 / 跟随系统**主题。

---

## 快速部署

### 方式一：Docker Compose（推荐，无需克隆仓库）

只需下载编排文件即可直接拉取 GitHub Container Registry（GHCR）预构建镜像运行：

```bash
mkdir -p xa-companion && cd xa-companion
wget https://raw.githubusercontent.com/lanx-x/xa-companion/main/deploy/docker-compose.yml

# 启动核心服务（端口 37890）
docker compose up -d

# 如需同时启用可选的独立语音引擎 xa-voice（端口 37900）
docker compose --profile voice up -d
```

升级到最新版本：

```bash
docker compose pull && docker compose up -d
```

- 持久化数据目录：`./data`（挂载至容器 `/app/data`）
- 可选语音模型目录：`./voice-models`（启用 `voice` profile 时挂载至 `/models`）

启动后浏览器访问 `http://<服务器IP>:37890`：
1. 点击 **「设备中心 → + 添加音箱」**：
   - 选择 **「云端添加」** 扫码绑定小米账号（支持多账号）；
   - 或选择 **「本地添加」**，复制一行安装命令在已开启 SSH 的小爱音箱上执行即可自动反向连接上线。
2. 如需给音箱开启 SSH，可参考 [open-xiaoai 刷机教程](https://github.com/idootop/open-xiaoai/blob/main/docs/flash.md)。

### 方式二：源码本地开发 / 直接运行

环境要求：Rust 1.80+、Node.js 20+。

```bash
# 1. 构建服务、前端、agent并显示日志
make dev

# 2. 交叉编译小米音箱端 xa-agent（需安装 cargo-zigbuild 与 zig）
make build-agent

# 3. 生产发布构建（前端 + xa-server + 全部内置 Skill）
make build
```
---

## 自定义技能开发

服务端与 Docker 镜像**不打包** Python/Node 等额外运行时，必须是单文件独立二进制（零运行时依赖）：

- 启动 `xa-server` 后，在 Web 控制台点击 **「技能中心 → + 添加技能 → 查看完整开发指南」**（`/skill-dev-guide.html`）即可查看完整目录规范、`skill.toml` 配置、HTTP 回调协议、Go 零依赖示例与 AI Prompt 模板。
- 开发调试期间，在技能卡片点击 **「日志」** 可实时查看该技能子进程的 `stdout` / `stderr` 与崩溃信息，点击 **「重启」** 即可热重载代码。

---

## 常用命令（Makefile）

| 命令 | 说明 |
| :--- | :--- |
| `make dev` / `make dev-stop` | 启动(重启) / 停止本地开发服务 |
| `make build` | Release 构建前端 + `xa-server` 与全部内置 Skill |
| `make build-agent` | 交叉编译 LX06 静态 `xa-agent` |
| `make test` | 运行前端类型检查构建与 Rust 工作区单元测试 |

---

## 文档索引

- [系统架构设计（docs/ARCHITECTURE.md）](docs/ARCHITECTURE.md)
- [通信协议与 API 规范（docs/PROTOCOL.md）](docs/PROTOCOL.md)
- [待办清单（docs/TODO.md）](docs/TODO.md)
- [xa-voice 独立语音引擎说明（packages/xa-voice/README.md）](packages/xa-voice/README.md)

## 致谢与参考

本项目在音箱底层接入、语音交互拦截与音频采集等实现过程中参考并受益于以下优秀开源项目，在此表示诚挚感谢：

- [open-xiaoai](https://github.com/idootop/open-xiaoai)：提供了小爱音箱开启 SSH 刷机教程以及音箱端通信与音频/指令交互的重要参考。
- [xiaoai-plus](https://github.com/kslr/xiaoai-plus)：为小爱音箱端侧音频采集、远场唤醒与双助手共存等方案提供了宝贵的实践参考。

## 免责声明

- **个人爱好与学习项目**：本项目由个人出于兴趣爱好开发，仅用于个人学习、技术研究与非商业用途，按“现状（AS IS）”提供，不作任何明示或暗示的担保。
- **刷机与使用风险自担**：涉及开启设备 SSH、刷机、修改系统配置或运行 `xa-agent` 等操作均存在**设备变砖、数据丢失、功能异常或丧失官方保修**的风险。请务必在充分了解操作后果并做好备份的前提下谨慎操作，因使用本项目造成的任何直接或间接损失，均由使用者自行承担，作者不承担任何责任。
- **与小米官方无关**：本项目为独立的第三方开源项目，与小米科技有限责任公司（Xiaomi）及小爱同学官方无任何关联、合作、隶属或背书关系。
- **版权与商标归属**：文档及代码中提及的「小米」「Xiaomi」「小爱音箱」「小爱同学」「Apple」「Jellyfin」「Plex」等品牌名称、标识、商标及相关知识产权均归其各自合法所有者所有。本项目不提供任何受版权保护的音频/媒体资源，请确保你接入的曲库、日历及第三方 API 均符合相关法律法规与服务条款。

## License

[MIT](LICENSE)
