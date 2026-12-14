"""OpenAI Whisper-compatible remote ASR client (stdlib only, zero extra deps).

Works with OpenAI (/v1/audio/transcriptions), Groq, SiliconFlow (FunAudioLLM/SenseVoiceSmall),
and self-hosted Faster-Whisper / Whisper.cpp / FunASR OpenAI-compatible servers.
"""

from __future__ import annotations

import io
import json
import logging
import urllib.error
import urllib.request
import uuid
import wave
from typing import Any, Sequence

try:
    import numpy as np  # type: ignore
except ImportError:  # pragma: no cover
    np = None  # type: ignore

logger = logging.getLogger("xa_voice.asr_remote")


def samples_to_wav_bytes(samples: Any, sample_rate: int = 16000) -> bytes:
    """Encodes mono float32 samples in [-1.0, 1.0] into a 16-bit PCM WAV byte buffer."""
    if np is not None:
        clipped = np.clip(np.asarray(samples, dtype=np.float32), -1.0, 1.0)
        pcm16 = (clipped * 32767.0).astype("<i2").tobytes()
    else:
        import struct

        pcm16 = b"".join(
            struct.pack("<h", max(-32768, min(32767, int(float(x) * 32767.0))))
            for x in samples
        )

    buf = io.BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(pcm16)
    return buf.getvalue()


def build_multipart_body(
    fields: Sequence[tuple[str, str]],
    file_field: tuple[str, str, str, bytes],
) -> tuple[bytes, str]:
    """Builds a `multipart/form-data` body and returns `(body_bytes, content_type_header)`."""
    boundary = f"----XaVoiceBoundary{uuid.uuid4().hex}"
    parts: list[bytes] = []
    for name, value in fields:
        parts.append(
            (
                f"--{boundary}\r\n"
                f'Content-Disposition: form-data; name="{name}"\r\n\r\n'
                f"{value}\r\n"
            ).encode("utf-8")
        )
    fname, filename, mime, payload = file_field
    parts.append(
        (
            f"--{boundary}\r\n"
            f'Content-Disposition: form-data; name="{fname}"; filename="{filename}"\r\n'
            f"Content-Type: {mime}\r\n\r\n"
        ).encode("utf-8")
        + payload
        + b"\r\n"
    )
    parts.append(f"--{boundary}--\r\n".encode("utf-8"))
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


def transcribe_remote_openai(
    samples: Any,
    url: str,
    api_key: str = "",
    model: str = "FunAudioLLM/SenseVoiceSmall",
    language: str = "zh",
    hotwords: Sequence[str] = (),
    timeout_sec: float = 12.0,
) -> str:
    """Uploads 16kHz mono WAV to an OpenAI-compatible `/audio/transcriptions` endpoint."""
    endpoint = url.strip()
    if not endpoint:
        raise ValueError("remote ASR URL is empty")
    if not endpoint.endswith("/transcriptions"):
        endpoint = endpoint.rstrip("/") + "/audio/transcriptions"

    wav_bytes = samples_to_wav_bytes(samples, sample_rate=16000)
    fields: list[tuple[str, str]] = [
        ("model", model.strip() or "whisper-1"),
        ("response_format", "json"),
    ]
    if language.strip() and language.strip().lower() != "auto":
        fields.append(("language", language.strip()))
    cleaned_hw = [w.strip() for w in hotwords if w.strip()]
    if cleaned_hw:
        prompt = "常用指令词：" + "、".join(cleaned_hw[:40])
        fields.append(("prompt", prompt))

    body, content_type = build_multipart_body(
        fields=fields,
        file_field=("file", "speech.wav", "audio/wav", wav_bytes),
    )

    req = urllib.request.Request(endpoint, data=body, method="POST")
    req.add_header("Content-Type", content_type)
    req.add_header("Accept", "application/json")
    if api_key.strip():
        req.add_header("Authorization", f"Bearer {api_key.strip()}")

    with urllib.request.urlopen(req, timeout=timeout_sec) as resp:
        raw = resp.read().decode("utf-8", errors="replace").strip()

    try:
        parsed = json.loads(raw)
        if isinstance(parsed, dict):
            return str(parsed.get("text", "")).strip()
    except json.JSONDecodeError:
        pass
    return raw
