# xa-buddy

**小爱搭子，解锁音箱更多玩法。**

xa-buddy 是一个可自行部署的智能音箱扩展平台。安装技能后，你可以用语音播放私人音乐、查询日程、与 AI 对话或调用任何网络服务。目前支持小米小爱音箱。

> 🌐 在线体验Demo：<a href="https://lanx-x.github.io/xa-buddy/" target="_blank" rel="noopener noreferrer">https://lanx-x.github.io/xa-buddy/</a>  
> 设备控制、安装和启停操作均在浏览器本地模拟。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshot-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshot-light.png">
  <img alt="应用界面截图" src="docs/screenshot-light.png" width="800">
</picture>

## 核心特性

- 两种接入方式
  - **小米云端**。扫码绑定小米账号，无需 SSH。语音指令通过云端获取，响应会有延迟，连续对话需要再次唤醒
  - **音箱助手**。在音箱上安装 xa-agent, 支持连续对话、自定义唤醒词、零漏音等更多特性。需要音箱开启SSH
- 多种指令识别方案
  - 官方云端接口轮询
  - 小爱语音接管（`xiaomi_aivs_hook`）：内嵌 `LD_PRELOAD` Hook 在 JSON 解析层同步匹配技能触发词并丢弃官方响应，零漏音抢答
  - 小米日志监听（`xiaomi_log_poll`）：轮询原厂识别日志 + ALSA 静音抑制，作为通用兜底方案
  - 原厂拾音 + 独立识别（`xiaomi_aec_uplink`）：捕获音箱原生 AEC 纯净音频流上行至可选 `xa-voice` 引擎，支持自定义唤醒词
- 可扩展
  - 核心具备播放文字、播放音频、连续对话、打断恢复、定时任务、动态更新触发词、事件回调等能力, 可基于核心能力开发各种技能
  - 技能以独立子进程在服务端运行，支持热启停、热重载配置、Web 实时日志查看与一键热重启
  - 全局仲裁与按星期静音时段策略，统一协调主动播报、语音回复与后台媒体播放
  - 在线技能仓库, 支持安装、卸载以及更新  
- 开箱即用的 Web 控制台
  - 样式自适应, 可在桌面端、移动端操作设备

---

## 快速部署

将 [deploy/docker-compose.yml](deploy/docker-compose.yml) 下载到独立的部署目录，在该目录中运行 Docker Compose: 

```bash
mkdir -p xa-buddy && cd xa-buddy
wget https://raw.githubusercontent.com/lanx-x/xa-buddy/main/deploy/docker-compose.yml

# 启动核心服务
docker compose up -d

# 如需同时启用可选的独立语音引擎 xa-voice, 则使用--profile all参数
docker compose --profile all up -d
```

启动后浏览器访问 `http://<服务器IP>:37890`：
1. 点击「音箱管理 → + 添加音箱」
   - 选择「小米云端」扫码绑定小米账号（支持多账号）
   - 或选择「安装音箱助手」，复制一行安装命令在小爱音箱上执行即可自动连接服务器
2. 如需给音箱开启 SSH，可参考 [open-xiaoai 刷机教程](https://github.com/idootop/open-xiaoai/blob/main/docs/flash.md)

目前发布了两种镜像:
| 镜像名称 | 基础镜像 | 运行环境 | 镜像体积 | 支持技能 |
| --- | --- | --- | --- | --- |
| xa-buddy | Alpine |不打包其他运行时 | 小 | 只支持二进制技能 |
| xa-buddy-python | Alpine| 打包了python3+uv | 大 | 支持二进制技能, 也支持Python技能|

技能仓库和已安装列表会标出「需要 Python」。缺少 Python 运行环境时，技能中心会提示切换镜像, 可在部署根目录下新增文件 .env 进行切换:
```bash
# 设置该环境变量后执行 docker compsoe up 将会使用 xa-buddy-python 镜像
XA_RUNTIME=python
```


## 本地开发

本地依赖 Docker Compose、Rust（rustup）、Zig、cargo-zigbuild、Python 3.11+、uv（可选，推荐）、Node.js、npm 和 curl，在仓库根目录运行:

```bash
# 使用容器启动服务
make dev          # 使用容器启动服务
make dev-all      # 启动 xa-server 和 xa-voice 联调
make dev-voice    # 只启动或更新 xa-voice，保留正在运行的 xa-server
make dev-voice-runtime  # 只重建语音开发镜像，不重启容器
make dev-logs     # 跟踪开发服务日志
make dev-shell    # 进入 xa-server 容器
make dev-stop     # 停止两个开发服务，保留数据和模型

# 不使用容器启动服务
make dev-native
```
---

## 自定义技能开发

技能仓库提供了「语音规则」技能, 可以满足大部分的需求. 不能使用它来实现的功能, 可以开发自定义的技能.

技能支持使用任何编程语言编译为独立单文件二进制，或直接使用 python3 编写技能(此时需要用户使用xa-buddy-python版的镜像), 详情参考 [自定义技能开发指南](https://lanx-x.github.io/xa-buddy/skill-dev-guide)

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
