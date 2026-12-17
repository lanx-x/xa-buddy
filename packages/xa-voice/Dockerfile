FROM ghcr.io/astral-sh/uv:python3.11-bookworm-slim AS voice-runtime

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY requirements.txt .
RUN uv pip install --system --no-cache -r requirements.txt

ENV XA_VOICE_HOST=0.0.0.0 \
    XA_VOICE_PORT=37900 \
    XA_VOICE_MODELS_DIR=/models \
    XA_VOICE_THREADS=2

VOLUME ["/models"]
EXPOSE 37900

CMD ["sh", "-c", "python3 download_models.py && exec python3 -m xa_voice.server"]

# Development mounts these files into voice-runtime. Release images bundle them.
FROM voice-runtime AS release
COPY download_models.py .
COPY xa_voice ./xa_voice
