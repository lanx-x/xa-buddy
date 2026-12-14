FROM python:3.11-slim

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt

COPY download_models.py .
COPY xa_voice ./xa_voice

ENV XA_VOICE_HOST=0.0.0.0 \
    XA_VOICE_PORT=37900 \
    XA_VOICE_MODELS_DIR=/models \
    XA_VOICE_THREADS=2

VOLUME ["/models"]
EXPOSE 37900

CMD ["sh", "-c", "python3 download_models.py && python3 -m xa_voice.server"]
