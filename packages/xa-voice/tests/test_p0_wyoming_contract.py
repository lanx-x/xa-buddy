"""P0 Wyoming wire-framing & 4-port service-contract reference tests.

Scope note:
This P0 suite exercises true `wyoming==1.12.0` wire framing and the frozen 4-port
capability contract (10400 KWS, 10700 VAD, 10300 ASR, 10200 TTS) over TCP loopback
using in-process reference servers, plus pure-function specifications for pre-buffer
replay, wake ID normalization, speed validation, sentence splitting, and VAD+ASR
gating. P2 runs the same contract against the real `xa-voice` Wyoming adapters.

Run with:
    uv run --python 3.11 --with "wyoming==1.12.0" python3 -m unittest \
        packages/xa-voice/tests/test_p0_wyoming_contract.py -v
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import math
import re
import struct
import unittest
import wave
from pathlib import Path
from typing import Any

from wyoming.asr import (
    Transcribe,
    Transcript,
    TranscriptChunk,
    TranscriptStart,
    TranscriptStop,
    VadSensitivity,
)
from wyoming.audio import AudioChunk, AudioStart, AudioStop
from wyoming.client import AsyncTcpClient
from wyoming.error import Error
from wyoming.event import Event, async_read_event, async_write_event
from wyoming.info import (
    AsrModel,
    AsrProgram,
    Attribution,
    Describe,
    Info,
    SelectProgram,
    TtsProgram,
    TtsVoice,
    TtsVoiceSpeaker,
    WakeModel,
    WakeProgram,
)
from wyoming.tts import Synthesize, SynthesizeVoice
from wyoming.vad import VoiceStarted, VoiceStopped
from wyoming.wake import Detect, Detection, NotDetected

FIXTURE_DIR = Path(__file__).resolve().parent / "fixtures"
TWO_BURSTS_WAV = FIXTURE_DIR / "two_bursts_16k.wav"
GOLDEN_FRAMES_JSON = FIXTURE_DIR / "wyoming_golden_frames.json"
CATALOG_JSON = Path(__file__).resolve().parent.parent / "catalog.json"

IO_TIMEOUT = 3.0
MAX_HEADER_LINE_BYTES = 64 * 1024
MAX_DATA_BYTES = 256 * 1024
MAX_PAYLOAD_BYTES = 1024 * 1024
CANONICAL_INPUT_FORMAT = (16000, 2, 1)  # 16 kHz, S16_LE, mono
CANONICAL_TTS_RATES = (16000, 24000)
BYTES_PER_MS_16K_MONO = 32  # 16000 * 2 / 1000

CANONICAL_ERROR_CODES = frozenset(
    {
        "unknown_wake_word",
        "invalid_audio_format",
        "unknown_model",
        "model_not_installed",
        "model_load_failed",
        "unknown_voice",
        "unknown_speaker",
        "empty_text",
        "busy",
    }
)


def load_fixture_pcm16() -> tuple[int, bytes]:
    """Loads committed deterministic 16kHz mono S16_LE WAV fixture (no silent fallback)."""
    if not TWO_BURSTS_WAV.is_file():
        raise FileNotFoundError(f"missing committed fixture: {TWO_BURSTS_WAV}")
    with wave.open(str(TWO_BURSTS_WAV), "rb") as wf:
        assert wf.getnchannels() == 1
        assert wf.getsampwidth() == 2
        return wf.getframerate(), wf.readframes(wf.getnframes())


def _chunk_rms(pcm: bytes) -> float:
    count = len(pcm) // 2
    if count <= 0:
        return 0.0
    samples = struct.unpack(f"<{count}h", pcm[: count * 2])
    return (sum(s * s for s in samples) / count) ** 0.5


# ---------------------------------------------------------------------------
# Frozen pure-function contract specifications (shared with P1/P2/P3)
# ---------------------------------------------------------------------------


def make_text_wake_id(phrase: str) -> str:
    """Deterministic stable ID for custom text wake words: `text:<sha256[:12]>`."""
    normalized = " ".join(phrase.strip().split()).lower()
    if not normalized:
        raise ValueError("wake phrase must not be empty")
    digest = hashlib.sha256(normalized.encode("utf-8")).hexdigest()[:12]
    return f"text:{digest}"


def display_wake_label(model: WakeModel) -> str:
    """Client fallback order for WakeModel display label: phrase -> description -> name."""
    for cand in (model.phrase, model.description, model.name):
        if cand and cand.strip():
            return cand.strip()
    return ""


def normalize_tts_speed(raw_speed: Any) -> float:
    """Validates and clamps optional TTS speed extension to [0.5, 2.0]; invalid -> 1.0."""
    if raw_speed is None or isinstance(raw_speed, bool):
        return 1.0
    try:
        val = float(raw_speed)
    except (TypeError, ValueError):
        return 1.0
    if not math.isfinite(val) or val <= 0.0:
        return 1.0
    return max(0.5, min(2.0, val))


_SENTENCE_SPLIT_RE = re.compile(r"(?<=[。！？；!?;.\n])")


def split_tts_sentences(text: str, max_chars: int = 60) -> list[str]:
    """Splits text on sentence punctuation and enforces max_chars per chunk."""
    cleaned = text.strip()
    if not cleaned:
        return []
    out: list[str] = []
    for raw_part in _SENTENCE_SPLIT_RE.split(cleaned):
        part = raw_part.strip()
        if not part:
            continue
        while len(part) > max_chars:
            out.append(part[:max_chars])
            part = part[max_chars:].strip()
        if part:
            out.append(part)
    return out


def resolve_wake_detection_name(
    requested_names: list[str],
    detected_name: str | None,
) -> tuple[str | None, str | None]:
    """Routing policy for `Detection.name` on xa-server."""
    if detected_name:
        if requested_names and detected_name not in requested_names:
            return None, "unknown_wake_name"
        return detected_name, None
    if len(requested_names) == 1:
        return requested_names[0], None
    return None, "missing_name_in_multi_word_mode"


def validate_vad_asr_combination(
    *,
    asr_provider: str,
    asr_requires_external_vad: bool,
    vad_provider: str,
    vad_endpoint: str = "",
) -> tuple[bool, str | None]:
    """Enforces P0/P3 hard rule: file-style ASR requires enabled & configured xa-voice VAD."""
    if asr_provider == "openai" or asr_requires_external_vad:
        if vad_provider != "xa_voice":
            return False, "当前所选 ASR 需要独立的 xa-voice VAD 断句，请启用 xa-voice VAD"
        if not vad_endpoint.strip():
            return False, "已启用 xa-voice VAD，但未配置有效的 VAD 服务地址"
    return True, None


class PcmPreBuffer:
    """2000ms circular PCM pre-buffer (16kHz mono S16_LE) with exact zero-gap replay cutover."""

    def __init__(self, capacity_ms: int = 2000, origin_ms: int = 0) -> None:
        self.capacity_bytes = capacity_ms * BYTES_PER_MS_16K_MONO
        self._buf = bytearray()
        self._end_ms = origin_ms

    @property
    def buf_end_ms(self) -> int:
        return self._end_ms

    @property
    def buf_start_ms(self) -> int:
        return self._end_ms - (len(self._buf) // BYTES_PER_MS_16K_MONO)

    def push(self, pcm: bytes) -> None:
        if not pcm:
            return
        self._buf.extend(pcm)
        self._end_ms += len(pcm) // BYTES_PER_MS_16K_MONO
        if len(self._buf) > self.capacity_bytes:
            overflow = len(self._buf) - self.capacity_bytes
            del self._buf[:overflow]

    def slice_for_replay(
        self,
        detection_timestamp_ms: int | None,
        *,
        preroll_ms: int = 300,
        fallback_ms: int = 800,
    ) -> tuple[bytes, int, int]:
        """Returns `(pcm_slice, slice_start_ms, cutover_end_ms)`.

        Live forwarding resumes strictly at `cutover_end_ms == buf_end_ms`, guaranteeing
        zero overlap and zero gap between replayed ring bytes and subsequent live frames.
        """
        if not self._buf:
            return b"", self._end_ms, self._end_ms
        b_start = self.buf_start_ms
        b_end = self.buf_end_ms
        if detection_timestamp_ms is not None and b_start <= detection_timestamp_ms <= b_end:
            replay_start_ms = max(b_start, detection_timestamp_ms - preroll_ms)
        else:
            replay_start_ms = max(b_start, b_end - fallback_ms)
        byte_offset = (replay_start_ms - b_start) * BYTES_PER_MS_16K_MONO
        return bytes(self._buf[byte_offset:]), replay_start_ms, b_end


# ---------------------------------------------------------------------------
# Strict bounded Wyoming frame reader (closes on malformed/oversized frames)
# ---------------------------------------------------------------------------


async def read_bounded_wyoming_event(reader: asyncio.StreamReader) -> Event | None:
    """Reads one Wyoming event enforcing strict framing bounds.

    Returns `None` on EOF, malformed JSON, missing `type`, truncated payload, or
    oversized header/data/payload so the server cleanly closes the socket.
    """
    try:
        header_raw = await reader.readline()
    except (ValueError, asyncio.LimitOverrunError):
        return None
    if not header_raw or len(header_raw) > MAX_HEADER_LINE_BYTES:
        return None
    if not header_raw.endswith(b"\n"):
        return None
    try:
        header = json.loads(header_raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if not isinstance(header, dict) or not isinstance(header.get("type"), str) or not header["type"]:
        return None

    data_len = header.get("data_length", 0)
    payload_len = header.get("payload_length", 0)
    if (
        not isinstance(data_len, int)
        or not isinstance(payload_len, int)
        or data_len < 0
        or payload_len < 0
        or data_len > MAX_DATA_BYTES
        or payload_len > MAX_PAYLOAD_BYTES
    ):
        return None

    data: dict[str, Any] = dict(header.get("data") or {})
    if data_len > 0:
        try:
            data_raw = await reader.readexactly(data_len)
            extra = json.loads(data_raw.decode("utf-8"))
        except (asyncio.IncompleteReadError, UnicodeDecodeError, json.JSONDecodeError):
            return None
        if not isinstance(extra, dict):
            return None
        data.update(extra)

    payload: bytes | None = None
    if payload_len > 0:
        try:
            payload = await reader.readexactly(payload_len)
        except asyncio.IncompleteReadError:
            return None

    return Event(type=header["type"], data=data, payload=payload)


# ---------------------------------------------------------------------------
# Dedicated-port reference servers (10400 KWS / 10700 VAD / 10300 ASR / 10200 TTS)
# ---------------------------------------------------------------------------


class _BaseRefServer:
    def __init__(self) -> None:
        self._server: asyncio.AbstractServer | None = None
        self.port: int = 0
        self.active_connections = 0
        self.cleaned_up = asyncio.Event()
        self.cleaned_up.set()
        self._conn_counter = 0

    async def start(self) -> None:
        self._server = await asyncio.start_server(self._on_connect, "127.0.0.1", 0)
        self.port = self._server.sockets[0].getsockname()[1]

    async def stop(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
            self._server = None

    async def _on_connect(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        self._conn_counter += 1
        conn_id = self._conn_counter
        self.active_connections += 1
        self.cleaned_up.clear()
        try:
            await self._serve_connection(conn_id, reader, writer)
        finally:
            try:
                writer.close()
                await writer.wait_closed()
            except Exception:
                pass
            self.active_connections -= 1
            if self.active_connections == 0:
                self.cleaned_up.set()

    async def _serve_connection(
        self, conn_id: int, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        raise NotImplementedError


class _RefKwsServer(_BaseRefServer):
    def __init__(
        self,
        *,
        omit_timestamp: bool = False,
        omit_name: bool = False,
        close_after_stop: bool = False,
        installed: bool = True,
    ) -> None:
        super().__init__()
        self.omit_timestamp = omit_timestamp
        self.omit_name = omit_name
        self.close_after_stop = close_after_stop
        self.installed = installed
        self.available_ids = ["text:nihao_xiaozhi", "text:jiaweisi"]
        self.describe_count = 0
        self.model_load_count = 0
        self.active_streams: dict[int, int] = {}

    async def _serve_connection(
        self, conn_id: int, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        requested: list[str] = []
        in_stream = False
        origin_ms = 0
        cursor_ms = 0
        detected_in_stream = False
        last_hit_by_word: dict[str, int] = {}
        self.active_streams[conn_id] = 0
        try:
            while True:
                event = await read_bounded_wyoming_event(reader)
                if event is None:
                    break
                if Describe.is_type(event.type):
                    self.describe_count += 1
                    attr = Attribution(name="xa-voice", url="https://github.com/lanx-x/xa-buddy")
                    info = Info(
                        wake=[
                            WakeProgram(
                                name="xa-voice-kws",
                                description="Sherpa-ONNX Chinese KWS",
                                attribution=attr,
                                installed=self.installed,
                                version="1.0.0",
                                models=[
                                    WakeModel(
                                        name="text:nihao_xiaozhi",
                                        description="你好小智",
                                        phrase="你好小智",
                                        attribution=attr,
                                        installed=self.installed,
                                        version="2024-01-01",
                                        languages=["zh"],
                                    ),
                                    WakeModel(
                                        name="text:jiaweisi",
                                        description="贾维斯",
                                        phrase="贾维斯",
                                        attribution=attr,
                                        installed=self.installed,
                                        version="2024-01-01",
                                        languages=["zh"],
                                    ),
                                ],
                            )
                        ]
                    )
                    await async_write_event(info.event(), writer)
                elif SelectProgram.is_type(event.type):
                    continue
                elif Detect.is_type(event.type):
                    det = Detect.from_event(event)
                    if not self.installed:
                        await async_write_event(
                            Error(text="KWS model not installed", code="model_not_installed").event(),
                            writer,
                        )
                        continue
                    if det.names is None:
                        requested = list(self.available_ids)
                    else:
                        unknown = [n for n in det.names if n not in self.available_ids]
                        if unknown:
                            await async_write_event(
                                Error(text=f"unknown wake word: {unknown[0]}", code="unknown_wake_word").event(),
                                writer,
                            )
                            continue
                        requested = list(det.names)
                elif AudioStart.is_type(event.type):
                    if not self.installed:
                        await async_write_event(
                            Error(text="KWS model not installed", code="model_not_installed").event(),
                            writer,
                        )
                        continue
                    start = AudioStart.from_event(event)
                    if (start.rate, start.width, start.channels) != CANONICAL_INPUT_FORMAT:
                        await async_write_event(
                            Error(text="requires 16kHz mono S16_LE", code="invalid_audio_format").event(),
                            writer,
                        )
                        continue
                    self.model_load_count = max(1, self.model_load_count)
                    in_stream = True
                    origin_ms = start.timestamp if start.timestamp is not None else 0
                    cursor_ms = origin_ms
                    detected_in_stream = False
                    last_hit_by_word.clear()
                    self.active_streams[conn_id] = 1
                elif AudioChunk.is_type(event.type):
                    if not in_stream:
                        continue
                    chunk = AudioChunk.from_event(event)
                    dur_ms = int((len(chunk.audio) // (chunk.width * chunk.channels)) * 1000 // chunk.rate)
                    chunk_start_ms = chunk.timestamp if chunk.timestamp is not None else cursor_ms
                    chunk_end_ms = chunk_start_ms + dur_ms
                    cursor_ms = chunk_end_ms
                    target = requested[0] if requested else self.available_ids[0]
                    prev_hit = last_hit_by_word.get(target, -10_000)
                    if _chunk_rms(chunk.audio) > 2000.0 and (chunk_end_ms - prev_hit) >= 800:
                        hit_name = None if self.omit_name else target
                        hit_ts = None if self.omit_timestamp else chunk_end_ms
                        detected_in_stream = True
                        last_hit_by_word[target] = chunk_end_ms
                        await async_write_event(Detection(name=hit_name, timestamp=hit_ts).event(), writer)
                elif AudioStop.is_type(event.type):
                    if in_stream and not detected_in_stream:
                        await async_write_event(NotDetected().event(), writer)
                    in_stream = False
                    self.active_streams[conn_id] = 0
                    if self.close_after_stop:
                        break
                else:
                    continue
        finally:
            self.active_streams.pop(conn_id, None)


class _RefVadServer(_BaseRefServer):
    def __init__(self) -> None:
        super().__init__()
        self.active_streams: dict[int, bool] = {}

    async def _serve_connection(
        self, conn_id: int, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        in_stream = False
        cursor_ms = 0
        in_speech = False
        self.active_streams[conn_id] = False
        try:
            while True:
                event = await read_bounded_wyoming_event(reader)
                if event is None:
                    break
                if SelectProgram.is_type(event.type):
                    continue
                elif AudioStart.is_type(event.type):
                    start = AudioStart.from_event(event)
                    if (start.rate, start.width, start.channels) != CANONICAL_INPUT_FORMAT:
                        await async_write_event(
                            Error(text="requires 16kHz mono S16_LE", code="invalid_audio_format").event(),
                            writer,
                        )
                        continue
                    in_stream = True
                    cursor_ms = start.timestamp if start.timestamp is not None else 0
                    in_speech = False
                    self.active_streams[conn_id] = True
                elif AudioChunk.is_type(event.type):
                    if not in_stream:
                        continue
                    chunk = AudioChunk.from_event(event)
                    chunk_start_ms = chunk.timestamp if chunk.timestamp is not None else cursor_ms
                    dur_ms = int((len(chunk.audio) // (chunk.width * chunk.channels)) * 1000 // chunk.rate)
                    cursor_ms = chunk_start_ms + dur_ms
                    speech = _chunk_rms(chunk.audio) > 1000.0
                    if speech and not in_speech:
                        in_speech = True
                        await async_write_event(VoiceStarted(timestamp=chunk_start_ms).event(), writer)
                    elif not speech and in_speech:
                        in_speech = False
                        await async_write_event(VoiceStopped(timestamp=chunk_start_ms).event(), writer)
                elif AudioStop.is_type(event.type):
                    if in_stream and in_speech:
                        in_speech = False
                        stop = AudioStop.from_event(event)
                        end_ms = stop.timestamp if stop.timestamp is not None else cursor_ms
                        await async_write_event(VoiceStopped(timestamp=end_ms).event(), writer)
                    in_stream = False
                    self.active_streams[conn_id] = False
                else:
                    continue
        finally:
            self.active_streams.pop(conn_id, None)


class _RefAsrServer(_BaseRefServer):
    def __init__(
        self,
        *,
        requires_external_vad: bool = True,
        supports_streaming: bool = False,
        fail_load: bool = False,
    ) -> None:
        super().__init__()
        self.requires_external_vad = requires_external_vad
        self.supports_streaming = supports_streaming
        self.fail_load = fail_load
        self.last_transcribe: Transcribe | None = None
        self.active_requests: dict[int, bool] = {}

    async def _serve_connection(
        self, conn_id: int, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        req: Transcribe | None = None
        pcm_total = bytearray()
        in_stream = False
        self.active_requests[conn_id] = False
        try:
            while True:
                event = await read_bounded_wyoming_event(reader)
                if event is None:
                    break
                if Describe.is_type(event.type):
                    attr = Attribution(name="xa-voice", url="https://github.com/lanx-x/xa-buddy")
                    info = Info(
                        asr=[
                            AsrProgram(
                                name="xa-voice-asr",
                                description="Sherpa-ONNX ASR",
                                attribution=attr,
                                installed=True,
                                version="1.0.0",
                                requires_external_vad=self.requires_external_vad,
                                supports_transcript_streaming=self.supports_streaming,
                                prefers_auto_gain_enabled=False,
                                prefers_noise_reduction_enabled=False,
                                models=[
                                    AsrModel(
                                        name="asr-sensevoice-small",
                                        description="SenseVoice Small INT8",
                                        attribution=attr,
                                        installed=True,
                                        version="2024-07-17",
                                        languages=["zh", "en"],
                                    ),
                                    AsrModel(
                                        name="asr-zipformer-zh",
                                        description="Zipformer-zh INT8",
                                        attribution=attr,
                                        installed=False,
                                        version="2023-06-15",
                                        languages=["zh"],
                                    ),
                                ],
                            )
                        ]
                    )
                    await async_write_event(info.event(), writer)
                elif SelectProgram.is_type(event.type):
                    continue
                elif Transcribe.is_type(event.type):
                    cand = Transcribe.from_event(event)
                    if cand.name == "asr-zipformer-zh":
                        await async_write_event(
                            Error(text="model not installed", code="model_not_installed").event(),
                            writer,
                        )
                        req = None
                        continue
                    if cand.name and cand.name != "asr-sensevoice-small":
                        await async_write_event(
                            Error(text=f"unknown model: {cand.name}", code="unknown_model").event(),
                            writer,
                        )
                        req = None
                        continue
                    if self.fail_load:
                        await async_write_event(
                            Error(text="failed to initialize onnx session", code="model_load_failed").event(),
                            writer,
                        )
                        req = None
                        continue
                    req = cand
                    self.last_transcribe = req
                    pcm_total.clear()
                    self.active_requests[conn_id] = True
                elif AudioStart.is_type(event.type):
                    start = AudioStart.from_event(event)
                    if (start.rate, start.width, start.channels) != CANONICAL_INPUT_FORMAT:
                        await async_write_event(
                            Error(text="requires 16kHz mono S16_LE", code="invalid_audio_format").event(),
                            writer,
                        )
                        in_stream = False
                        continue
                    in_stream = True
                    pcm_total.clear()
                elif AudioChunk.is_type(event.type):
                    if in_stream and req is not None:
                        pcm_total.extend(AudioChunk.from_event(event).audio)
                elif AudioStop.is_type(event.type):
                    if in_stream and req is not None:
                        if _chunk_rms(bytes(pcm_total)) < 50.0:
                            await async_write_event(Transcript(text="", language=req.language).event(), writer)
                        elif self.supports_streaming:
                            await async_write_event(TranscriptStart(language=req.language or "zh").event(), writer)
                            await async_write_event(TranscriptChunk(text="打开").event(), writer)
                            await async_write_event(TranscriptChunk(text="客厅灯").event(), writer)
                            await async_write_event(TranscriptStop().event(), writer)
                            await async_write_event(
                                Transcript(text="打开客厅灯", language=req.language or "zh").event(),
                                writer,
                            )
                        else:
                            term = (req.transcript_names or req.transcript_terms or ["客厅灯"])[0]
                            await async_write_event(
                                Transcript(text=f"打开{term}", language=req.language or "zh").event(),
                                writer,
                            )
                    req = None
                    in_stream = False
                    self.active_requests[conn_id] = False
                else:
                    continue
        finally:
            self.active_requests.pop(conn_id, None)


class _RefTtsServer(_BaseRefServer):
    def __init__(self, *, slow_sentence_delay: float = 0.0) -> None:
        super().__init__()
        self.slow_sentence_delay = slow_sentence_delay
        self.sentences_generated = 0
        self.audio_stops_sent = 0
        self.last_speed: float | None = None
        self.last_speaker: str | None = None
        self.cancelled_mid_synthesis = asyncio.Event()

    async def _serve_connection(
        self, conn_id: int, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        while True:
            event = await read_bounded_wyoming_event(reader)
            if event is None:
                break
            if Describe.is_type(event.type):
                attr = Attribution(name="xa-voice", url="https://github.com/lanx-x/xa-buddy")
                info = Info(
                    tts=[
                        TtsProgram(
                            name="xa-voice-tts",
                            description="Sherpa-ONNX TTS",
                            attribution=attr,
                            installed=True,
                            version="1.0.0",
                            supports_synthesize_streaming=False,
                            voices=[
                                TtsVoice(
                                    name="tts-vits-zh-aishell3",
                                    description="VITS AISHELL-3",
                                    attribution=attr,
                                    installed=True,
                                    version="2024-04-08",
                                    languages=["zh"],
                                    speakers=[TtsVoiceSpeaker(name=str(i)) for i in range(174)],
                                )
                            ],
                        )
                    ]
                )
                await async_write_event(info.event(), writer)
            elif SelectProgram.is_type(event.type):
                continue
            elif Synthesize.is_type(event.type):
                synth = Synthesize.from_event(event)
                voice_name = synth.voice.name if (synth.voice and synth.voice.name) else "tts-vits-zh-aishell3"
                if voice_name != "tts-vits-zh-aishell3":
                    await async_write_event(
                        Error(text=f"unknown voice: {voice_name}", code="unknown_voice").event(),
                        writer,
                    )
                    continue
                speaker = synth.voice.speaker if (synth.voice and synth.voice.speaker is not None) else "0"
                if not speaker.isdigit() or not (0 <= int(speaker) < 174):
                    await async_write_event(
                        Error(text=f"unknown speaker: {speaker}", code="unknown_speaker").event(),
                        writer,
                    )
                    continue
                sentences = split_tts_sentences(synth.text)
                if not sentences:
                    await async_write_event(
                        Error(text="empty text", code="empty_text").event(),
                        writer,
                    )
                    continue
                self.last_speaker = speaker
                self.last_speed = normalize_tts_speed((synth.context or {}).get("speed"))
                rate = 16000
                await async_write_event(AudioStart(rate=rate, width=2, channels=1).event(), writer)
                aborted = False
                for idx, _sent in enumerate(sentences):
                    if idx > 0 and self.slow_sentence_delay > 0:
                        await asyncio.sleep(self.slow_sentence_delay)
                    # Explicitly check peer disconnect (EOF) before generating next sentence
                    if writer.is_closing() or reader.at_eof():
                        aborted = True
                        self.cancelled_mid_synthesis.set()
                        break
                    # Peek non-blocking for EOF from remote close
                    try:
                        peek = await asyncio.wait_for(reader.read(1), timeout=0.005)
                        if peek == b"":
                            aborted = True
                            self.cancelled_mid_synthesis.set()
                            break
                    except asyncio.TimeoutError:
                        pass
                    self.sentences_generated += 1
                    pcm = struct.pack("<320h", *([800] * 320))
                    try:
                        await async_write_event(
                            AudioChunk(rate=rate, width=2, channels=1, audio=pcm).event(),
                            writer,
                        )
                        await writer.drain()
                    except (ConnectionResetError, BrokenPipeError, OSError):
                        aborted = True
                        self.cancelled_mid_synthesis.set()
                        break
                if not aborted:
                    self.audio_stops_sent += 1
                    await async_write_event(AudioStop().event(), writer)
            else:
                continue


async def _read_with_timeout(client: AsyncTcpClient) -> Event | None:
    return await asyncio.wait_for(client.read_event(), timeout=IO_TIMEOUT)


# ---------------------------------------------------------------------------
# P0 Contract Test Suite
# ---------------------------------------------------------------------------


class P0WyomingContractTests(unittest.IsolatedAsyncioTestCase):
    async def test_golden_wire_frames_schema_and_roundtrip(self) -> None:
        doc = json.loads(GOLDEN_FRAMES_JSON.read_text(encoding="utf-8"))
        self.assertEqual(doc["wyoming_version"], "1.12.0")
        frames: dict[str, Any] = doc["frames"]
        required_keys = {
            "describe",
            "select_program",
            "info_kws",
            "info_asr",
            "info_tts",
            "detect",
            "detect_any",
            "detection",
            "detection_nulls",
            "not_detected",
            "not_detected_with_context",
            "audio_start",
            "audio_start_null_ts",
            "audio_chunk_32ms_1024b",
            "audio_chunk_null_ts",
            "audio_stop",
            "audio_stop_null_ts",
            "voice_started",
            "voice_stopped",
            "transcribe_full",
            "transcript_start",
            "transcript_chunk",
            "transcript_stop",
            "transcript",
            "synthesize_with_speed",
            "error",
        }
        self.assertTrue(required_keys.issubset(frames.keys()))

        for name, entry in frames.items():
            header = json.loads(entry["wire_header_line"])
            self.assertEqual(header["type"], entry["logical_type"], name)
            self.assertEqual(header["version"], "1.12.0", name)
            self.assertNotIn("payload_len", header, name)
            payload_len = entry["payload_length"]
            if payload_len > 0:
                self.assertEqual(header["payload_length"], payload_len, name)
            raw = (
                entry["wire_header_line"].encode("utf-8")
                + b"\n"
                + entry["wire_data_json"].encode("utf-8")
                + (b"\x00" * payload_len)
            )
            reader = asyncio.StreamReader()
            reader.feed_data(raw)
            reader.feed_eof()
            ev = await read_bounded_wyoming_event(reader)
            self.assertIsNotNone(ev, name)
            assert ev is not None
            self.assertEqual(ev.type, entry["logical_type"], name)
            self.assertEqual(len(ev.payload or b""), payload_len, name)

        # Verify 32ms @ 16kHz S16_LE mono == 1024 bytes
        chunk_entry = frames["audio_chunk_32ms_1024b"]
        self.assertEqual(chunk_entry["payload_length"], 1024)
        self.assertEqual(chunk_entry["logical_data"]["timestamp"], 32)
        # Verify Info ASR aligns with reference server booleans and uninstalled model flag
        asr_info = Info.from_event(Event(type="info", data=frames["info_asr"]["logical_data"]))
        self.assertFalse(asr_info.asr[0].prefers_auto_gain_enabled)
        self.assertFalse(asr_info.asr[0].prefers_noise_reduction_enabled)
        self.assertTrue(asr_info.asr[0].models[0].installed)
        self.assertFalse(asr_info.asr[0].models[1].installed)
        # Verify WakeModel fallback chain
        kws_info = Info.from_event(Event(type="info", data=frames["info_kws"]["logical_data"]))
        self.assertEqual(display_wake_label(kws_info.wake[0].models[0]), "你好小智")
        self.assertEqual(display_wake_label(kws_info.wake[0].models[1]), "text:fallback_only")
        # Verify catalog license/provenance artifact exists and has required fields
        catalog = json.loads(CATALOG_JSON.read_text(encoding="utf-8"))
        self.assertGreaterEqual(len(catalog["models"]), 8)
        for m in catalog["models"]:
            for field in ("id", "kind", "version", "source_url", "license", "commercial_use", "redistribution", "notice"):
                self.assertIn(field, m)

    def test_pure_contract_specs_prebuffer_ids_speed_and_splitting(self) -> None:
        # 1. Deterministic text wake ID
        id1 = make_text_wake_id("  你好 小智  ")
        id2 = make_text_wake_id("你好 小智")
        self.assertEqual(id1, id2)
        self.assertTrue(id1.startswith("text:"))
        self.assertEqual(len(id1), len("text:") + 12)
        with self.assertRaises(ValueError):
            make_text_wake_id("   ")

        # 2. Speed clamping & invalid fallback
        self.assertEqual(normalize_tts_speed(None), 1.0)
        self.assertEqual(normalize_tts_speed("bad"), 1.0)
        self.assertEqual(normalize_tts_speed(float("nan")), 1.0)
        self.assertEqual(normalize_tts_speed(-1.0), 1.0)
        self.assertEqual(normalize_tts_speed(0.1), 0.5)
        self.assertEqual(normalize_tts_speed(3.5), 2.0)
        self.assertAlmostEqual(normalize_tts_speed(1.2), 1.2)

        # 3. Sentence splitting across Chinese/English punctuation and max_chars
        self.assertEqual(split_tts_sentences("你好！今天天气很好；需要播放音乐吗？"), ["你好！", "今天天气很好；", "需要播放音乐吗？"])
        self.assertEqual(len(split_tts_sentences("啊" * 125, max_chars=60)), 3)
        self.assertEqual(split_tts_sentences("   \n\t "), [])

        # 4. Pre-buffer replay: zero-overlap / zero-gap cutover invariant across all boundary cases
        # Build tagged stream where each millisecond (32 bytes) encodes its absolute ms index.
        def make_tagged_pcm(start_ms: int, dur_ms: int) -> bytes:
            out = bytearray()
            for ms in range(start_ms, start_ms + dur_ms):
                out.extend(struct.pack("<16H", *([ms & 0xFFFF] * 16)))
            return bytes(out)

        origin = 1000
        ring = PcmPreBuffer(capacity_ms=2000, origin_ms=origin)
        # Empty buffer
        self.assertEqual(ring.slice_for_replay(1100), (b"", 1000, 1000))

        # Push 2500ms of audio -> ring holds [1500, 3500)
        full_stream = make_tagged_pcm(origin, 2500)
        ring.push(full_stream)
        self.assertEqual((ring.buf_start_ms, ring.buf_end_ms), (1500, 3500))

        # Normal hit at 3000ms (with 500ms post-hit chained speech already in buffer)
        replayed, r_start, cutover = ring.slice_for_replay(3000)
        self.assertEqual((r_start, cutover), (2700, 3500))
        self.assertEqual(len(replayed), 800 * BYTES_PER_MS_16K_MONO)
        next_live = make_tagged_pcm(3500, 200)
        expected_contiguous = make_tagged_pcm(2700, 1000)
        self.assertEqual(replayed + next_live, expected_contiguous)

        # Hit within first < 300ms of buffer -> clamped to buf_start_ms (1500)
        replayed_early, r_start_e, cut_e = ring.slice_for_replay(1600)
        self.assertEqual((r_start_e, cut_e), (1500, 3500))
        self.assertEqual(len(replayed_early), 2000 * BYTES_PER_MS_16K_MONO)

        # Missing timestamp (None) / out-of-range (< origin or > end) -> fallback last 800ms
        for bad_ts in (None, 500, 9999):
            rep, rs, ce = ring.slice_for_replay(bad_ts)
            self.assertEqual((rs, ce), (2700, 3500))
            self.assertEqual(len(rep), 800 * BYTES_PER_MS_16K_MONO)

        # Buffer shorter than 800ms with missing timestamp -> replay entire buffer
        short_ring = PcmPreBuffer(capacity_ms=2000, origin_ms=0)
        short_ring.push(make_tagged_pcm(0, 400))
        rep_s, rs_s, ce_s = short_ring.slice_for_replay(None)
        self.assertEqual((rs_s, ce_s), (0, 400))
        self.assertEqual(len(rep_s), 400 * BYTES_PER_MS_16K_MONO)

    async def test_raw_socket_malformed_and_oversized_frames_close_cleanly(self) -> None:
        kws = _RefKwsServer()
        await kws.start()
        try:
            bad_payloads = [
                b"{not valid json\n",
                b'{"data": {}}\n',  # missing type
                b'{"type": "audio-chunk", "payload_length": 1024}\nshort',  # truncated payload
                (b'{"type":"' + b"a" * (MAX_HEADER_LINE_BYTES + 16) + b'"}\n'),  # oversized header
            ]
            for raw in bad_payloads:
                reader, writer = await asyncio.open_connection("127.0.0.1", kws.port)
                writer.write(raw)
                await writer.drain()
                writer.write_eof()
                resp = await asyncio.wait_for(reader.read(1024), timeout=IO_TIMEOUT)
                self.assertEqual(resp, b"")
                writer.close()
                await writer.wait_closed()
                await asyncio.wait_for(kws.cleaned_up.wait(), timeout=IO_TIMEOUT)
                self.assertEqual(kws.active_streams, {})
        finally:
            await kws.stop()

    async def test_kws_streaming_close_after_stop_unknown_fields_and_errors(self) -> None:
        sr, pcm = load_fixture_pcm16()
        chunk_bytes = 3200  # 100ms

        # 1. Mid-stream detection, unknown event BETWEEN chunks, extra JSON fields, format error + connection reuse
        kws = _RefKwsServer()
        await kws.start()
        try:
            async with AsyncTcpClient("127.0.0.1", kws.port) as c:
                # Wrong audio format returns Error and leaves connection usable
                await c.write_event(AudioStart(rate=8000, width=2, channels=1).event())
                err_ev = await _read_with_timeout(c)
                assert err_ev is not None and Error.is_type(err_ev.type)
                self.assertEqual(Error.from_event(err_ev).code, "invalid_audio_format")
                self.assertIn(Error.from_event(err_ev).code, CANONICAL_ERROR_CODES)

                # Unknown wake word returns Error and leaves connection usable
                await c.write_event(Detect(names=["text:unknown"]).event())
                err_ev2 = await _read_with_timeout(c)
                assert err_ev2 is not None and Error.is_type(err_ev2.type)
                self.assertEqual(Error.from_event(err_ev2).code, "unknown_wake_word")

                # Extra unknown fields inside known event & unknown event mid-stream do not break stream
                await c.write_event(SelectProgram(name="xa-voice-kws").event())
                await c.write_event(Event(type="detect", data={"names": ["text:nihao_xiaozhi"], "x_extra": 1}))
                await c.write_event(
                    Event(type="audio-start", data={"rate": sr, "width": 2, "channels": 1, "timestamp": 1000, "x_opt": True})
                )
                hits: list[Detection] = []
                for idx, offset in enumerate(range(0, len(pcm), chunk_bytes)):
                    if idx == 4:
                        await c.write_event(Event(type="x-unknown-midstream", data={"k": "v"}))
                    await c.write_event(
                        AudioChunk(rate=sr, width=2, channels=1, audio=pcm[offset : offset + chunk_bytes]).event()
                    )
                    if idx == 8:
                        ev = await _read_with_timeout(c)
                        assert ev is not None and Detection.is_type(ev.type)
                        hits.append(Detection.from_event(ev))
                ev2 = await _read_with_timeout(c)
                assert ev2 is not None and Detection.is_type(ev2.type)
                hits.append(Detection.from_event(ev2))
                await c.write_event(AudioStop().event())
                with self.assertRaises(asyncio.TimeoutError):
                    await asyncio.wait_for(c.read_event(), timeout=0.1)
                self.assertEqual(len(hits), 2)
        finally:
            await kws.stop()

        # 2. Third-party close-after-stop server: AudioStop -> NotDetected -> EOF -> fresh reconnect works
        kws_close = _RefKwsServer(close_after_stop=True)
        await kws_close.start()
        try:
            async with AsyncTcpClient("127.0.0.1", kws_close.port) as c1:
                await c1.write_event(Detect(names=["text:nihao_xiaozhi"]).event())
                await c1.write_event(AudioStart(rate=sr, width=2, channels=1).event())
                await c1.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=b"\x00" * 3200).event())
                await c1.write_event(AudioStop().event())
                ev = await _read_with_timeout(c1)
                assert ev is not None and NotDetected.is_type(ev.type)
                eof_ev = await _read_with_timeout(c1)
                self.assertIsNone(eof_ev)  # Server closed after AudioStop
            await asyncio.wait_for(kws_close.cleaned_up.wait(), timeout=IO_TIMEOUT)

            # Reconnect fresh client and verify clean detection
            async with AsyncTcpClient("127.0.0.1", kws_close.port) as c2:
                await c2.write_event(Detect(names=["text:nihao_xiaozhi"]).event())
                await c2.write_event(AudioStart(rate=sr, width=2, channels=1).event())
                await c2.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=pcm[16000:22400]).event())
                ev = await _read_with_timeout(c2)
                assert ev is not None and Detection.is_type(ev.type)
                self.assertEqual(Detection.from_event(ev).name, "text:nihao_xiaozhi")
        finally:
            await kws_close.stop()

        # 3. Model not installed returns canonical error code
        kws_uninst = _RefKwsServer(installed=False)
        await kws_uninst.start()
        try:
            async with AsyncTcpClient("127.0.0.1", kws_uninst.port) as c:
                await c.write_event(Detect(names=["text:nihao_xiaozhi"]).event())
                ev = await _read_with_timeout(c)
                assert ev is not None and Error.is_type(ev.type)
                self.assertEqual(Error.from_event(ev).code, "model_not_installed")
        finally:
            await kws_uninst.stop()

    async def test_vad_timestamps_override_format_validation_and_disconnect_cleanup(self) -> None:
        sr, pcm = load_fixture_pcm16()
        vad = _RefVadServer()
        await vad.start()
        try:
            async with AsyncTcpClient("127.0.0.1", vad.port) as c:
                # Wrong format rejected
                await c.write_event(AudioStart(rate=8000, width=2, channels=1).event())
                err_ev = await _read_with_timeout(c)
                assert err_ev is not None and Error.is_type(err_ev.type)
                self.assertEqual(Error.from_event(err_ev).code, "invalid_audio_format")

                # Explicit AudioChunk.timestamp overrides cursor AND AudioStop.timestamp overrides cursor
                await c.write_event(AudioStart(rate=sr, width=2, channels=1, timestamp=100).event())
                await c.write_event(Event(type="x-mid-vad-unknown", data={}))
                # Chunk arrives at explicit timestamp 5000 (differs from cursor 100)
                await c.write_event(
                    AudioChunk(rate=sr, width=2, channels=1, audio=pcm[16000:22400], timestamp=5000).event()
                )
                # AudioStop passes explicit timestamp 5350 (differs from cursor 5200)
                await c.write_event(AudioStop(timestamp=5350).event())
                e1 = await _read_with_timeout(c)
                e2 = await _read_with_timeout(c)
                assert e1 is not None and VoiceStarted.is_type(e1.type)
                assert e2 is not None and VoiceStopped.is_type(e2.type)
                self.assertEqual(VoiceStarted.from_event(e1).timestamp, 5000)
                self.assertEqual(VoiceStopped.from_event(e2).timestamp, 5350)

            # Mid-stream disconnect cleans up VAD stream state
            c_drop = AsyncTcpClient("127.0.0.1", vad.port)
            await c_drop.connect()
            await c_drop.write_event(AudioStart(rate=sr, width=2, channels=1).event())
            await c_drop.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=pcm[16000:19200]).event())
            await c_drop.disconnect()
            await asyncio.wait_for(vad.cleaned_up.wait(), timeout=IO_TIMEOUT)
            self.assertEqual(vad.active_streams, {})
        finally:
            await vad.stop()

    async def test_asr_errors_defaults_disconnect_and_hard_vad_gating(self) -> None:
        sr, pcm = load_fixture_pcm16()
        # Hard VAD gating includes endpoint presence check
        self.assertFalse(
            validate_vad_asr_combination(
                asr_provider="openai", asr_requires_external_vad=False, vad_provider="xa_voice", vad_endpoint=""
            )[0]
        )
        self.assertTrue(
            validate_vad_asr_combination(
                asr_provider="openai",
                asr_requires_external_vad=False,
                vad_provider="xa_voice",
                vad_endpoint="tcp://xa-voice:10700",
            )[0]
        )
        # Third-party Info omitting requires_external_vad defaults to True
        minimal_asr_info = Info.from_event(
            Event(
                type="info",
                data={
                    "asr": [
                        {
                            "name": "third-party-asr",
                            "attribution": {"name": "x", "url": "https://example.local"},
                            "installed": True,
                            "version": "1.0",
                            "models": [],
                        }
                    ]
                },
            )
        )
        self.assertTrue(minimal_asr_info.asr[0].requires_external_vad)
        self.assertFalse(minimal_asr_info.asr[0].supports_transcript_streaming)

        asr = _RefAsrServer()
        asr_fail = _RefAsrServer(fail_load=True)
        await asyncio.gather(asr.start(), asr_fail.start())
        try:
            async with AsyncTcpClient("127.0.0.1", asr.port) as c:
                # Unknown model
                await c.write_event(Transcribe(name="asr-nonexistent").event())
                ev = await _read_with_timeout(c)
                assert ev is not None and Error.is_type(ev.type)
                self.assertEqual(Error.from_event(ev).code, "unknown_model")

                # Uninstalled model
                await c.write_event(Transcribe(name="asr-zipformer-zh").event())
                ev2 = await _read_with_timeout(c)
                assert ev2 is not None and Error.is_type(ev2.type)
                self.assertEqual(Error.from_event(ev2).code, "model_not_installed")

                # Invalid audio format
                await c.write_event(Transcribe(name="asr-sensevoice-small").event())
                await c.write_event(AudioStart(rate=22050, width=2, channels=1).event())
                ev3 = await _read_with_timeout(c)
                assert ev3 is not None and Error.is_type(ev3.type)
                self.assertEqual(Error.from_event(ev3).code, "invalid_audio_format")

                # Valid transcribe with transcript_names taking precedence over transcript_terms
                await c.write_event(
                    Transcribe(
                        name="asr-sensevoice-small",
                        language="zh",
                        transcript_names=["玄关灯"],
                        transcript_terms=["筒灯"],
                        vad_sensitivity=VadSensitivity.DEFAULT,
                    ).event()
                )
                await c.write_event(AudioStart(rate=sr, width=2, channels=1).event())
                await c.write_event(Event(type="x-unknown-asr-mid", data={}))
                await c.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=pcm[16000:22400]).event())
                await c.write_event(AudioStop().event())
                ev4 = await _read_with_timeout(c)
                assert ev4 is not None and Transcript.is_type(ev4.type)
                self.assertEqual(Transcript.from_event(ev4).text, "打开玄关灯")

            # Model load failure
            async with AsyncTcpClient("127.0.0.1", asr_fail.port) as c:
                await c.write_event(Transcribe(name="asr-sensevoice-small").event())
                ev = await _read_with_timeout(c)
                assert ev is not None and Error.is_type(ev.type)
                self.assertEqual(Error.from_event(ev).code, "model_load_failed")

            # Mid-stream disconnect cleans up ASR state
            c_drop = AsyncTcpClient("127.0.0.1", asr.port)
            await c_drop.connect()
            await c_drop.write_event(Transcribe(name="asr-sensevoice-small").event())
            await c_drop.write_event(AudioStart(rate=sr, width=2, channels=1).event())
            await c_drop.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=pcm[16000:19200]).event())
            await c_drop.disconnect()
            await asyncio.wait_for(asr.cleaned_up.wait(), timeout=IO_TIMEOUT)
            self.assertEqual(asr.active_requests, {})
        finally:
            await asyncio.gather(asr.stop(), asr_fail.stop())

    async def test_tts_canonical_rate_errors_and_strict_mid_synthesis_cancel(self) -> None:
        tts = _RefTtsServer(slow_sentence_delay=0.15)
        await tts.start()
        try:
            async with AsyncTcpClient("127.0.0.1", tts.port) as c:
                # Whitespace-only text -> empty_text
                await c.write_event(
                    Synthesize(text="  \n ", voice=SynthesizeVoice(name="tts-vits-zh-aishell3")).event()
                )
                ev = await _read_with_timeout(c)
                assert ev is not None and Error.is_type(ev.type)
                self.assertEqual(Error.from_event(ev).code, "empty_text")

                # Unknown speaker -> unknown_speaker
                await c.write_event(
                    Synthesize(
                        text="测试音色",
                        voice=SynthesizeVoice(name="tts-vits-zh-aishell3", speaker="999"),
                    ).event()
                )
                ev2 = await _read_with_timeout(c)
                assert ev2 is not None and Error.is_type(ev2.type)
                self.assertEqual(Error.from_event(ev2).code, "unknown_speaker")

                # Normal synthesis asserts canonical rate in {16000, 24000} and clamped speed
                await c.write_event(
                    Synthesize(
                        text="第一句！第二句？第三句。",
                        voice=SynthesizeVoice(name="tts-vits-zh-aishell3", language="zh", speaker="12"),
                        context={"speed": 5.0},
                    ).event()
                )
                s_ev = await _read_with_timeout(c)
                assert s_ev is not None and AudioStart.is_type(s_ev.type)
                s_fmt = AudioStart.from_event(s_ev)
                self.assertIn(s_fmt.rate, CANONICAL_TTS_RATES)
                self.assertEqual((s_fmt.width, s_fmt.channels), (2, 1))
                chunks = 0
                while True:
                    e = await _read_with_timeout(c)
                    assert e is not None
                    if AudioChunk.is_type(e.type):
                        chunks += 1
                    elif AudioStop.is_type(e.type):
                        break
                self.assertEqual(chunks, 3)
                self.assertEqual(tts.last_speed, 2.0)  # clamped from 5.0

            # Strict mid-synthesis cancellation: assert cancelled flag set, <= 2 generated, no AudioStop
            tts.sentences_generated = 0
            tts.audio_stops_sent = 0
            tts.cancelled_mid_synthesis.clear()
            c_cancel = AsyncTcpClient("127.0.0.1", tts.port)
            await c_cancel.connect()
            await c_cancel.write_event(
                Synthesize(
                    text="一句。二句。三句。四句。五句。",
                    voice=SynthesizeVoice(name="tts-vits-zh-aishell3"),
                ).event()
            )
            e0 = await _read_with_timeout(c_cancel)
            e1 = await _read_with_timeout(c_cancel)
            assert e0 is not None and AudioStart.is_type(e0.type)
            assert e1 is not None and AudioChunk.is_type(e1.type)
            await c_cancel.disconnect()
            await asyncio.wait_for(tts.cancelled_mid_synthesis.wait(), timeout=IO_TIMEOUT)
            await asyncio.wait_for(tts.cleaned_up.wait(), timeout=IO_TIMEOUT)
            self.assertTrue(tts.cancelled_mid_synthesis.is_set())
            self.assertLessEqual(tts.sentences_generated, 2)
            self.assertEqual(tts.audio_stops_sent, 0)
        finally:
            await tts.stop()

    async def test_concurrent_isolation_across_vad_and_asr(self) -> None:
        sr, pcm = load_fixture_pcm16()
        vad = _RefVadServer()
        asr = _RefAsrServer()
        await asyncio.gather(vad.start(), asr.start())
        try:
            # Concurrent VAD: one device speaks, second sends silence -> zero cross-talk
            async def vad_client(with_speech: bool) -> list[str]:
                async with AsyncTcpClient("127.0.0.1", vad.port) as c:
                    await c.write_event(AudioStart(rate=sr, width=2, channels=1).event())
                    data = pcm[16000:22400] if with_speech else b"\x00" * 6400
                    await c.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=data).event())
                    await c.write_event(AudioStop().event())
                    if not with_speech:
                        return []
                    e1 = await _read_with_timeout(c)
                    e2 = await _read_with_timeout(c)
                    return [e1.type if e1 else "", e2.type if e2 else ""]

            v1, v2 = await asyncio.gather(vad_client(True), vad_client(False))
            self.assertEqual(v1, ["voice-started", "voice-stopped"])
            self.assertEqual(v2, [])

            # Concurrent ASR: two devices with different hotwords -> independent transcripts
            async def asr_client(term: str) -> str:
                async with AsyncTcpClient("127.0.0.1", asr.port) as c:
                    await c.write_event(
                        Transcribe(name="asr-sensevoice-small", language="zh", transcript_terms=[term]).event()
                    )
                    await c.write_event(AudioStart(rate=sr, width=2, channels=1).event())
                    await c.write_event(AudioChunk(rate=sr, width=2, channels=1, audio=pcm[16000:22400]).event())
                    await c.write_event(AudioStop().event())
                    ev = await _read_with_timeout(c)
                    assert ev is not None and Transcript.is_type(ev.type)
                    return Transcript.from_event(ev).text

            a1, a2 = await asyncio.gather(asr_client("卧室灯"), asr_client("空调"))
            self.assertEqual(a1, "打开卧室灯")
            self.assertEqual(a2, "打开空调")
        finally:
            await asyncio.gather(vad.stop(), asr.stop())


if __name__ == "__main__":
    unittest.main()
