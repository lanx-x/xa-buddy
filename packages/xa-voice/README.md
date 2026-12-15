# `xa-voice` — 独立多唤醒词 + 本地 ASR 语音引擎

`xa-voice` 是 `xa-buddy` 的独立语音引擎 Sidecar（纯 CPU 运行，零云端 API 依赖，支持 Docker 与 Mac/Linux 原生运行）：
- **多唤醒词 KWS**：`sherpa-onnx` Zipformer WenetSpeech，支持在 `xa-buddy` Web UI 动态修改全局唤醒词与各 Skill 专属唤醒词，通过 `pypinyin` 实时热重载；
- **端点检测 VAD**：Silero VAD 自动判停；
- **本地离线 ASR**：SenseVoice-Small (int8)，普通 CPU 上 100–300ms 识别中/英/粤/日/韩语音。

## 方式一：本机直接运行（Mac / Linux）

```bash
cd services/xa-voice
python3 -m venv .venv && source .venv/bin/activate
pip install -r requirements.txt
python3 download_models.py
python3 -m xa_voice.server
```

## 方式二：Docker Compose 一键部署（推荐）

```bash
cd services/xa-voice
docker compose up -d --build
docker compose logs -f
```

首次启动会自动将 Sherpa-ONNX 模型（KWS + Silero VAD + SenseVoice-Small int8）下载并持久化到 `./models`，后续重启无需重复下载。如需鉴权或调整 CPU 线程数，可在同目录放 `.env`：

```env
XA_VOICE_PORT=37900
XA_VOICE_THREADS=2
XA_VOICE_TOKEN=your-secret-token
```

## 在 `xa-buddy` Web UI 中启用
1. 打开 **「全局策略」** → 开启 **独立语音引擎（`xa-voice`）**，填写 `ws://xa-voice:37900/ws`（Docker Compose 部署默认值；本地宿主机直接运行时填 `ws://127.0.0.1:37900/ws`）与全局唤醒词（如 `贾维斯`）并保存；
2. 在任意 Skill 的配置弹窗中可填写 **专属唤醒词**（例如给大模型 Skill 绑定 `豆包同学`）；
3. 在音箱设备卡片上将语音输入方案切换为 **「独立语音引擎 (PCM 上行)」** 即可生效。
