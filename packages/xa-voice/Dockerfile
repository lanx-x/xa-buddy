FROM ghcr.io/astral-sh/uv:python3.11-bookworm-slim AS voice-runtime

ARG XA_VOICE_BUILD_FLAVOR=oss

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY requirements.txt .
RUN uv pip install --system --no-cache -r requirements.txt

ENV XA_VOICE_HOST=0.0.0.0 \
    XA_VOICE_HTTP_PORT=37900 \
    XA_VOICE_KWS_PORT=10400 \
    XA_VOICE_VAD_PORT=10700 \
    XA_VOICE_ASR_PORT=10300 \
    XA_VOICE_TTS_PORT=10200 \
    XA_VOICE_MODELS_DIR=/models \
    XA_VOICE_BUILTIN_DIR=/opt/xa-voice/builtin \
    XA_VOICE_BUILD_FLAVOR=${XA_VOICE_BUILD_FLAVOR} \
    XA_VOICE_THREADS=2

COPY catalog.json .
COPY download_models.py .
COPY xa_voice ./xa_voice

# Prebundle ONLY the Chinese KWS model in OSS flavor; commercial flavor prebundles nothing.
RUN python3 download_models.py --builtin-only --flavor "${XA_VOICE_BUILD_FLAVOR}" --builtin-dir /opt/xa-voice/builtin

VOLUME ["/models"]
EXPOSE 37900 10200 10300 10400 10700

# Zero-download, zero-model-load startup.
CMD ["python3", "-m", "xa_voice.server"]

FROM voice-runtime AS release
