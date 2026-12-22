# xa-buddy 语音服务：P0 协议验证、架构契约与性能基线

版本：v0.3 · 2026-12-22（完成 Round 2 架构评审修订，供 Round 3 终审签收）  
测试环境与复现元数据：
- **宿主机**：macOS Darwin 27.3.0 / Apple Silicon ARM64 (`arm64`)
- **容器运行时（所有内存 / CPU / 延迟基线实测环境）**：
  - 镜像：`xa-buddy-voice:dev-runtime` (`sha256:cf3d36be6054b35e591df2056c1aad178c281380415779ab4e2908bde02c7700`)
  - 系统与依赖：Debian Bookworm Slim（glibc），Linux `aarch64`，Python `3.11.14`，`sherpa-onnx 2.0.4`，`onnxruntime 1.32.0`，`wyoming 1.12.0`，CPU 推理 `num_threads=2`
- **环境受限与未验证项（显式声明，不写入产品承诺）**：
  1. 本机无 `x86_64` 主机与真实低配 ARM NAS，跨架构性能待目标硬件补测；
  2. 本机无真实联网小爱音箱，无法实测真实远场/音乐回放 KWS 召回率、ALSA `aplay` 真机采样率兼容、及 Cloud 模式音箱局域网拉取 HTTP 音频 URL；
  3. 离线正例仅 4 段、负例仅 28s，不足以宣称“每小时误唤醒次数（FA/h）”，待接入独立小时级负例语料补测；
  4. 本阶段契约测试验证的是 `wyoming==1.12.0` 线协议与参考 4 端口契约，P2 将同一套契约参数化运行在真实 `xa-voice` 适配器上。

---

## 1. Wyoming 传输层与服务契约（P1 / P2 / P3 冻结合同）

### 1.1 端口布局、环境变量与信任边界

为消除标准 Wyoming 中 VAD 无前置请求事件（直接发 `AudioStart`）导致的单端口路由歧义，`xa-voice` 采用**按能力独立端口**布局：

| 端口 | 环境变量 | 协议 | 服务标识 | 生态兼容性与职责 |
| ---: | --- | --- | --- | --- |
| `10400` | `XA_VOICE_KWS_PORT` | Wyoming TCP | `xa-voice-kws` | 遵循常见 openWakeWord 端口惯例；可直连 Home Assistant 等 Wyoming Wake 客户端 |
| `10700` | `XA_VOICE_VAD_PORT` | Wyoming TCP | `xa-voice-vad` | **`xa-voice` 专用扩展端口**（非 Home Assistant 标准端口，HA 无独立服务端 VAD 客户端）；专用 Silero VAD 端点 |
| `10300` | `XA_VOICE_ASR_PORT` | Wyoming TCP | `xa-voice-asr` | 遵循常见 Whisper 端口惯例；可直连 Home Assistant 等 Wyoming ASR 客户端 |
| `10200` | `XA_VOICE_TTS_PORT` | Wyoming TCP | `xa-voice-tts` | 遵循常见 Piper 端口惯例；可直连 Home Assistant 等 Wyoming TTS 客户端 |
| `37900` | `XA_VOICE_HTTP_PORT` | HTTP/1.1 | 管理 API | 专属管理接口（状态、模型生命周期、唤醒词、ASR 热词）；由 `xa-server` 携带 `Authorization: Bearer <XA_VOICE_TOKEN>` 鉴权代理 |

**部署与破坏性变更说明（按已确认决策：不做旧版兼容）**：
- `37900` 由旧版 WebSocket 变更为 HTTP 管理 API；旧版 `ws://xa-voice:37900/ws` 停用，遇到旧版配置时 `xa-server` 安全回落至原厂模式并提示重新配置。
- 安全边界：四个 Wyoming TCP 端口默认无认证、无 TLS，仅限 Docker 内部网络或受信任局域网绑定（`XA_VOICE_HOST` 生产模板默认内网暴露）；管理 API `37900` 通过 `XA_VOICE_TOKEN` 保护且不建议直接公网暴露。
- 镜像构建风味：`XA_VOICE_BUILD_FLAVOR=oss`（默认开源个人自部署，预置中文 KWS）vs `XA_VOICE_BUILD_FLAVOR=commercial`（不预置任何含非商用语料争议的模型）。
- 后续阶段需同步更新的仓库文件：
  - **P1**：`packages/xa-voice/Dockerfile`（移除启动 `download_models.py`、按风味预置 `/opt/xa-voice/builtin/`、`EXPOSE 37900 10200 10300 10400 10700`）、`packages/xa-voice/download_models.py`（改为显式 CLI 安装工具，移除 `hey_jarvis`/`alexa` 默认下载）
  - **P3**：`packages/xa-server/src/store.rs`（移除 `ws://xa-voice:37900/ws` 默认值，改为按能力分端口配置）
  - **P4**：`deploy/docker-compose.yml`、`docker-compose.dev.yml`、`packages/xa-voice/docker-compose.yml`、`packages/xa-web/src/App.tsx`、`packages/xa-web/src/demoMock.ts`、`packages/xa-voice/README.md`、`docs/PROTOCOL.md`

### 1.2 稳定 ID 规范与生命周期

- **模型 ID**：见 `packages/xa-voice/catalog.json`（`kws-wenetspeech-3.3m`、`kws-zh-en-3m`、`oww-base`、`vad-silero`、`asr-sensevoice-small`、`asr-zipformer-zh`、`tts-vits-zh-aishell3`、`tts-matcha-zh-baker`）。
- **文本唤醒词 ID（`text:<stable_id>`）生成与生命周期**：
  - 规范化：`normalized = " ".join(phrase.strip().split()).lower()`（拒绝空串）
  - ID：`f"text:{sha256(normalized.encode('utf-8')).hexdigest()[:12]}"`（重启稳定、跨语言无冲突）
  - 编辑语义：修改词条文本将生成新 ID 并由管理层明确提示引用变更，不静默复用旧 ID；`WakeModel.phrase` 保存展示原文，客户端解析回退顺序为 `phrase -> description -> name`。
- **上传专词 ID**：`oww:<sanitized_slug>`（校验仅允许 `[a-z0-9_-]`，冲突返回 HTTP 409）。
- **ASR / TTS ID**：`AsrModel.name`、`TtsVoice.name` 直接复用模型 ID；多说话人通过 `TtsVoiceSpeaker.name`（如 `"0"`..`"173"`）指定，越界返回 `Error(code="unknown_speaker")`。

### 1.3 线协议帧边界、时间戳与预缓冲回放公式

1. **线协议帧上限与畸形帧处理**：
   - `wyoming==1.12.0` 线帧由首行 UTF-8 JSON 头（含 `type`、`version`、`data_length`、可选 `payload_length`）+ 可选 `data_length` 字节 JSON + 可选 `payload_length` 字节二进制负载组成。
   - 硬性边界：首行头 `≤ 64 KiB`、`data_length ≤ 256 KiB`、`payload_length ≤ 1 MiB`。
   - 遇到畸形 JSON、缺少 `type`、截断数据/负载或超长帧时：**立即关闭当前 TCP 连接且不发送 `Error` 事件**，并释放该连接状态（注：`wyoming.event.async_read_event` 对畸形 JSON 返回 `None` 而非抛异常，P2 须采用有界读取器显式覆盖 `KeyError` 与超长帧）。
   - 已知事件中的额外未知 JSON 字段及 `SelectProgram` / 未知事件类型：在所有 4 个端口上均**安全忽略**，不得破坏活跃音频流状态。
2. **绝对时间戳与 `null` 语义（Rust/Python 对齐）**：
   - `wyoming==1.12.0` 中 `AudioStart`/`AudioChunk`/`AudioStop`/`VoiceStarted`/`VoiceStopped`/`Detection` 的 `timestamp` 均可序列化为 `null`；Rust 客户端必须使用 `Option<i64>` 反序列化。
   - **绝对时间原点**：全部事件时间戳单位均为 **毫秒（ms）**，`origin_ms = AudioStart.timestamp.unwrap_or(0)`；`AudioChunk.timestamp` 存在时以之为当前块起点，缺失时按累计样本数 `cursor_ms` 推进；`AudioStop.timestamp` 存在时优先于 `cursor_ms` 作为流终止时间戳；`Detection.timestamp` 与 `VoiceStarted`/`VoiceStopped.timestamp` 均为该流绝对毫秒时间。
   - **输入音频格式**：KWS / VAD / ASR 三个音频接收端口统一要求 `16000 Hz / S16_LE (width=2) / 1ch`，不匹配返回 `Error(code="invalid_audio_format")`。
3. **KWS 流式检测、冷却与 `xa-server` 零重叠/零缺口预缓冲回放算法**：
   - KWS 在 `AudioChunk` 到达期间命中即刻返回 `Detection`；同一词 `800 ms` 冷却去重（按词独立计数）；仅在流结束收到 `AudioStop` 且本次流从未命中时发送 `NotDetected`。
   - `xa-server` 命中首个有效 `Detection` 后立即将设备会话切换至 `VAD + ASR` 阶段（暂停向 KWS 推流直至会话回到空闲），并兼容第三方 KWS 在 `AudioStop` 后主动断连（按需重连重发 `Detect`）。
   - **预缓冲公式**（规范输入 `16 kHz / S16_LE / 1ch` = `32 bytes/ms`）：
     - 环形缓冲容量 `2000 ms`（`64,000 bytes`），覆盖区间 `[buf_start_ms, buf_end_ms)`，其中 `buf_start_ms = buf_end_ms - len(buf) // 32`。
     - 命中 `Detection(timestamp = hit_ms)` 时：
       - 若 `hit_ms` 非空且 `buf_start_ms <= hit_ms <= buf_end_ms`：`replay_start_ms = max(buf_start_ms, hit_ms - 300)`；
       - 若 `hit_ms` 为 `None` 或越界：`replay_start_ms = max(buf_start_ms, buf_end_ms - 800)`；
     - 回放切片：`buf[(replay_start_ms - buf_start_ms) * 32 :]`，随后实时音频严格从 `buf_end_ms` 接续送入 VAD/ASR，数学保证**零重复、零缺口**。
4. **VAD / ASR / TTS 细则**：
   - **VAD 不可经 `Info` 发现**：`Info` 无 `vad` 域，独立 VAD 强绑定 `xa-voice` `10700` 端口；`AudioStop` 时若仍处于说话态必须冲刷尾段 `VoiceStopped`；纯静音流不发任何事件。
   - **ASR**：`AsrProgram.requires_external_vad` 缺省按 `True` 处理；空静音输入返回正常空结果 `Transcript(text="")`（非错误）；`transcript_names` 优先级高于 `transcript_terms`；`vad_sensitivity` 在独立 VAD 模式下由 `xa-voice` 忽略或透传至第三方自断句 ASR。
   - **TTS**：`xa-voice` 声明 `supports_synthesize_streaming=False`（表示流式文本输入），单次 `Synthesize` 按 `[。！？；!?;\n]` 及单句上限 `60` 字分句，输出**单 `AudioStart` + 多分句 `AudioChunk` + 单 `AudioStop`**；`xa-voice` 统一将输出重采样至 `{16000, 24000}` Hz S16_LE 单声道（`tts-vits-zh-aishell3` → `16000 Hz`，`tts-matcha-zh-baker` → `24000 Hz`）；非标准语速扩展 `Synthesize.context={"speed": float}` 经合法性校验并夹紧到 `[0.5, 2.0]`（非法/NaN/非正值回退 `1.0`），对第三方通用 Wyoming TTS 不发送该扩展字段；客户端断连即取消后续分句且不补发 `AudioStop`。

### 1.4 规范 `Error` 错误码表（冻结）

| `code` | 适用端口 | 触发条件 | 出错后连接是否保持可用 | 流/请求状态 |
| --- | --- | --- | :---: | --- |
| `unknown_wake_word` | KWS | `Detect.names` 含未配置词 ID | ✅ | 保留旧配置，不启流 |
| `invalid_audio_format` | KWS / VAD / ASR | `AudioStart` 非 `16kHz / width=2 / 1ch` | ✅ | 拒绝该次流 |
| `unknown_model` | ASR | `Transcribe.name` 不在清单中 | ✅ | 拒绝该次请求 |
| `model_not_installed` | KWS / VAD / ASR / TTS | 所选模型磁盘未安装 | ✅ | 拒绝该次请求 |
| `model_load_failed` | KWS / VAD / ASR / TTS | 模型初始化/推理加载失败 | ✅ | 拒绝该次请求 |
| `unknown_voice` | TTS | `SynthesizeVoice.name` 不存在 | ✅ | 拒绝该次请求 |
| `unknown_speaker` | TTS | `SynthesizeVoice.speaker` 越界/无效 | ✅ | 拒绝该次请求 |
| `empty_text` | TTS | `Synthesize.text` 为空或纯空白 | ✅ | 拒绝该次请求 |
| `busy` | TTS | 同一连接上一次合成未结束又收到新请求 | ✅ | 拒绝新请求，不中断旧流 |

### 1.5 P0 契约测试与黄金夹具

- 契约测试：`packages/xa-voice/tests/test_p0_wyoming_contract.py`
- 确定性音频夹具：`packages/xa-voice/tests/fixtures/two_bursts_16k.wav`（16kHz S16_LE 单声道双语音段）
- 真实线协议黄金夹具：`packages/xa-voice/tests/fixtures/wyoming_golden_frames.json`（26 帧 `wyoming==1.12.0` 实测线头+数据+`payload_length` 夹具，供 P3 Rust 客户端互操作测试使用）
- 模型清单与许可门禁：`packages/xa-voice/catalog.json`
- CI 已更新 `.github/workflows/ci.yml`（安装 `wyoming==1.12.0`）；本地复现：
  `uv run --python 3.11 --with "wyoming==1.12.0" python3 -m unittest packages/xa-voice/tests/test_p0_wyoming_contract.py -v`

---

## 2. 性能基线与内存回收实测（Linux `aarch64` 容器）

### 2.1 改造前镜像与模型精确磁盘占用

| 项目 | 改造前体积 | 精简落盘（十进制 / MiB） | 备注 |
| --- | ---: | ---: | --- |
| `ghcr.io/lanx-x/xa-buddy-voice:latest` | `505 MB`（压缩 `119 MB`） | — | 旧版启动 `CMD` 强制下载 `~1.52 GB` |
| `xa-buddy-voice:dev-runtime` | `538 MB`（压缩 `131 MB`） | — | `sha256:cf3d36be6054...` |
| `kws-wenetspeech-3.3m` | `36 MB` | `5.02 MB` / `4.79 MiB` | 仅 epoch-12 INT8 + `tokens.txt` |
| `vad-silero` | `0.64 MB` | `0.64 MB` / `0.61 MiB` | 单文件 `silero_vad.onnx` |
| `oww-base`（仅特征模型） | `4.3 MB`（含专词） | `2.41 MB` / `2.30 MiB` | 移除默认非商用专词分类器 |
| `asr-sensevoice-small` | `1.1 GB` | `239.55 MB` / `228.5 MiB` | 仅 `model.int8.onnx` + `tokens.txt` + `LICENSE` |
| `asr-zipformer-zh` | `383 MB` | `116.15 MB` / `110.8 MiB` | INT8 + `tokens`/`lexicon`/`words` |

### 2.2 独立进程内存（`VmRSS`）、加载耗时与 CPU 实测

以下每行均为**独立新建容器进程**实测（`num_threads=2`）：

| 独立测试场景 | 加载耗时 | 独立进程 `VmRSS`（峰值） | 推理墙钟延迟 / RTF | CPU 占用（单核等效） |
| --- | ---: | ---: | ---: | ---: |
| 空服务进程（`asyncio` + HTTP + JSON，未导入推理库） | — | **26.0 MB** | — | 空闲 < 0.5% |
| 仅 KWS `wenetspeech-3.3m` INT8（80ms 流式块） | 248.1 ms | **74.2 MB**（trim 后稳态 `59.4–61.2 MB`） | RTF `0.0083` | **3.4%** |
| 仅 Silero VAD（32ms 块） | 10.5 ms | **54.4 MB** | RTF `0.0022` | **1.3%** |
| **组合实测：KWS + Silero VAD 同进程并行** | — | **84.5 MB** | RTF `0.0108` | **4.1%** |
| 仅 SenseVoice Small INT8（5.59s 中文音频） | 503.3 ms | **328.5 MB** | 95.8 ms / RTF `0.0171` | 190 ms CPU（2 线程） |
| 仅 Zipformer-zh INT8（5.59s 中文音频） | 305.0 ms | **166.0 MB** | 67.0 ms / RTF `0.0120` | 160 ms CPU（2 线程） |
| 仅 VITS AISHELL-3（`rule_fsts`，非 `rule.far`） | 241.6 ms | **151.9 MB** | 短句 81.4 ms / RTF `0.0300` | 待补测并发 |
| 仅 VITS AISHELL-3（含 `rule.far`，对比项） | — | **342.8 MB**（+190.9 MB） | — | 不采用 `rule.far` |
| 仅 Matcha zh-baker + Vocos 22kHz（3 句切分） | 605.1 ms | **271.2 MB** | **首句 86.8 ms** / 整段 367.5 ms (8.17s) | 待补测并发 |

### 2.3 10 轮加载/卸载 `malloc_trim(0)` 内存回收实测

KWS 常驻稳态 `61.2 MB` 下连续执行 10 轮 SenseVoice 加载 → `del` + `gc.collect()` + `libc.malloc_trim(0)`：
- 加载峰值：`[523.2, 395.4, 372.4, 397.0, 422.2, 383.9, 408.2, 384.9, 405.8, 412.3] MB`
- 卸载后 `VmRSS`：**`[59.4, 59.4, 59.4, 59.4, 59.4, 59.5, 59.4, 59.5, 59.4, 59.4] MB`**（零漂移）

前提与边界：`malloc_trim(0)` 仅在 **glibc**（Debian Bookworm）生效，musl/Alpine 自动降级告警；须在后台卸载线程安全边界调用，禁止阻塞 asyncio 循环。保留“目标硬件若 RSS 不收敛则切换独立 Python 推理子进程”的条件回退路径。全本地 KWS+VAD+SenseVoice+VITS 无空闲卸载时稳态 RSS **估算 `550–700 MB`**（建议宿主可用 RAM `≥ 1 GB`；仅 KWS+VAD 建议 `≥ 256 MB`）。

---

## 3. 中文 KWS、VAD 与许可门禁

- **KWS 小样本对比**（`wenetspeech-3.3m` vs `zh-en-3m` chunk-16 / chunk-8）：三者在 `3..6.wav` 中文正例与连说均为 `4/4`、+10dB 噪声 `3/4`、28s 负例 `0` 次；`zh-en-3m` 额外支持英文 `2/2`（依赖 `en.phone`）。28s 负例不可外推 FA/h，须在发布前用小时级语料补测。
- **Silero VAD 实测**：在 `zh.wav`/`3.wav`/`4.wav` 注入 `1.0s`/`1.5s` 静音，处理耗时 `15–23 ms`，P2 默认 `min_silence_duration = 0.8s` + `xa-server` `300 ms` 前导缓冲。
- **模型许可与来源门禁**：完整逐模型元数据（`source_url`、`version`、`sha256`、`license`、`commercial_use`、`redistribution`、`notice`）已固化在 [`packages/xa-voice/catalog.json`](../packages/xa-voice/catalog.json)。运行时 Python 依赖许可：`wyoming` (MIT)、`sherpa-onnx` (Apache-2.0)、`onnxruntime` (MIT)、`pypinyin` (MIT)、`numpy` (BSD-3-Clause)。

---

## 4. ASR 断句强约束与双模式 TTS 播放链路核查

1. **强约束（P3 强制实施）**：`asr.provider == "openai"` 或 `asr.provider == "wyoming" && requires_external_vad == true` 且（`vad.provider != "xa_voice"` 或 `vad_endpoint` 为空）时，拒绝保存并阻断启动。
2. **Agent 模式 TTS**：走 `AgentBackend::open_pcm_stream` → `aplay`；`xa-voice` 统一输出 `{16000, 24000}` Hz S16_LE 单声道（`xa-agent::validate_pcm_params` 数值范围允许 `8000..=192000`，`AudioProxy::Source::PcmStream` 白名单为 `{8000, 12000, 16000, 24000, 48000}`，选择 `{16000, 24000}` 落入两者交集，真机 ALSA 采样率待真机验证）；OpenAI TTS 优先请求 `response_format=pcm`（24kHz），不支持时回退至 `AudioProxy` URL (`play_url`)，不依赖未实现的 Rust MP3 解码器。
3. **Cloud 模式 TTS 与 `AudioProxy` 核查**：
   - `speaker/mod.rs` 当前在 `DialogAudio` 路径持有 `PreparedClip::Url(url, _lease)` 并在 `PlayUrl` 路径将 `Lease` 移交给 `PlaybackCoordinator::start_clip`；但 Cloud `play_url` 经 MiNA 异步下发，命令 ACK 返回早于音箱实际拉取音频，因此 P3 为 Cloud 第三方 TTS 生成的 `Source::Bytes` 路由须绑定**音频估算时长 + 缓冲宽限期**的生命周期（而非仅绑定 HTTP 下发耗时）。
   - `AudioProxy` 当前 `TTL = 310s` 仅在后续 `register()`/`serve()` 时惰性清理，闲置时最多可滞留 256 份内存音频字节；P3 须新增定时过期清扫任务，并对 `Source::Bytes` 校验 `content_type` 必须以 `audio/` 开头（Wyoming PCM 封装 `audio/wav`，OpenAI TTS 请求 `audio/mpeg` 或 `audio/wav`）。
   - `cloud.rs:468` 已统一转义 MiNA `remote/ubus` `&` → `\u0026`，P3 须新增 `play_url` 含 query string 的 Rust 单元测试。

---

## 5. 验收阈值与验证状态追踪

| 维度 | 指标 | 验收阈值 | 当前状态 |
| --- | --- | --- | --- |
| 空载轻量化 | `xa-voice` 空卷断网启动 `VmRSS` / 已加载模型 | `≤ 60 MB` / `0` 个模型 | 实测（ARM64 容器空服务 `26.0 MB`）；P1 落地后复测真实服务 |
| 探测零副作用 | 连续 10 次 `Describe` + `/api/status` | `0` 模型加载，RSS 波动 `≤ 5 MB` | P0 为参考计数器测试；P1/P2 落地后用真实进程 RSS 复测 |
| 低配 NAS 场景 | 同进程 KWS + VAD `VmRSS` / CPU | `≤ 140 MB` / 单核 CPU `≤ 15%` | **实测（ARM64 容器 `84.5 MB` / `4.1%` CPU）** |
| 内存回收 | 卸载 SenseVoice 后 `VmRSS`（glibc `malloc_trim`） | 回落至 KWS 稳态 `+15 MB` 内，10 轮零漂移 | **实测（ARM64 容器 10 轮稳定 `59.4–59.5 MB`）** |
| 全本地稳态预算 | KWS + VAD + SenseVoice + VITS 常驻 `VmRSS` | `≤ 700 MB`（建议宿主可用 RAM `≥ 1 GB`） | 估算（独立进程值叠加），P2 联调实测 |
| TTS 首句延迟 | CPU 分句合成首句耗时 | `≤ 500 ms` | **实测（ARM64 容器 Matcha `86.8 ms` / VITS `81.4 ms`）** |
| 协议契约与并发 | 4 端口线协议、错误码、畸形帧、取消、预缓冲 | 100% 契约单测通过 | **实测（`test_p0_wyoming_contract.py` 全部通过）** |
| 强约束门禁 | 文件式 ASR 缺失 `xa-voice` VAD 或空地址 | 100% 拒绝保存并阻断启动 | P0 纯函数已测；P3 在 `xa-server` 强制执行并单测 |
| 目标硬件门禁 | x86_64 实测、真机远场/音乐 KWS 与小时级 FA/h、真机 Agent/Cloud 播放 | 发布前补齐实测记录，未测项不写入产品承诺 | **待目标硬件补测（环境受限）** |
