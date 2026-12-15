# xa-buddy

小爱搭子，扩展小米音箱的使用场景，将小爱音箱打造成低延迟、可编程、支持独立技能热插拔的家庭语音交互与音频终端。

> 🌐 在线体验（免服务器纯前端 Demo）：<a href="https://lanx-x.github.io/xa-buddy/" target="_blank" rel="noopener noreferrer">https://lanx-x.github.io/xa-buddy/</a>  
> 所有数据均在浏览器本地模拟，可直接体验设备控制、音量滑块、6 个内置技能面板、全局静音策略与明暗主题切换。

## 核心特性

- 双通道接入，兼容原厂与折腾玩家
  - 云端添加（免 SSH）：扫码绑定一个或多个小米账号，自动同步账号下的原厂小爱音箱，零刷机门槛。
  - 本地添加（需 SSH）：一行命令在音箱上部署轻量 Rust 程序 `xa-agent`，通过反向 WebSocket 自动回连服务端（天然兼容 Docker 与跨网段/域名部署），并支持一键远程推送新服务端地址平滑迁移；切回云端模式时自动进入 Standby 待机并清理挂载。
- 三种指令识别方案（音箱端热切换）
  - 小米进程劫持（`xiaomi_aivs_hook`）：内嵌 `LD_PRELOAD` Hook 在 JSON 解析层同步匹配技能触发词并丢弃官方响应，零漏音抢答。
  - 小米日志监听（`xiaomi_log_poll`）：轮询原厂识别日志 + ALSA 静音抑制，作为通用兜底方案。
  - 原厂拾音 + 独立识别（`xiaomi_aec_uplink`）：捕获音箱原生 AEC 纯净音频流上行至可选 `xa-voice` 引擎，支持自定义唤醒词（含 `alexa` / `hey_jarvis` 预训练模型）与本地 ASR。
- 微内核 + 独立子进程 Skill 架构
  - 所有业务能力以独立子进程运行，支持热启停、热重载配置、Web 实时日志查看（`stdout` / `stderr`）与一键热重启。
  - 全局仲裁与按星期静音时段策略，统一协调主动播报、语音回复与后台媒体播放。
- 开箱即用的 Web 控制台
  - React + TypeScript + Tailwind CSS 构建并通过 `rust-embed` 内嵌进单个 `xa-server` 二进制，支持音箱音量滑块调节以及浅色 / 暗色 / 跟随系统主题。

## 内置技能

- 大模型对话（`llm`）：接入任意 OpenAI 兼容 API（OpenAI / DeepSeek / 通义千问 / Ollama 等），支持多 Provider 语音切换与网页独立对话面板。
- 本地音乐库（`music`）：对接 Jellyfin / Plex / Subsonic / 飞牛音乐，支持远端歌单拉取、语音点歌、连续自动切歌、中断续播与队列控制。
- 网络电台（`radio`）：接入中国广播（云听 `radio.cn`）直播频道，支持按地区与分类浏览、频道收藏与语音别名点播，以及 HLS 直连 / 零 FFmpeg AAC 代理流。
- 日程管理（`schedule`）：支持 `webcal://` / `.ics` 日历订阅（完整支持 `UNTIL` / `COUNT` / `EXDATE` / `RECURRENCE-ID` / `CANCELLED`）、按星期自定义早间播报时间与临近日程提前提醒。
- 出站 Webhook（`webhook`）：可视化配置语音关键词与正则捕获（`{{match.N}}`）转发外部 HTTP 服务，支持文本播报、音频流直推、JSON 动作协议与「仅触发不解析响应」模式，动态规则自动同步至音箱劫持层。
- 局域网唤醒（`wol`）：语音或面板一键发送 Wake-on-LAN 魔术包唤醒电脑，支持服务端直发与音箱代发。

---

## 快速部署

只需下载编排文件即可直接拉取 GitHub Container Registry（GHCR）预构建镜像运行：

```bash
mkdir -p xa-buddy && cd xa-buddy
wget https://raw.githubusercontent.com/lanx-x/xa-buddy/main/deploy/docker-compose.yml

# 启动核心服务
docker compose up -d

# 如需同时启用可选的独立语音引擎 xa-voice
docker compose --profile voice up -d
```

升级到最新版本：

```bash
docker compose pull && docker compose up -d
```

- 持久化数据目录：`./data`（挂载至容器 `/app/data`）
- 可选语音模型目录：`./voice-models`（启用 `voice` profile 时挂载至 `/models`）

启动后浏览器访问 `http://<服务器IP>:37890`：
1. 点击「设备中心 → + 添加音箱」：
   - 选择「云端添加」扫码绑定小米账号（支持多账号）；
   - 或选择「本地添加」，复制一行安装命令在已开启 SSH 的小爱音箱上执行即可自动反向连接上线。
2. 如需给音箱开启 SSH，可参考 [open-xiaoai 刷机教程](https://github.com/idootop/open-xiaoai/blob/main/docs/flash.md)。

## 本地开发

```bash
# 1. 构建服务、前端、agent 并显示日志
make dev

# 2. 交叉编译小米音箱端 xa-agent（需安装 cargo-zigbuild 与 zig）
make build-agent

# 3. 生产发布构建（前端 + xa-server + 全部内置 Skill）
make build
```

---

## 自定义技能开发

内置了 webhook 技能，一般的需求可以通过 HTTP 请求完成；如果需要更多定制化，也可以开发独立自定义技能。

服务端与 Docker 镜像不打包额外脚本运行时，自定义技能需使用 Rust / Go / C / C++ 等语言编译为独立单文件二进制（零运行时依赖）：

- 官方 Docker 镜像基于 Alpine Linux（不含 `glibc`），在容器内运行的自定义技能需编译为 Linux musl 静态二进制。
- 在 Web 控制台「技能中心 → + 添加技能」中支持直接拖拽或点击上传 `.zip` 技能包热安装，也可挂载 `data/custom-skills` 目录后点击「重新扫描目录」加载。
- 完整目录规范、`skill.toml` 配置、HTTP 回调协议及 Rust / Go / C 最小可运行示例请参考 [自定义技能开发指南](https://lanx-x.github.io/xa-buddy/skill-dev-guide.html)。
- 开发调试期间，在技能卡片点击「日志」可实时查看该技能子进程的 `stdout` / `stderr` 与崩溃信息，点击「重启」即可热重载代码。

---

## 常用命令（Makefile）

| 命令 | 说明 |
| :--- | :--- |
| `make dev` / `make dev-stop` | 启动(重启) / 停止本地开发服务 |
| `make build` | Release 构建前端 + `xa-server` 与全部内置 Skill |
| `make build-agent` | 交叉编译 LX06 静态 `xa-agent` |
| `make test` | 运行前端类型检查构建与 Rust 工作区单元测试 |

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
