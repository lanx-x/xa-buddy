# xa-voice

`xa-voice` 是面向 `xa-buddy`（及标准 Wyoming 客户端）的轻量级本地语音引擎，默认 **0 模型加载启动**，所有模型均通过 HTTP 管理接口按需下载、按需加载、手动或切换模型时释放内存。

> **破坏性变更说明**：本版本不再兼容旧版 `ws://xa-voice:37900/ws` WebSocket 协议及旧版平铺 `/models/{kws,vad,asr,oww}` 目录。旧版 `voice_engine.json` 在 `xa-server` 启动时会自动安全回落到原厂模式并提示重新配置。

## 端口布局

| 端口 | 环境变量 | 协议 | 用途 |
| ---: | --- | --- | --- |
| `10400` | `XA_VOICE_KWS_PORT` | Wyoming TCP | 唤醒词检测（Sherpa-ONNX KWS / openWakeWord） |
| `10700` | `XA_VOICE_VAD_PORT` | Wyoming TCP | 专用 Silero VAD 端点检测（`xa-voice` 扩展端口） |
| `10300` | `XA_VOICE_ASR_PORT` | Wyoming TCP | 离线语音识别（SenseVoice Small / Zipformer-zh 热词） |
| `10200` | `XA_VOICE_TTS_PORT` | Wyoming TCP | 离线分句流式语音合成（VITS AISHELL-3 / Matcha） |
| `37900` | `XA_VOICE_HTTP_PORT` | HTTP/1.1 | 专属资源与模型管理 API（可选 `XA_VOICE_TOKEN` Bearer 鉴权） |

> 安全提示：四个 Wyoming TCP 端口默认无加密、无认证，仅推荐部署在 Docker 内网或受信任局域网内。

## 轻量化与目录规范

- **唯一预置模型**：`XA_VOICE_BUILD_FLAVOR=oss`（默认）仅预置精简 INT8 中文唤醒模型（`kws-wenetspeech-3.3m`）至只读目录 `/opt/xa-voice/builtin/`；`commercial` 风味不预置任何模型。
- **持久化挂载卷 `/models`**：由 `xa-voice` 内部 HTTP 管理接口托管（下载、更新、回退、删除与离线包/专词上传），结构如下：

```text
/opt/xa-voice/builtin/                  # 镜像只读预置目录
└── kws/<model_id>/<version>/

/models/                                # Docker 持久卷
├── manifest.json                       # 模型索引、source 来源与当前/上一版本指针
├── config.json                         # 自定义文本唤醒词、ASR 热词、加载策略
├── managed/<kind>/<model_id>/<version>/
├── custom/oww/<slug>.onnx
└── .staging/
```

## 运行测试

```bash
cd packages/xa-voice
uv run --python 3.11 --with pytest --with websockets --with numpy --with "wyoming==1.12.0" python3 -m pytest -v
```
