# `xa-voice` — 独立多唤醒词 + 本地 ASR 语音引擎

`xa-voice` 是 `xa-buddy` 的独立语音引擎 Sidecar（纯 CPU 运行，零云端 API 依赖，支持 Docker 与 Mac/Linux 原生运行）：
- **多唤醒词 KWS**：`sherpa-onnx` Zipformer WenetSpeech，支持在 `xa-buddy` Web UI 动态修改全局唤醒词与各 Skill 专属唤醒词，通过 `pypinyin` 实时热重载；
- **端点检测 VAD**：Silero VAD 自动判停；
- **本地离线 ASR**：SenseVoice-Small (int8)，普通 CPU 上 100–300ms 识别中/英/粤/日/韩语音。

## 与 xa-server 本地联调

在仓库根目录运行 `make dev-all`，两个服务共用开发网络。只开发语音引擎时，运行 `make dev-voice` 即可单独启动或重新加载本地源码。首次启动下载的模型保存在 `packages/xa-voice/models/`，后续启动复用。

修改 `requirements.txt` 或语音服务的 `Dockerfile` 后，在根目录依次运行以下命令。

```bash
make dev-voice-runtime  # 用 uv 安装依赖并重建开发镜像，保留当前容器
make dev-voice          # 使用新镜像启动或替换 xa-voice，保留模型目录
```

只修改 Python 源码时，运行第二条命令即可。两个命令都不会重启 xa-server 或更改控制台中的语音引擎开关。

使用 `make log` 跟踪日志，使用 `make dev-stop` 停止开发服务。联调参数放在仓库根目录的 `.env`。详细步骤见[联调独立语音引擎](../../README.md#联调独立语音引擎)。

## 独立运行

以下两种方式都从仓库根目录开始。与开发容器共用默认端口和模型目录，请先停止已有实例。

### 方式一：本机直接运行（Mac / Linux）

```bash
cd packages/xa-voice
python3 -m venv .venv && source .venv/bin/activate
uv pip install -r requirements.txt
python3 download_models.py
python3 -m xa_voice.server
```

优先使用 `uv` 安装依赖；未安装 `uv` 时可改用 `pip install -r requirements.txt`（`make build-voice` 也会在检测到 `uv` 时自动使用它）。

### 方式二：Docker Compose 一键部署（推荐）

```bash
cd packages/xa-voice
docker compose up -d --build
docker compose logs -f
```

镜像基于 `ghcr.io/astral-sh/uv:python3.11-bookworm-slim`（Debian slim / glibc），使用 `uv pip install` 安装依赖。未切换到 Alpine 是因为 `onnxruntime` 与 `sherpa-onnx` 目前只提供 manylinux（glibc）wheel，没有 musllinux 构建。

首次启动会自动将 Sherpa-ONNX 模型（KWS + Silero VAD + SenseVoice-Small int8）下载并持久化到 `./models`，后续重启无需重复下载。如需鉴权或调整 CPU 线程数，可在同目录放 `.env`：

```env
XA_VOICE_PORT=37900
XA_VOICE_THREADS=2
XA_VOICE_TOKEN=your-secret-token
```

## 在 `xa-buddy` Web UI 中启用
1. 打开 **「设置」** → 开启 **独立语音引擎（`xa-voice`）**，填写 `ws://xa-voice:37900/ws`（两项服务在同一 Compose 网络时使用。服务端运行在宿主机上时填 `ws://127.0.0.1:37900/ws`。分开部署时填写服务端可访问的语音引擎地址）与全局唤醒词（如 `贾维斯`）并保存；
2. 在任意 Skill 的配置弹窗中可填写 **专属唤醒词**（例如给大模型 Skill 绑定 `豆包同学`）；
3. 在音箱设备卡片上将语音输入方案切换为 **「独立语音引擎 (PCM 上行)」** 即可生效。
