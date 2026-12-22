"""Independent Wyoming Protocol v1.12 TCP servers for xa-voice (4 dedicated ports).

Port layout (per P0 frozen contract):
- 10400: KWS (`xa-voice-kws`) — Describe/Info(wake), Detect, Audio* -> Detection/NotDetected
- 10700: VAD (`xa-voice-vad`) — Audio* -> VoiceStarted/VoiceStopped (ms timestamps)
- 10300: ASR (`xa-voice-asr`) — Describe/Info(asr), Transcribe, Audio* -> Transcript
- 10200: TTS (`xa-voice-tts`) — Describe/Info(tts), Synthesize -> AudioStart/AudioChunk*/AudioStop

All servers use a strict bounded frame reader, isolate per-connection state,
never trigger model loads on `Describe`, and release `ModelManager` references
immediately upon completion or client disconnect.
"""

from __future__ import annotations

import asyncio
import json
import logging
import struct
from typing import Any

from wyoming.asr import Transcribe, Transcript
from wyoming.audio import AudioChunk, AudioStart, AudioStop
from wyoming.error import Error
from wyoming.event import Event, async_write_event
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
from wyoming.tts import Synthesize
from wyoming.vad import VoiceStarted, VoiceStopped
from wyoming.wake import Detect, Detection, NotDetected

from .catalog import RUNTIME_VERSION
from .model_manager import ModelManager, ModelManagerError, ModelNotInstalledError
from .runtime import normalize_tts_speed, pcm16_bytes_to_float32, split_tts_sentences

logger = logging.getLogger("xa_voice.wyoming")

MAX_HEADER_LINE_BYTES = 64 * 1024
MAX_DATA_BYTES = 256 * 1024
MAX_PAYLOAD_BYTES = 1024 * 1024
MAX_ASR_PCM_BYTES = 60 * 16000 * 2  # 60 seconds @ 16kHz mono S16_LE (~1.92 MiB)
TTS_CHUNK_BYTES = 32 * 1024
CANONICAL_INPUT_FORMAT = (16000, 2, 1)
KWS_COOLDOWN_MS = 800
MAX_CONNECTIONS_PER_PORT = 32

_ATTRIBUTION = Attribution(name="xa-voice", url="https://github.com/lanx-x/xa-buddy")


async def read_bounded_wyoming_event(reader: asyncio.StreamReader) -> Event | None:
    """Reads one Wyoming wire event with strict size limits.

    Returns `None` on EOF, malformed JSON, missing `type`, truncated payload, or
    oversized header/data/payload so the caller closes the connection cleanly.
    """
    try:
        header_raw = await reader.readline()
    except (ValueError, asyncio.LimitOverrunError, ConnectionError, OSError):
        return None
    if not header_raw or len(header_raw) > MAX_HEADER_LINE_BYTES or not header_raw.endswith(b"\n"):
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
        except (asyncio.IncompleteReadError, UnicodeDecodeError, json.JSONDecodeError, ConnectionError, OSError):
            return None
        if not isinstance(extra, dict):
            return None
        data.update(extra)

    payload: bytes | None = None
    if payload_len > 0:
        try:
            payload = await reader.readexactly(payload_len)
        except (asyncio.IncompleteReadError, ConnectionError, OSError):
            return None

    return Event(type=header["type"], data=data, payload=payload)


async def _safe_write(event: Event, writer: asyncio.StreamWriter) -> bool:
    try:
        await async_write_event(event, writer)
        await writer.drain()
        return True
    except (ConnectionError, BrokenPipeError, OSError):
        return False


class _BaseWyomingServer:
    service_name: str = "wyoming"

    def __init__(
        self,
        manager: ModelManager,
        host: str = "0.0.0.0",
        port: int = 0,
        max_connections: int = MAX_CONNECTIONS_PER_PORT,
    ) -> None:
        self.manager = manager
        self.host = host
        self.bind_port = port
        self.port: int = port
        self.max_connections = max_connections
        self._server: asyncio.AbstractServer | None = None
        self.active_connections = 0
        self._conn_seq = 0
        self.idle_event = asyncio.Event()
        self.idle_event.set()

    async def start(self) -> int:
        self._server = await asyncio.start_server(
            self._handle_client, self.host, self.bind_port, limit=MAX_HEADER_LINE_BYTES * 2
        )
        sock = self._server.sockets[0]
        self.port = int(sock.getsockname()[1])
        logger.info("started %s on %s:%d", self.service_name, self.host, self.port)
        return self.port

    async def stop(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
            self._server = None

    async def _handle_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        if self.active_connections >= self.max_connections:
            await _safe_write(Error(text="too many connections", code="busy").event(), writer)
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass
            return

        self._conn_seq += 1
        conn_id = f"{self.service_name}#{self._conn_seq}"
        self.active_connections += 1
        self.idle_event.clear()
        try:
            await self._serve(conn_id, reader, writer)
        except Exception as err:
            logger.debug("%s connection %s ended with error: %s", self.service_name, conn_id, err)
        finally:
            try:
                writer.close()
                await writer.wait_closed()
            except Exception:
                pass
            self.active_connections -= 1
            if self.active_connections == 0:
                self.idle_event.set()

    async def _serve(
        self, conn_id: str, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        raise NotImplementedError


# ---------------------------------------------------------------------------
# 1. KWS Server (10400)
# ---------------------------------------------------------------------------


class KwsWyomingServer(_BaseWyomingServer):
    service_name = "xa-voice-kws"

    def _build_info(self) -> Info:
        """Metadata-only Info builder: NEVER loads models."""
        models: list[WakeModel] = []
        active_kws_id = self.manager.active_model_id("kws") or "kws-wenetspeech-3.3m"
        kws_active = self.manager.resolve_active_version(active_kws_id)
        kws_cat = self.manager.catalog.get(active_kws_id)
        if kws_active is not None:
            langs = list(kws_cat.languages) if kws_cat else ["zh"]
            for entry in self.manager.list_wake_words():
                models.append(
                    WakeModel(
                        name=str(entry["id"]),
                        description=str(entry["phrase"]),
                        phrase=str(entry["phrase"]),
                        attribution=_ATTRIBUTION,
                        installed=True,
                        version=kws_active.version,
                        languages=langs,
                    )
                )

        oww_active = self.manager.resolve_active_version("oww-base")
        if oww_active is not None:
            for oww in self.manager.list_oww_models():
                if not oww.get("available"):
                    continue
                models.append(
                    WakeModel(
                        name=str(oww["id"]),
                        description=str(oww["name"]),
                        phrase=str(oww["name"]),
                        attribution=_ATTRIBUTION,
                        installed=True,
                        version=oww_active.version,
                        languages=["mul"],
                    )
                )

        program_installed = kws_active is not None or oww_active is not None
        return Info(
            wake=[
                WakeProgram(
                    name="xa-voice-kws",
                    description="xa-voice Sherpa-ONNX KWS & openWakeWord",
                    attribution=_ATTRIBUTION,
                    installed=program_installed,
                    version=RUNTIME_VERSION,
                    models=models,
                )
            ]
        )

    def _resolve_requested_targets(
        self, names: list[str] | None
    ) -> tuple[list[str], list[str], str | None]:
        """Splits requested names into `(text_ids, oww_ids, error_code)`."""
        text_entries = {e.id: e for e in self.manager.get_text_wake_entries()}
        oww_paths = self.manager.get_oww_model_paths()
        active_kws_id = self.manager.active_model_id("kws") or "kws-wenetspeech-3.3m"
        kws_installed = self.manager.is_installed(active_kws_id)
        oww_installed = self.manager.is_installed("oww-base")

        if names is None:
            t_ids = list(text_entries.keys()) if kws_installed else []
            o_ids = list(oww_paths.keys()) if oww_installed else []
            if not t_ids and not o_ids:
                return [], [], "model_not_installed"
            return t_ids, o_ids, None

        t_ids = []
        o_ids = []
        for raw in names:
            if raw in text_entries:
                if not kws_installed:
                    return [], [], "model_not_installed"
                t_ids.append(raw)
            elif raw in oww_paths:
                if not oww_installed:
                    return [], [], "model_not_installed"
                o_ids.append(raw)
            else:
                return [], [], "unknown_wake_word"
        return t_ids, o_ids, None

    async def _serve(
        self, conn_id: str, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        requested_names: list[str] | None = None
        has_detect = False

        while True:
            event = await read_bounded_wyoming_event(reader)
            if event is None:
                break

            if Describe.is_type(event.type):
                await _safe_write(self._build_info().event(), writer)
            elif SelectProgram.is_type(event.type):
                continue
            elif Detect.is_type(event.type):
                det = Detect.from_event(event)
                t_ids, o_ids, err_code = self._resolve_requested_targets(det.names)
                if err_code:
                    await _safe_write(
                        Error(text=f"detect failed: {err_code}", code=err_code).event(),
                        writer,
                    )
                    has_detect = False
                    continue
                requested_names = t_ids + o_ids
                has_detect = True
            elif AudioStart.is_type(event.type):
                start = AudioStart.from_event(event)
                if (start.rate, start.width, start.channels) != CANONICAL_INPUT_FORMAT:
                    await _safe_write(
                        Error(text="KWS requires 16kHz mono S16_LE", code="invalid_audio_format").event(),
                        writer,
                    )
                    continue
                t_ids, o_ids, err_code = self._resolve_requested_targets(
                    requested_names if has_detect else None
                )
                if err_code:
                    await _safe_write(
                        Error(text=f"KWS model unavailable: {err_code}", code=err_code).event(),
                        writer,
                    )
                    continue
                keep_going = await self._run_kws_stream(conn_id, reader, writer, start, t_ids, o_ids)
                if not keep_going:
                    break
            else:
                continue

    async def _run_kws_stream(
        self,
        conn_id: str,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        start: AudioStart,
        text_ids: list[str],
        oww_ids: list[str],
    ) -> bool:
        """Streams audio chunks through requested KWS/OWW detector(s) until AudioStop or EOF."""
        active_kws_id = self.manager.active_model_id("kws") or "kws-wenetspeech-3.3m"
        origin_ms = start.timestamp if start.timestamp is not None else 0
        cursor_ms = origin_ms
        detected_any = False
        last_hit_by_word: dict[str, int] = {}

        import contextlib

        async with contextlib.AsyncExitStack() as stack:
            kws_rt = None
            phrase_by_id: dict[str, str] = {}
            kws_stream = None
            if text_ids:
                try:
                    kws_rt = await stack.enter_async_context(
                        self.manager.acquire_runtime(active_kws_id, occupant=f"{conn_id}:kws")
                    )
                    wanted_set = set(text_ids)
                    entries = [e for e in self.manager.get_text_wake_entries() if e.id in wanted_set]
                    for e in entries:
                        phrase_by_id[e.id] = e.phrase
                    kws_stream = await asyncio.to_thread(kws_rt.create_stream, entries)
                except ModelNotInstalledError:
                    await _safe_write(
                        Error(text="KWS model not installed", code="model_not_installed").event(),
                        writer,
                    )
                    return True
                except ModelManagerError as err:
                    await _safe_write(Error(text=err.message, code=err.code).event(), writer)
                    return True

            oww_stream = None
            if oww_ids:
                try:
                    oww_rt = await stack.enter_async_context(
                        self.manager.acquire_runtime("oww-base", occupant=f"{conn_id}:oww")
                    )
                    all_paths = self.manager.get_oww_model_paths()
                    for m in self.manager.list_oww_models():
                        if m.get("id") and m.get("name"):
                            phrase_by_id[m["id"]] = str(m["name"])
                    selected_paths = {oid: all_paths[oid] for oid in oww_ids if oid in all_paths}
                    thresh = float(self.manager.get_settings().get("oww_threshold", 0.50))
                    oww_stream = await asyncio.to_thread(oww_rt.create_stream, selected_paths, thresh)
                except ModelNotInstalledError:
                    await _safe_write(
                        Error(text="oww-base not installed", code="model_not_installed").event(),
                        writer,
                    )
                    return True
                except ModelManagerError as err:
                    await _safe_write(Error(text=err.message, code=err.code).event(), writer)
                    return True

            while True:
                event = await read_bounded_wyoming_event(reader)
                if event is None:
                    return False

                if AudioChunk.is_type(event.type):
                    chunk = AudioChunk.from_event(event)
                    dur_ms = int((len(chunk.audio) // (chunk.width * chunk.channels)) * 1000 // chunk.rate)
                    chunk_start_ms = chunk.timestamp if chunk.timestamp is not None else cursor_ms
                    chunk_end_ms = chunk_start_ms + dur_ms
                    cursor_ms = chunk_end_ms

                    hits: list[tuple[str, float | None]] = []
                    if kws_rt is not None and kws_stream is not None:
                        for word_id in await asyncio.to_thread(
                            kws_rt.accept_pcm16, kws_stream, chunk.audio, chunk.rate
                        ):
                            hits.append((word_id, None))
                    if oww_stream is not None:
                        for oid, score in await asyncio.to_thread(oww_stream.accept_pcm16, chunk.audio):
                            hits.append((oid, score))

                    for word_id, score in hits:
                        prev_ts = last_hit_by_word.get(word_id, -10_000)
                        if (chunk_end_ms - prev_ts) < KWS_COOLDOWN_MS:
                            continue
                        last_hit_by_word[word_id] = chunk_end_ms
                        detected_any = True
                        ctx: dict[str, Any] = {}
                        if score is not None:
                            ctx["score"] = round(score, 4)
                        if word_id in phrase_by_id:
                            ctx["phrase"] = phrase_by_id[word_id]
                        if not await _safe_write(
                            Detection(name=word_id, timestamp=chunk_end_ms, context=ctx or None).event(),
                            writer,
                        ):
                            return False

                elif AudioStop.is_type(event.type):
                    stop = AudioStop.from_event(event)
                    end_ms = stop.timestamp if stop.timestamp is not None else cursor_ms
                    if kws_rt is not None and kws_stream is not None:
                        for word_id in await asyncio.to_thread(kws_rt.finish_stream, kws_stream):
                            prev_ts = last_hit_by_word.get(word_id, -10_000)
                            if (end_ms - prev_ts) >= KWS_COOLDOWN_MS:
                                last_hit_by_word[word_id] = end_ms
                                detected_any = True
                                end_ctx = {"phrase": phrase_by_id[word_id]} if word_id in phrase_by_id else None
                                await _safe_write(
                                    Detection(name=word_id, timestamp=end_ms, context=end_ctx).event(),
                                    writer,
                                )
                    if not detected_any:
                        await _safe_write(NotDetected().event(), writer)
                    return True
                elif Describe.is_type(event.type):
                    await _safe_write(self._build_info().event(), writer)
                else:
                    # Unknown mid-stream event ignored without disrupting stream state
                    continue


# ---------------------------------------------------------------------------
# 2. Dedicated VAD Server (10700)
# ---------------------------------------------------------------------------


class VadWyomingServer(_BaseWyomingServer):
    service_name = "xa-voice-vad"

    async def _serve(
        self, conn_id: str, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        while True:
            event = await read_bounded_wyoming_event(reader)
            if event is None:
                break
            if SelectProgram.is_type(event.type):
                continue
            elif AudioStart.is_type(event.type):
                start = AudioStart.from_event(event)
                if (start.rate, start.width, start.channels) != CANONICAL_INPUT_FORMAT:
                    await _safe_write(
                        Error(text="VAD requires 16kHz mono S16_LE", code="invalid_audio_format").event(),
                        writer,
                    )
                    continue
                keep_going = await self._run_vad_stream(conn_id, reader, writer, start)
                if not keep_going:
                    break
            else:
                continue

    async def _run_vad_stream(
        self,
        conn_id: str,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        start: AudioStart,
    ) -> bool:
        vad_model_id = self.manager.active_model_id("vad") or "vad-silero"
        try:
            async with self.manager.acquire_runtime(vad_model_id, occupant=f"{conn_id}:vad") as vad_rt:
                detector = await asyncio.to_thread(vad_rt.create_detector)
                origin_ms = start.timestamp if start.timestamp is not None else 0
                cursor_ms = origin_ms
                in_speech = False
                pending_pcm = bytearray()
                frame_bytes = 512 * 2  # 32ms @ 16kHz S16_LE mono

                def _step_detector(pcm_frame: bytes) -> bool:
                    samples = pcm16_bytes_to_float32(pcm_frame)
                    detector.accept_waveform(samples)
                    # Drain completed segments to avoid unbounded internal buffer growth
                    while not detector.empty():
                        detector.pop()
                    return bool(detector.is_speech_detected())

                while True:
                    event = await read_bounded_wyoming_event(reader)
                    if event is None:
                        return False

                    if AudioChunk.is_type(event.type):
                        chunk = AudioChunk.from_event(event)
                        chunk_start_ms = chunk.timestamp if chunk.timestamp is not None else cursor_ms
                        dur_ms = int((len(chunk.audio) // (chunk.width * chunk.channels)) * 1000 // chunk.rate)
                        # Align frame cursor when explicit chunk.timestamp is provided
                        if chunk.timestamp is not None:
                            cursor_ms = chunk_start_ms
                        pending_pcm.extend(chunk.audio)
                        while len(pending_pcm) >= frame_bytes:
                            frame = bytes(pending_pcm[:frame_bytes])
                            del pending_pcm[:frame_bytes]
                            speech_now = await asyncio.to_thread(_step_detector, frame)
                            if speech_now and not in_speech:
                                in_speech = True
                                if not await _safe_write(VoiceStarted(timestamp=cursor_ms).event(), writer):
                                    return False
                            elif not speech_now and in_speech:
                                in_speech = False
                                if not await _safe_write(VoiceStopped(timestamp=cursor_ms).event(), writer):
                                    return False
                            cursor_ms += 32
                        if chunk.timestamp is not None:
                            cursor_ms = chunk_start_ms + dur_ms

                    elif AudioStop.is_type(event.type):
                        stop = AudioStop.from_event(event)
                        end_ms = stop.timestamp if stop.timestamp is not None else cursor_ms
                        if in_speech:
                            in_speech = False
                            await _safe_write(VoiceStopped(timestamp=end_ms).event(), writer)
                        return True
                    else:
                        continue
        except ModelNotInstalledError:
            await _safe_write(
                Error(text="VAD model not installed", code="model_not_installed").event(),
                writer,
            )
            return True
        except ModelManagerError as err:
            await _safe_write(Error(text=err.message, code=err.code).event(), writer)
            return True


# ---------------------------------------------------------------------------
# 3. ASR Server (10300)
# ---------------------------------------------------------------------------


class AsrWyomingServer(_BaseWyomingServer):
    service_name = "xa-voice-asr"

    def _build_info(self) -> Info:
        """Metadata-only Info builder: NEVER loads models."""
        asr_models: list[AsrModel] = []
        any_installed = False
        for cat in self.manager.catalog.by_kind("asr"):
            active = self.manager.resolve_active_version(cat.id)
            installed = active is not None
            any_installed = any_installed or installed
            asr_models.append(
                AsrModel(
                    name=cat.id,
                    description=cat.description,
                    attribution=_ATTRIBUTION,
                    installed=installed,
                    version=active.version if active else cat.version,
                    languages=list(cat.languages),
                )
            )
        return Info(
            asr=[
                AsrProgram(
                    name="xa-voice-asr",
                    description="xa-voice Sherpa-ONNX Offline ASR",
                    attribution=_ATTRIBUTION,
                    installed=any_installed,
                    version=RUNTIME_VERSION,
                    requires_external_vad=True,
                    supports_transcript_streaming=False,
                    prefers_auto_gain_enabled=False,
                    prefers_noise_reduction_enabled=False,
                    models=asr_models,
                )
            ]
        )

    async def _serve(
        self, conn_id: str, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        current_req: Transcribe | None = None
        selected_model_id: str | None = None
        in_stream = False
        pcm_buf = bytearray()

        while True:
            event = await read_bounded_wyoming_event(reader)
            if event is None:
                break

            if Describe.is_type(event.type):
                await _safe_write(self._build_info().event(), writer)
            elif SelectProgram.is_type(event.type):
                continue
            elif Transcribe.is_type(event.type):
                req = Transcribe.from_event(event)
                target_id = (req.name or "").strip() or self.manager.active_model_id("asr") or "asr-sensevoice-small"
                cat = self.manager.catalog.get(target_id)
                if cat is None or cat.kind != "asr":
                    await _safe_write(
                        Error(text=f"unknown ASR model: {target_id}", code="unknown_model").event(),
                        writer,
                    )
                    current_req = None
                    selected_model_id = None
                    continue
                if not self.manager.is_installed(target_id):
                    await _safe_write(
                        Error(text=f"ASR model not installed: {target_id}", code="model_not_installed").event(),
                        writer,
                    )
                    current_req = None
                    selected_model_id = None
                    continue
                current_req = req
                selected_model_id = target_id
                pcm_buf.clear()
            elif AudioStart.is_type(event.type):
                start = AudioStart.from_event(event)
                if (start.rate, start.width, start.channels) != CANONICAL_INPUT_FORMAT:
                    await _safe_write(
                        Error(text="ASR requires 16kHz mono S16_LE", code="invalid_audio_format").event(),
                        writer,
                    )
                    in_stream = False
                    continue
                in_stream = True
                pcm_buf.clear()
            elif AudioChunk.is_type(event.type):
                if in_stream and current_req is not None:
                    chunk = AudioChunk.from_event(event)
                    remaining = MAX_ASR_PCM_BYTES - len(pcm_buf)
                    if remaining > 0:
                        pcm_buf.extend(chunk.audio[:remaining])
            elif AudioStop.is_type(event.type):
                if in_stream and current_req is not None and selected_model_id is not None:
                    await self._finish_asr(conn_id, writer, selected_model_id, current_req, bytes(pcm_buf))
                pcm_buf.clear()
                current_req = None
                selected_model_id = None
                in_stream = False
            else:
                continue

    async def _finish_asr(
        self,
        conn_id: str,
        writer: asyncio.StreamWriter,
        model_id: str,
        req: Transcribe,
        pcm: bytes,
    ) -> None:
        if not pcm:
            await _safe_write(Transcript(text="", language=req.language).event(), writer)
            return
        # Merge request hotwords (transcript_names > transcript_terms) + configured hotwords
        cfg_hw = self.manager.get_asr_hotwords().get("effective_hotwords", [])
        merged_hw = list(
            dict.fromkeys(
                list(req.transcript_names or []) + list(req.transcript_terms or []) + list(cfg_hw)
            )
        )
        try:
            async with self.manager.acquire_runtime(model_id, occupant=f"{conn_id}:asr") as asr_rt:
                text = await asyncio.to_thread(
                    asr_rt.transcribe_pcm16, pcm, sample_rate=16000, hotwords=merged_hw
                )
            await _safe_write(
                Transcript(text=text, language=req.language or "zh").event(),
                writer,
            )
        except ModelNotInstalledError:
            await _safe_write(
                Error(text=f"ASR model not installed: {model_id}", code="model_not_installed").event(),
                writer,
            )
        except ModelManagerError as err:
            await _safe_write(Error(text=err.message, code=err.code).event(), writer)
        except Exception as err:
            await _safe_write(Error(text=f"ASR failed: {err}", code="model_load_failed").event(), writer)


# ---------------------------------------------------------------------------
# 4. TTS Server (10200)
# ---------------------------------------------------------------------------


class TtsWyomingServer(_BaseWyomingServer):
    service_name = "xa-voice-tts"

    def _build_info(self) -> Info:
        """Metadata-only Info builder: NEVER loads models."""
        voices: list[TtsVoice] = []
        any_installed = False
        for cat in self.manager.catalog.by_kind("tts"):
            active = self.manager.resolve_active_version(cat.id)
            installed = active is not None
            any_installed = any_installed or installed
            speakers = [TtsVoiceSpeaker(name=str(i)) for i in range(max(1, cat.num_speakers))]
            voices.append(
                TtsVoice(
                    name=cat.id,
                    description=cat.description,
                    attribution=_ATTRIBUTION,
                    installed=installed,
                    version=active.version if active else cat.version,
                    languages=list(cat.languages),
                    speakers=speakers,
                )
            )
        return Info(
            tts=[
                TtsProgram(
                    name="xa-voice-tts",
                    description="xa-voice Sherpa-ONNX Offline TTS",
                    attribution=_ATTRIBUTION,
                    installed=any_installed,
                    version=RUNTIME_VERSION,
                    supports_synthesize_streaming=False,
                    voices=voices,
                )
            ]
        )

    async def _serve(
        self, conn_id: str, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        while True:
            event = await read_bounded_wyoming_event(reader)
            if event is None:
                break

            if Describe.is_type(event.type):
                await _safe_write(self._build_info().event(), writer)
            elif SelectProgram.is_type(event.type):
                continue
            elif Synthesize.is_type(event.type):
                synth = Synthesize.from_event(event)
                ok = await self._handle_synthesize(conn_id, reader, writer, synth)
                if not ok:
                    break
            else:
                continue

    async def _handle_synthesize(
        self,
        conn_id: str,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        synth: Synthesize,
    ) -> bool:
        voice_name = (
            (synth.voice.name if (synth.voice and synth.voice.name) else "").strip()
            or self.manager.active_model_id("tts")
            or "tts-vits-zh-aishell3"
        )
        cat = self.manager.catalog.get(voice_name)
        if cat is None or cat.kind != "tts":
            await _safe_write(
                Error(text=f"unknown TTS voice: {voice_name}", code="unknown_voice").event(),
                writer,
            )
            return True
        if not self.manager.is_installed(voice_name):
            await _safe_write(
                Error(text=f"TTS voice not installed: {voice_name}", code="model_not_installed").event(),
                writer,
            )
            return True

        raw_speaker = synth.voice.speaker if (synth.voice and synth.voice.speaker is not None) else "0"
        if not str(raw_speaker).isdigit() or not (0 <= int(raw_speaker) < max(1, cat.num_speakers)):
            await _safe_write(
                Error(text=f"unknown speaker: {raw_speaker}", code="unknown_speaker").event(),
                writer,
            )
            return True
        speaker_id = int(raw_speaker)

        sentences = split_tts_sentences(synth.text)
        if not sentences:
            await _safe_write(
                Error(text="synthesize text is empty", code="empty_text").event(),
                writer,
            )
            return True

        speed = normalize_tts_speed((synth.context or {}).get("speed"))
        out_rate = cat.output_sample_rate if cat.output_sample_rate in (16000, 24000) else 16000

        try:
            async with self.manager.acquire_runtime(voice_name, occupant=f"{conn_id}:tts") as tts_rt:
                actual_rate = getattr(tts_rt, "output_sample_rate", out_rate)
                if not await _safe_write(AudioStart(rate=actual_rate, width=2, channels=1).event(), writer):
                    return False

                for idx, sent in enumerate(sentences):
                    if writer.is_closing() or reader.at_eof():
                        return False
                    if idx > 0:
                        # Non-blocking EOF check so peer disconnect stops subsequent synthesis immediately
                        try:
                            peek = await asyncio.wait_for(reader.read(1), timeout=0.002)
                            if peek == b"":
                                return False
                        except asyncio.TimeoutError:
                            pass
                    pcm = await asyncio.to_thread(
                        tts_rt.synthesize_sentence_pcm16,
                        sent,
                        speaker_id=speaker_id,
                        speed=speed,
                    )
                    for pos in range(0, len(pcm), TTS_CHUNK_BYTES):
                        part = pcm[pos : pos + TTS_CHUNK_BYTES]
                        if not await _safe_write(
                            AudioChunk(rate=actual_rate, width=2, channels=1, audio=part).event(),
                            writer,
                        ):
                            return False
                await _safe_write(AudioStop().event(), writer)
                return True
        except ModelNotInstalledError:
            await _safe_write(
                Error(text=f"TTS voice not installed: {voice_name}", code="model_not_installed").event(),
                writer,
            )
            return True
        except ModelManagerError as err:
            await _safe_write(Error(text=err.message, code=err.code).event(), writer)
            return True
        except Exception as err:
            await _safe_write(Error(text=f"TTS failed: {err}", code="model_load_failed").event(), writer)
            return True
