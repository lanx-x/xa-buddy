"""Per-device acoustic pipeline: KWS (multi-wake-word) -> Silero VAD -> SenseVoice ASR."""

from __future__ import annotations

import logging
import math
import os
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

try:
    import numpy as np  # type: ignore
except ImportError:  # pragma: no cover
    np = None  # type: ignore

from .keywords import (
    build_keywords_table,
    load_token_set,
    match_wake_word_in_text,
    strip_punctuation,
)
from .asr_remote import transcribe_remote_openai
from .oww import OpenWakeWordEngine
from .protocol import UplinkFormat, pcm_to_mono_float32

logger = logging.getLogger("xa_voice.pipeline")

SAMPLE_RATE = 16000


@dataclass(frozen=True)
class ModelPaths:
    kws_dir: Path
    vad_model: Path
    asr_dir: Path
    asr_hotwords_dir: Path
    oww_dir: Path

    @classmethod
    def from_root(cls, root: Path) -> "ModelPaths":
        return cls(
            kws_dir=root / "kws",
            vad_model=root / "vad" / "silero_vad.onnx",
            asr_dir=root / "asr",
            asr_hotwords_dir=root / "asr_hotwords",
            oww_dir=root / "oww",
        )


@dataclass
class PipelineEvent:
    kind: str  # "wake_detected" | "transcript"
    device_id: str
    wake_word: str
    target_skill: str | None
    text: str = ""


class SherpaBackend:
    """Thin wrapper around sherpa-onnx KeywordSpotter, Silero VAD, and SenseVoice ASR."""

    def __init__(self, paths: ModelPaths, num_threads: int = 2) -> None:
        import sherpa_onnx  # type: ignore

        self._sherpa = sherpa_onnx
        self.paths = paths
        self.num_threads = max(1, num_threads)
        self.kws_tokens = load_token_set(paths.kws_dir / "tokens.txt")
        self._kws: Any = None
        self._route_map: dict[str, str | None] = {}
        self._kw_tempfile: Path | None = None

        # Load SenseVoice OfflineRecognizer once (prefer full-precision FP32 model.onnx)
        asr_model = _first_existing(
            paths.asr_dir / "model.onnx",
            paths.asr_dir / "model.int8.onnx",
        )
        asr_tokens = paths.asr_dir / "tokens.txt"
        if not asr_model or not asr_tokens.is_file():
            raise FileNotFoundError(
                f"SenseVoice ASR model not found in {paths.asr_dir}; run download_models.py first"
            )
        self.asr_lang = os.getenv("XA_VOICE_ASR_LANGUAGE", "zh")
        self._asr = sherpa_onnx.OfflineRecognizer.from_sense_voice(
            model=str(asr_model),
            tokens=str(asr_tokens),
            num_threads=self.num_threads,
            use_itn=True,
            language=self.asr_lang,
        )
        logger.info("loaded SenseVoice ASR model from %s (language=%s)", asr_model, self.asr_lang)
        self._asr_hotwords: Any = None
        self._asr_hotwords_sig: str = ""
        self.asr_mode: str = "local_hotwords"  # "local_hotwords" | "local_sensevoice" | "remote"
        self.asr_hotwords: list[str] = []
        self.asr_remote_url: str = ""
        self.asr_remote_api_key: str = ""
        self.asr_remote_model: str = "FunAudioLLM/SenseVoiceSmall"

        self._oww = OpenWakeWordEngine(paths.oww_dir, num_threads=self.num_threads)
        self.wake_mode: str = "custom"  # "custom" | "pretrained"

    def reload_keywords(
        self,
        global_words: list[str],
        skill_routes: list[tuple[str, list[str]]],
    ) -> int:
        content, route_map = build_keywords_table(
            global_words, skill_routes, self.kws_tokens
        )
        self._route_map = route_map
        if not content.strip():
            self._kws = None
            logger.info("cleared KWS wake-word table (no wake words configured)")
            return 0

        # Prefer full-precision FP32 KWS models on host CPU for higher wake-word recall
        encoder = _first_existing(
            self.paths.kws_dir / "encoder-epoch-12-avg-2-chunk-16-left-64.onnx",
            self.paths.kws_dir / "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
            self.paths.kws_dir / "encoder.onnx",
            self.paths.kws_dir / "encoder.int8.onnx",
        )
        decoder = _first_existing(
            self.paths.kws_dir / "decoder-epoch-12-avg-2-chunk-16-left-64.onnx",
            self.paths.kws_dir / "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
            self.paths.kws_dir / "decoder.onnx",
            self.paths.kws_dir / "decoder.int8.onnx",
        )
        joiner = _first_existing(
            self.paths.kws_dir / "joiner-epoch-12-avg-2-chunk-16-left-64.onnx",
            self.paths.kws_dir / "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
            self.paths.kws_dir / "joiner.onnx",
            self.paths.kws_dir / "joiner.int8.onnx",
        )
        tokens = self.paths.kws_dir / "tokens.txt"
        if not (encoder and decoder and joiner and tokens.is_file()):
            raise FileNotFoundError(
                f"KWS model files missing in {self.paths.kws_dir}; run download_models.py first"
            )

        kw_file = Path(tempfile.gettempdir()) / "xa_voice_keywords.txt"
        kw_file.write_text(content, encoding="utf-8")
        self._kw_tempfile = kw_file

        kws_score = float(os.getenv("XA_VOICE_KWS_SCORE", "3.2"))
        kws_threshold = float(os.getenv("XA_VOICE_KWS_THRESHOLD", "0.12"))
        self._kws = self._sherpa.KeywordSpotter(
            tokens=str(tokens),
            encoder=str(encoder),
            decoder=str(decoder),
            joiner=str(joiner),
            num_threads=self.num_threads,
            max_active_paths=8,
            num_trailing_blanks=0,
            keywords_file=str(kw_file),
            keywords_score=kws_score,
            keywords_threshold=kws_threshold,
        )
        logger.info(
            "reloaded KWS with %d wake word(s) (score=%.2f threshold=%.2f)",
            len(route_map),
            kws_score,
            kws_threshold,
        )
        return len(route_map)

    def create_kws_stream(self) -> Any:
        return self._kws.create_stream() if self._kws is not None else None

    def create_oww_stream(self) -> Any:
        return self._oww.create_stream()

    def available_oww_models(self) -> list[str]:
        return self._oww.available_model_names

    def set_wake_mode(self, mode: str) -> str:
        norm = mode.strip().lower()
        self.wake_mode = "pretrained" if norm == "pretrained" else "custom"
        logger.info("wake_mode set to %s", self.wake_mode)
        return self.wake_mode

    def configure_oww(self, models: list[str] | None, threshold: float | None) -> list[str]:
        if models is None:
            if threshold is not None:
                return self._oww.configure(self._oww.model_names, threshold)
            return self._oww.model_names
        return self._oww.configure(models, threshold)

    def accept_oww(self, stream: Any, samples: np.ndarray) -> tuple[str, str | None] | None:
        if stream is None or len(samples) == 0:
            return None
        hit = stream.accept_waveform(samples)
        if hit is None:
            return None
        name, score = hit
        logger.info("openWakeWord hit: model=%s score=%.3f", name, score)
        # Match optional skill routing if user configured e.g. 'hey_jarvis' or 'hey jarvis'
        norm_space = name.replace("_", " ").lower()
        target_skill: str | None = None
        for k, v in self._route_map.items():
            kl = k.strip().lower()
            if kl == name.lower() or kl == norm_space:
                target_skill = v
                break
        return name, target_skill

    def accept_kws(self, stream: Any, samples: np.ndarray) -> tuple[str, str | None] | None:
        if self._kws is None or stream is None or len(samples) == 0:
            return None
        stream.accept_waveform(SAMPLE_RATE, samples)
        while self._kws.is_ready(stream):
            self._kws.decode_stream(stream)
            raw = self._kws.get_result(stream).strip()
            if raw:
                self._kws.reset_stream(stream)
                wake = raw.lstrip("@").strip()
                return wake, self._route_map.get(wake)
        return None

    def create_vad(self) -> Any:
        if not self.paths.vad_model.is_file():
            raise FileNotFoundError(
                f"Silero VAD model missing at {self.paths.vad_model}; run download_models.py first"
            )
        cfg = self._sherpa.VadModelConfig()
        cfg.silero_vad.model = str(self.paths.vad_model)
        cfg.silero_vad.threshold = float(os.getenv("XA_VOICE_VAD_THRESHOLD", "0.35"))
        cfg.silero_vad.min_silence_duration = 0.5
        cfg.silero_vad.min_speech_duration = 0.2
        cfg.silero_vad.window_size = 512
        cfg.sample_rate = SAMPLE_RATE
        cfg.num_threads = 1
        return self._sherpa.VoiceActivityDetector(cfg, buffer_size_in_seconds=15.0)

    def match_wake_text(self, text: str) -> tuple[str, str | None, str] | None:
        return match_wake_word_in_text(text, self._route_map)

    def configure_asr(
        self,
        mode: str | None = None,
        hotwords: list[str] | None = None,
        remote_url: str | None = None,
        remote_api_key: str | None = None,
        remote_model: str | None = None,
    ) -> None:
        if mode is not None:
            m = mode.strip().lower()
            if m in ("local_hotwords", "local_sensevoice", "remote"):
                self.asr_mode = m
        if hotwords is not None:
            cleaned = []
            seen: set[str] = set()
            for w in hotwords:
                s = strip_punctuation(str(w))
                if 2 <= len(s) <= 12 and s not in seen:
                    seen.add(s)
                    cleaned.append(s)
            self.asr_hotwords = cleaned
        if remote_url is not None:
            self.asr_remote_url = remote_url.strip()
        if remote_api_key is not None:
            self.asr_remote_api_key = remote_api_key.strip()
        if remote_model is not None and remote_model.strip():
            self.asr_remote_model = remote_model.strip()

        if self.asr_mode == "local_hotwords":
            self._ensure_hotwords_asr()

        logger.info(
            "configured ASR mode=%s hotwords=%d remote_url=%s",
            self.asr_mode,
            len(self.asr_hotwords),
            self.asr_remote_url or "(none)",
        )

    def _ensure_hotwords_asr(self) -> None:
        hw_dir = self.paths.asr_hotwords_dir
        tokens = hw_dir / "tokens.txt"
        if not tokens.is_file():
            logger.warning("Zipformer-zh hotwords ASR not found in %s; falling back to SenseVoice", hw_dir)
            self._asr_hotwords = None
            return

        valid_tokens = load_token_set(tokens)
        lines: list[str] = []
        for phrase in self.asr_hotwords:
            chars = [ch for ch in phrase if ch in valid_tokens]
            if len(chars) >= 2:
                lines.append(f"{' '.join(chars)} :2.5")

        sig = "\n".join(lines)
        if self._asr_hotwords is not None and sig == self._asr_hotwords_sig:
            return

        encoder = _first_glob(hw_dir, "encoder-*.int8.onnx", "encoder-*.onnx", "encoder.onnx")
        decoder = _first_glob(hw_dir, "decoder-*.int8.onnx", "decoder-*.onnx", "decoder.onnx")
        joiner = _first_glob(hw_dir, "joiner-*.int8.onnx", "joiner-*.onnx", "joiner.onnx")
        if not (encoder and decoder and joiner):
            logger.warning("Zipformer-zh hotwords ONNX files incomplete in %s", hw_dir)
            self._asr_hotwords = None
            return

        hw_file = Path(tempfile.gettempdir()) / "xa_voice_asr_hotwords.txt"
        hw_file.write_text(sig + ("\n" if sig else ""), encoding="utf-8")

        try:
            self._asr_hotwords = self._sherpa.OfflineRecognizer.from_transducer(
                encoder=str(encoder),
                decoder=str(decoder),
                joiner=str(joiner),
                tokens=str(tokens),
                num_threads=self.num_threads,
                decoding_method="modified_beam_search",
                max_active_paths=6,
                hotwords_file=str(hw_file) if sig else "",
                hotwords_score=2.0,
                modeling_unit="cjkchar",
            )
            self._asr_hotwords_sig = sig
            logger.info(
                "loaded Zipformer-zh hotwords ASR from %s (%d hotwords)",
                encoder.name,
                len(lines),
            )
        except Exception as err:
            logger.warning("failed to load Zipformer-zh hotwords ASR: %s", err)
            self._asr_hotwords = None

    def transcribe(self, samples: np.ndarray) -> str:
        if len(samples) < int(SAMPLE_RATE * 0.2):
            return ""

        if self.asr_mode == "remote" and self.asr_remote_url:
            try:
                text = transcribe_remote_openai(
                    samples=samples,
                    url=self.asr_remote_url,
                    api_key=self.asr_remote_api_key,
                    model=self.asr_remote_model,
                    language=self.asr_lang,
                    hotwords=self.asr_hotwords,
                )
                if text:
                    return text
            except Exception as err:
                logger.warning("remote ASR failed (%s); falling back to local ASR", err)

        if self.asr_mode == "local_hotwords" and self._asr_hotwords is not None:
            stream = self._asr_hotwords.create_stream()
            stream.accept_waveform(SAMPLE_RATE, samples)
            self._asr_hotwords.decode_stream(stream)
            text = str(stream.result.text).strip()
            if text:
                return text

        stream = self._asr.create_stream()
        stream.accept_waveform(SAMPLE_RATE, samples)
        self._asr.decode_stream(stream)
        return str(stream.result.text).strip()


class DeviceVoiceSession:
    """Stateful per-speaker KWS -> VAD -> ASR state machine."""

    def __init__(
        self,
        device_id: str,
        fmt: UplinkFormat,
        backend: Any,
        max_listen_sec: float = 10.0,
        no_speech_timeout_sec: float = 5.5,
        gain_db: float | None = None,
        chime_guard_sec: float | None = None,
    ) -> None:
        self.device_id = device_id
        self.fmt = fmt
        self.backend = backend
        self.max_listen_sec = max_listen_sec
        self.no_speech_timeout_sec = no_speech_timeout_sec
        self.chime_guard_sec = (
            chime_guard_sec
            if chime_guard_sec is not None
            else float(os.getenv("XA_VOICE_CHIME_GUARD_SEC", "0.35"))
        )
        if gain_db is not None:
            eff_gain_db = gain_db
        elif fmt.fmt.upper() == "S32_LE":
            # Raw PDM microphones (e.g. LX06 arecord noop S32_LE) are ~-55dB quiet and need boost
            eff_gain_db = float(os.getenv("XA_VOICE_GAIN_DB", "24.0"))
        else:
            # S16_LE streams (e.g. Xiaomi AEC+AGC hook or standard USB mics) are already normalized
            eff_gain_db = float(os.getenv("XA_VOICE_S16_GAIN_DB", "0.0"))
        self.gain_linear = math.pow(10.0, eff_gain_db / 20.0)
        self._frame_count = 0
        self._peak_window = 0.0

        self.state = "idle"  # "idle" | "listening"
        self.active_wake_word = ""
        self.active_target_skill: str | None = None
        self.listen_started_at = 0.0
        self.speech_seen = False
        self._listen_peak = 0.0
        self._audio_chunks: list[Any] = []
        self._vad_pending: list[float] = []

        self._kws_stream = backend.create_kws_stream()
        create_oww = getattr(backend, "create_oww_stream", None)
        self._oww_stream = create_oww() if callable(create_oww) else None
        self._vad = backend.create_vad()

    def reset_kws(self) -> None:
        self._kws_stream = self.backend.create_kws_stream()
        if self._oww_stream is not None:
            self._oww_stream.reset()

    def feed_pcm_bytes(
        self,
        payload: bytes,
        now_fn: Callable[[], float] = time.monotonic,
    ) -> list[PipelineEvent]:
        samples = pcm_to_mono_float32(payload, self.fmt, gain_linear=self.gain_linear)
        if len(samples) == 0:
            return []
        self._frame_count += 1
        peak = float(np.max(np.abs(samples))) if np is not None else max(abs(x) for x in samples)
        if peak > self._peak_window:
            self._peak_window = peak
        if self._frame_count == 50 or self._frame_count % 500 == 0:
            logger.info(
                "device=%s uplink_frames=%d peak=%.4f gain_x=%.1f state=%s",
                self.device_id,
                self._frame_count,
                self._peak_window,
                self.gain_linear,
                self.state,
            )
            self._peak_window = 0.0
        return self.feed_samples(samples, now_fn=now_fn)

    def feed_samples(
        self,
        samples: np.ndarray,
        now_fn: Callable[[], float] = time.monotonic,
    ) -> list[PipelineEvent]:
        events: list[PipelineEvent] = []
        now = now_fn()

        if self.state == "idle":
            mode = getattr(self.backend, "wake_mode", "custom")
            if mode == "pretrained":
                # Exclusive pre-trained openWakeWord mode (zero idle ASR / KWS overhead)
                accept_oww = getattr(self.backend, "accept_oww", None)
                oww_hit = accept_oww(self._oww_stream, samples) if callable(accept_oww) else None
                if oww_hit is not None:
                    wake_word, target_skill = oww_hit
                    self.reset_kws()
                    self._enter_listening(wake_word, target_skill, now)
                    events.append(
                        PipelineEvent(
                            kind="wake_detected",
                            device_id=self.device_id,
                            wake_word=wake_word,
                            target_skill=target_skill,
                        )
                    )
                return events

            # Exclusive custom wake-word mode: streaming Sherpa KWS + Silero VAD/SenseVoice fallback
            hit = self.backend.accept_kws(self._kws_stream, samples)
            if hit is not None:
                wake_word, target_skill = hit
                if self._oww_stream is not None:
                    self._oww_stream.reset()
                self._enter_listening(wake_word, target_skill, now)
                events.append(
                    PipelineEvent(
                        kind="wake_detected",
                        device_id=self.device_id,
                        wake_word=wake_word,
                        target_skill=target_skill,
                    )
                )
                return events

            # High-recall fallback: Silero VAD + SenseVoice ASR wake-word verification
            self._push_vad(samples)
            if not self._vad.empty():
                seg = self._vad.front
                speech_segment = (
                    np.asarray(seg.samples, dtype=np.float32)
                    if np is not None
                    else list(seg.samples)
                )
                self._vad.pop()
                # Only run ASR check on reasonable utterance lengths (0.3s .. 6.0s)
                if int(SAMPLE_RATE * 0.3) <= len(speech_segment) <= int(SAMPLE_RATE * 6.0):
                    heard = self.backend.transcribe(speech_segment).strip()
                    if heard and strip_punctuation(heard):
                        matched = self.backend.match_wake_text(heard)
                        if matched is not None:
                            wake_word, target_skill, remainder = matched
                            logger.info(
                                "device=%s asr_wake_fallback heard=%r -> wake=%r remainder=%r",
                                self.device_id,
                                heard,
                                wake_word,
                                remainder,
                            )
                            self.reset_kws()
                            if remainder:
                                # User spoke wake word + command in one breath
                                events.append(
                                    PipelineEvent(
                                        kind="wake_detected",
                                        device_id=self.device_id,
                                        wake_word=wake_word,
                                        target_skill=target_skill,
                                    )
                                )
                                events.append(
                                    PipelineEvent(
                                        kind="transcript",
                                        device_id=self.device_id,
                                        wake_word=wake_word,
                                        target_skill=target_skill,
                                        text=remainder,
                                    )
                                )
                            else:
                                self._enter_listening(wake_word, target_skill, now)
                                events.append(
                                    PipelineEvent(
                                        kind="wake_detected",
                                        device_id=self.device_id,
                                        wake_word=wake_word,
                                        target_skill=target_skill,
                                    )
                                )
                        else:
                            logger.info(
                                "device=%s idle_speech_ignored heard=%r",
                                self.device_id,
                                heard,
                            )
            return events

        # State: listening
        # Ignore audio briefly right after wake_detected while the speaker plays the wake chime
        if (now - self.listen_started_at) < self.chime_guard_sec:
            return events

        self._audio_chunks.append(samples)
        chunk_peak = (
            float(np.max(np.abs(samples))) if np is not None else max(abs(x) for x in samples)
        )
        if chunk_peak > self._listen_peak:
            self._listen_peak = chunk_peak

        # Feed Silero VAD in exact 512-sample windows (32ms @ 16kHz)
        self._push_vad(samples)

        speech_segment: Any = None
        if not self._vad.empty():
            seg = self._vad.front
            speech_segment = (
                np.asarray(seg.samples, dtype=np.float32)
                if np is not None
                else list(seg.samples)
            )
            self._vad.pop()
        else:
            elapsed = now - self.listen_started_at
            if not self.speech_seen and elapsed >= self.no_speech_timeout_sec:
                if self._listen_peak >= 0.08 and self._audio_chunks:
                    logger.info(
                        "device=%s VAD missed speech (peak=%.3f); transcribing buffered audio",
                        self.device_id,
                        self._listen_peak,
                    )
                    speech_segment = (
                        np.concatenate(self._audio_chunks)
                        if np is not None
                        else [x for c in self._audio_chunks for x in c]
                    )
                else:
                    logger.info(
                        "device=%s no speech after wake word (peak=%.3f); returning to idle",
                        self.device_id,
                        self._listen_peak,
                    )
                    wake_word = self.active_wake_word
                    target_skill = self.active_target_skill
                    self._return_idle()
                    events.append(
                        PipelineEvent(
                            kind="listen_ended",
                            device_id=self.device_id,
                            wake_word=wake_word,
                            target_skill=target_skill,
                            text="timeout",
                        )
                    )
                    return events
            elif elapsed >= self.max_listen_sec:
                if self._audio_chunks:
                    speech_segment = (
                        np.concatenate(self._audio_chunks)
                        if np is not None
                        else [x for c in self._audio_chunks for x in c]
                    )

        if speech_segment is not None:
            wake_word = self.active_wake_word
            target_skill = self.active_target_skill
            self._return_idle()
            text = self.backend.transcribe(speech_segment).strip()
            if text and strip_punctuation(text):
                events.append(
                    PipelineEvent(
                        kind="listen_ended",
                        device_id=self.device_id,
                        wake_word=wake_word,
                        target_skill=target_skill,
                        text="captured",
                    )
                )
                events.append(
                    PipelineEvent(
                        kind="transcript",
                        device_id=self.device_id,
                        wake_word=wake_word,
                        target_skill=target_skill,
                        text=text,
                    )
                )
            else:
                events.append(
                    PipelineEvent(
                        kind="listen_ended",
                        device_id=self.device_id,
                        wake_word=wake_word,
                        target_skill=target_skill,
                        text="timeout",
                    )
                )

        return events

    def _enter_listening(
        self, wake_word: str, target_skill: str | None, now: float
    ) -> None:
        self.state = "listening"
        self.active_wake_word = wake_word
        self.active_target_skill = target_skill
        self.listen_started_at = now
        self.speech_seen = False
        self._listen_peak = 0.0
        self._audio_chunks.clear()
        self._vad_pending.clear()
        self._vad.reset()

    def _push_vad(self, samples: Any) -> None:
        self._vad_pending.extend(
            samples.tolist() if np is not None and hasattr(samples, "tolist") else samples
        )
        while len(self._vad_pending) >= 512:
            win = self._vad_pending[:512]
            del self._vad_pending[:512]
            win_arr = np.asarray(win, dtype=np.float32) if np is not None else win
            self._vad.accept_waveform(win_arr)
            if self._vad.is_speech_detected():
                self.speech_seen = True

    def _return_idle(self) -> None:
        self.state = "idle"
        self.active_wake_word = ""
        self.active_target_skill = None
        self.speech_seen = False
        self._listen_peak = 0.0
        self._audio_chunks.clear()
        self._vad_pending.clear()
        self._vad.reset()


def _first_existing(*candidates: Path) -> Path | None:
    for p in candidates:
        if p.is_file():
            return p
    return None


def _first_glob(directory: Path, *patterns: str) -> Path | None:
    if not directory.is_dir():
        return None
    for pat in patterns:
        matches = sorted(directory.glob(pat))
        for m in matches:
            if m.is_file():
                return m
    return None
